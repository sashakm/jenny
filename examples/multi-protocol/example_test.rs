//! End-to-end: [`build`](crate::build), the composition root `main` serves, on one port,
//! driven over HTTP with JSON, HTTP with protobuf and gRPC, with keys minted as
//! `multi-protocol keys mint` would. Bookmarks are in memory: no backend.
//!
//! The gRPC client is tonic's, over one h2c connection, with `tonic-prost`'s codec over
//! the example's own DTOs: no `.proto` compiled, no generated code (ADR-021).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use jenny::proto::Message;
use jenny::server::keys::{Command, KeysCommand, MintArgs};
use jenny::server::{ConfigSource, JennyServer, ServerArgs};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::adapter::inbound::contract::{BookmarkList, BookmarkRequest, BookmarkResponse};
use crate::adapter::inbound::grpc::{
    BookmarkRef, ListBookmarks, UpdateBookmark, VersionedBookmark,
};

const PROTOBUF: &str = "application/protobuf";

// --- the service --------------------------------------------------------------------

/// The example's configuration, with absolute paths, since tests run in `crates/jenny`.
struct Config(PathBuf);

impl Config {
    fn new() -> Self {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let path = std::env::temp_dir().join(format!("multi-protocol-{}.yaml", Uuid::new_v4()));
        std::fs::write(
            &path,
            format!(
                "service_name: multi-protocol\n\
                 server:\n  shutdown_delay_seconds: 0\n  endpoints:\n    \
                 grpc_reflection: {{ enabled: true }}\n\
                 security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        \
                 path: {root}/docs/data/test-keys/ed25519.pem\n  \
                 policies:\n    files: [{root}/examples/multi-protocol/policies/]\n"
            ),
        )
        .unwrap();
        Self(path)
    }

    fn args(&self) -> ServerArgs {
        ServerArgs {
            // Port 0: let the OS pick, then ask what it picked.
            address: Some("127.0.0.1:0".to_string()),
            config_path: Some(self.0.display().to_string()),
            ..Default::default()
        }
    }

    /// A key for `owner` with these roles, minted offline.
    fn key(&self, owner: &str, roles: &[&str]) -> String {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.to_string(),
            scopes: vec![],
            actions: vec![],
            expires: Duration::from_secs(3600),
            attributes: vec![("roles".to_string(), json!(roles))],
        }));
        jenny::server::keys::run(&mint, &self.args(), &jenny::service!())
            .unwrap()
            .trim()
            .to_string()
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The HTTP side: a base URL and a key.
struct Http {
    client: Client,
    base: String,
    key: String,
}

impl Http {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .header("authorization", format!("ApiKey {}", self.key))
    }

    /// `POST /api/bookmarks` with a JSON body: the status and the body as JSON.
    async fn create_json(&self, body: Value) -> (StatusCode, Value) {
        let response = self
            .request(reqwest::Method::POST, "/api/bookmarks")
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    /// `GET path` asking for JSON: the status, the `ETag` and the body.
    async fn get_json(&self, path: &str) -> (StatusCode, Option<String>, reqwest::Response) {
        let response = self
            .request(reqwest::Method::GET, path)
            .header("accept", "application/json")
            .send()
            .await
            .unwrap();
        let etag = response
            .headers()
            .get("etag")
            .map(|etag| etag.to_str().unwrap().to_string());
        (response.status(), etag, response)
    }

    /// `GET path` asking for protobuf.
    async fn get_protobuf(&self, path: &str) -> reqwest::Response {
        self.request(reqwest::Method::GET, path)
            .header("accept", PROTOBUF)
            .send()
            .await
            .unwrap()
    }
}

/// A gRPC client over one h2c connection to the API's port.
mod grpc_client {
    #[derive(Clone)]
    struct H2(hyper::client::conn::http2::SendRequest<tonic::body::Body>);

    impl tower::Service<http::Request<tonic::body::Body>> for H2 {
        type Response = http::Response<hyper::body::Incoming>;
        type Error = hyper::Error;
        type Future =
            std::pin::Pin<Box<dyn Future<Output = Result<Self::Response, hyper::Error>> + Send>>;

        fn poll_ready(
            &mut self,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), hyper::Error>> {
            self.0.poll_ready(cx)
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let mut sender = self.0.clone();
            Box::pin(async move { sender.send_request(request).await })
        }
    }

    pub struct Grpc {
        client: tonic::client::Grpc<H2>,
        key: Option<String>,
    }

    impl Grpc {
        pub async fn connect(addr: std::net::SocketAddr, key: Option<&str>) -> Self {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (sender, connection) = hyper::client::conn::http2::handshake(
                hyper_util::rt::TokioExecutor::new(),
                hyper_util::rt::TokioIo::new(tcp),
            )
            .await
            .unwrap();
            tokio::spawn(connection);
            Self {
                client: tonic::client::Grpc::with_origin(
                    H2(sender),
                    "http://localhost".parse().unwrap(),
                ),
                key: key.map(|key| format!("ApiKey {key}")),
            }
        }

        /// A unary call of `method`, a full path such as `/bookmarks.v1.Bookmarks/Get`.
        pub async fn call<Req, Resp>(
            &mut self,
            method: &'static str,
            message: Req,
        ) -> Result<Resp, tonic::Status>
        where
            Req: jenny::proto::Message + Send + Sync + 'static,
            Resp: jenny::proto::Message + Default + Send + Sync + 'static,
        {
            let mut request = tonic::Request::new(message);
            if let Some(key) = &self.key {
                request
                    .metadata_mut()
                    .insert("authorization", key.parse().unwrap());
            }
            self.client.ready().await.unwrap();
            self.client
                .unary(
                    request,
                    http::uri::PathAndQuery::from_static(method),
                    tonic_prost::ProstCodec::default(),
                )
                .await
                .map(tonic::Response::into_inner)
        }

        /// A client-streaming call's first answer: reflection's shape.
        pub async fn first_answer<Req, Resp>(
            &mut self,
            method: &'static str,
            message: Req,
        ) -> Result<Resp, tonic::Status>
        where
            Req: jenny::proto::Message + Send + Sync + 'static,
            Resp: jenny::proto::Message + Default + Send + Sync + 'static,
        {
            self.client.ready().await.unwrap();
            let mut answers = self
                .client
                .streaming(
                    tonic::Request::new(futures::stream::iter([message])),
                    http::uri::PathAndQuery::from_static(method),
                    tonic_prost::ProstCodec::default(),
                )
                .await?
                .into_inner();
            Ok(answers.message().await?.expect("an answer"))
        }
    }
}

use grpc_client::Grpc;

fn request(url: &str, title: &str, tags: &[&str]) -> BookmarkRequest {
    BookmarkRequest {
        url: url.to_string(),
        title: title.to_string(),
        tags: tags.iter().map(|tag| tag.to_string()).collect(),
    }
}

async fn grpc_create(grpc: &mut Grpc, request: BookmarkRequest) -> VersionedBookmark {
    grpc.call("/bookmarks.v1.Bookmarks/Create", request)
        .await
        .unwrap()
}

// --- the scenarios ------------------------------------------------------------------

// ANCHOR: across_protocols
/// Created over gRPC, read over HTTP as JSON and as protobuf: the same fields, and the
/// version gRPC returned is the `ETag`.
async fn a_bookmark_created_over_grpc_reads_the_same_as_json_and_protobuf(
    http: &Http,
    grpc: &mut Grpc,
) {
    let created = grpc_create(
        grpc,
        request("https://www.rust-lang.org", "Rust", &["Lang", "rust"]),
    )
    .await;
    let over_grpc = created.bookmark;
    assert_eq!(over_grpc.tags, ["lang", "rust"]);
    let path = format!("/api/bookmarks/{}", over_grpc.id);

    let (status, etag, response) = http.get_json(&path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(etag, Some(format!("\"{}\"", created.version)));
    let as_json: BookmarkResponse = response.json().await.unwrap();
    assert_eq!(as_json, over_grpc);

    let response = http.get_protobuf(&path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], PROTOBUF);
    let as_protobuf = BookmarkResponse::decode(response.bytes().await.unwrap()).unwrap();
    assert_eq!(as_protobuf, over_grpc);
}
// ANCHOR_END: across_protocols

/// Created over HTTP with a protobuf body, then found over gRPC by a filter in REST's
/// syntax.
async fn a_bookmark_created_as_protobuf_is_listed_over_grpc(http: &Http, grpc: &mut Grpc) {
    let response = http
        .request(reqwest::Method::POST, "/api/bookmarks")
        .header("content-type", PROTOBUF)
        .header("accept", PROTOBUF)
        .body(request("https://grpc.io", "gRPC docs", &["grpc"]).encode_to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], PROTOBUF);
    assert_eq!(response.headers()["etag"], "\"1\"");
    let created = BookmarkResponse::decode(response.bytes().await.unwrap()).unwrap();

    let listed: BookmarkList = grpc
        .call(
            "/bookmarks.v1.Bookmarks/List",
            ListBookmarks {
                filter: vec![
                    "title:contains:grpc".into(),
                    "url:begins:https://grpc".into(),
                ],
                sort: vec!["-created".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.items, [created]);

    // A filter on anything `main.rs` does not allow is refused, as over REST.
    let refused = grpc
        .call::<_, BookmarkList>(
            "/bookmarks.v1.Bookmarks/List",
            ListBookmarks {
                filter: vec!["tags:eq:grpc".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    let response = http
        .request(reqwest::Method::GET, "/api/bookmarks?filter=tags:eq:grpc")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// A body in neither encoding is 415; a read that accepts neither is 406.
async fn an_unsupported_media_type_is_refused(http: &Http, id: Uuid) {
    let response = http
        .request(reqwest::Method::POST, "/api/bookmarks")
        .header("content-type", "text/plain")
        .body("https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let response = http
        .request(reqwest::Method::GET, &format!("/api/bookmarks/{id}"))
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
}

/// One `DomainError`, each protocol's way of saying it.
async fn domain_errors_map_to_each_protocol(http: &Http, grpc: &mut Grpc) {
    let missing = Uuid::new_v4();
    let status = grpc
        .call::<_, VersionedBookmark>("/bookmarks.v1.Bookmarks/Get", BookmarkRef { id: missing })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound);
    let (status, _, response) = http.get_json(&format!("/api/bookmarks/{missing}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );

    // Invalid: the value object refuses it, whichever protocol it came by.
    let status = grpc
        .call::<_, VersionedBookmark>(
            "/bookmarks.v1.Bookmarks/Create",
            request("not a url", "Broken", &[]),
        )
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("http"), "{status:?}");
    let (status, problem) = http
        .create_json(json!({ "url": "not a url", "title": "Broken" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        problem["detail"].as_str().unwrap().contains("http"),
        "{problem}"
    );
}

/// An update names the version it read: `expected_version` over gRPC, `If-Match` over
/// HTTP. Once another write has moved the bookmark on, both are refused.
async fn a_stale_write_is_refused_over_both(http: &Http, grpc: &mut Grpc) {
    let created = grpc_create(grpc, request("https://example.com", "Before", &[])).await;
    let id = created.bookmark.id;
    let read = created.version;

    let updated: VersionedBookmark = grpc
        .call(
            "/bookmarks.v1.Bookmarks/Update",
            UpdateBookmark {
                id,
                bookmark: request("https://example.com", "After", &[]),
                expected_version: Some(read),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.version, read + 1);
    assert_eq!(updated.bookmark.created, created.bookmark.created);

    let stale = grpc
        .call::<_, VersionedBookmark>(
            "/bookmarks.v1.Bookmarks/Update",
            UpdateBookmark {
                id,
                bookmark: request("https://example.com", "Lost", &[]),
                expected_version: Some(read),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition, "{stale:?}");

    let put = |etag: String| {
        http.request(reqwest::Method::PUT, &format!("/api/bookmarks/{id}"))
            .header("if-match", etag)
            .json(&json!({ "url": "https://example.com", "title": "Over HTTP" }))
            .send()
    };
    let response = put(format!("\"{read}\"")).await.unwrap();
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    let response = put(format!("\"{}\"", updated.version)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["etag"],
        format!("\"{}\"", updated.version + 1).as_str()
    );
}

/// One policy refuses a member's delete over both protocols and allows an admin's.
async fn only_an_admin_deletes_over_either_protocol(
    member: (&Http, &mut Grpc),
    admin: (&Http, &mut Grpc),
) {
    let (member_http, member_grpc) = member;
    let (admin_http, admin_grpc) = admin;
    let first = grpc_create(member_grpc, request("https://a.example", "A", &[]))
        .await
        .bookmark
        .id;
    let second = grpc_create(member_grpc, request("https://b.example", "B", &[]))
        .await
        .bookmark
        .id;

    let refused = member_grpc
        .call::<_, BookmarkResponse>("/bookmarks.v1.Bookmarks/Delete", BookmarkRef { id: first })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    let response = member_http
        .request(reqwest::Method::DELETE, &format!("/api/bookmarks/{first}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let removed: BookmarkResponse = admin_grpc
        .call("/bookmarks.v1.Bookmarks/Delete", BookmarkRef { id: first })
        .await
        .unwrap();
    assert_eq!(removed.id, first);
    let response = admin_http
        .request(reqwest::Method::DELETE, &format!("/api/bookmarks/{second}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    for id in [first, second] {
        let (status, _, _) = member_http.get_json(&format!("/api/bookmarks/{id}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

/// `grpc.health.v1` answers `SERVING`, and reflection lists the service: what
/// `grpcurl list` reads.
async fn health_and_reflection_answer(addr: SocketAddr) {
    use jenny::grpc::health::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
    use jenny::grpc::reflection::{
        MessageRequest, MessageResponse, ServerReflectionRequest, ServerReflectionResponse,
    };

    let mut grpc = Grpc::connect(addr, None).await;
    let health: HealthCheckResponse = grpc
        .call(
            "/grpc.health.v1.Health/Check",
            HealthCheckRequest::default(),
        )
        .await
        .unwrap();
    assert_eq!(health.status, ServingStatus::Serving as i32);

    let answer: ServerReflectionResponse = grpc
        .first_answer(
            "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            ServerReflectionRequest {
                host: String::new(),
                message_request: Some(MessageRequest::ListServices(String::new())),
            },
        )
        .await
        .unwrap();
    let Some(MessageResponse::ListServicesResponse(list)) = answer.message_response else {
        panic!("not a list of services: {answer:?}");
    };
    let names: Vec<_> = list.service.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"bookmarks.v1.Bookmarks"), "{names:?}");
}

#[tokio::test]
async fn one_set_of_use_cases_answers_json_protobuf_and_grpc() {
    let config = Config::new();
    let args = config.args();
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let http = |key: String| Http {
        client: Client::new(),
        base: format!("http://{addr}"),
        key,
    };
    let member_key = config.key("ada", &["member"]);
    let admin_key = config.key("grace", &["admin"]);
    let member = http(member_key.clone());
    let admin = http(admin_key.clone());
    let mut member_grpc = Grpc::connect(addr, Some(&member_key)).await;
    let mut admin_grpc = Grpc::connect(addr, Some(&admin_key)).await;

    a_bookmark_created_over_grpc_reads_the_same_as_json_and_protobuf(&member, &mut member_grpc)
        .await;
    a_bookmark_created_as_protobuf_is_listed_over_grpc(&member, &mut member_grpc).await;
    let any = grpc_create(&mut member_grpc, request("https://example.org", "Any", &[]))
        .await
        .bookmark
        .id;
    an_unsupported_media_type_is_refused(&member, any).await;
    domain_errors_map_to_each_protocol(&member, &mut member_grpc).await;
    a_stale_write_is_refused_over_both(&member, &mut member_grpc).await;
    only_an_admin_deletes_over_either_protocol(
        (&member, &mut member_grpc),
        (&admin, &mut admin_grpc),
    )
    .await;
    health_and_reflection_answer(addr).await;

    // Without a key, neither protocol answers.
    let mut anonymous = Grpc::connect(addr, None).await;
    let refused = anonymous
        .call::<_, VersionedBookmark>("/bookmarks.v1.Bookmarks/Get", BookmarkRef { id: any })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unauthenticated);
    let response = Client::new()
        .get(format!("http://{addr}/api/bookmarks/{any}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

// ANCHOR: contract_test
/// The committed `proto/bookmarks.v1.proto` is what the DTOs and the service declare
/// (ADR-021), and no change to them breaks it. After a deliberate, compatible change,
/// rerun with `UPDATE_PROTO=1` to rewrite the file.
#[test]
fn the_committed_bookmarks_contract_is_current() {
    crate::adapter::inbound::grpc::contract()
        .service(
            crate::adapter::inbound::grpc::methods()
                .descriptor()
                .clone(),
        )
        .assert_committed(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/multi-protocol/proto/bookmarks.v1.proto"
        ));
}
// ANCHOR_END: contract_test
