//! End-to-end test: boots the real service and drives it over HTTP.
//!
//! It goes through [`build`](crate::build) — the same wiring `main` uses — so what is
//! exercised is the actual composition root, not a rebuilt approximation of it. And it
//! binds port `0` and asks the listener what it got, so the test never races another
//! process for a fixed port.

use jenny::server::{ConfigSource, JennyServer, ServerArgs};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

struct Service {
    client: Client,
    base: String,
}

impl Service {
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.read(self.client.get(self.url(path))).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.read(self.client.post(self.url(path)).json(&body))
            .await
    }

    async fn post_empty(&self, path: &str) -> StatusCode {
        self.client
            .post(self.url(path))
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn put(&self, path: &str, body: Value) -> StatusCode {
        self.client
            .put(self.url(path))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn delete(&self, path: &str) -> (StatusCode, Value) {
        self.read(self.client.delete(self.url(path))).await
    }

    /// A JSON Patch, optionally conditional, returning the status and the body.
    async fn patch(
        &self,
        path: &str,
        operations: Value,
        if_match: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .patch(self.url(path))
            .header("content-type", "application/json-patch+json")
            .body(operations.to_string());
        if let Some(tag) = if_match {
            request = request.header("if-match", tag);
        }
        self.read(request).await
    }

    /// The entity tag a GET reports.
    async fn etag(&self, path: &str) -> String {
        let response = self.client.get(self.url(path)).send().await.unwrap();
        response.headers()["etag"].to_str().unwrap().to_string()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn read(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    }
}

async fn health_endpoints_describe_the_service(svc: &Service) {
    let (status, live) = svc.get("/j/health/live").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live, json!({ "status": "up" }));

    let (status, ready) = svc.get("/j/health/ready").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ready["status"], "up");
    // Notes are in memory here; with a backend configured, `postgres`, `nats` or
    // `objects` is listed. A graph is in the `postgres` database, so adds no check.
    assert!(
        ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|check| check["status"] == "up")
    );

    let (status, info) = svc.get("/j/health/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["service"], "kitchen-sink");
    assert_eq!(info["service_version"], env!("CARGO_PKG_VERSION"));
    assert!(
        info["framework_version"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    assert_eq!(info["adapters"][0]["name"], "my-notes");
    assert_eq!(info["adapters"][0]["path"], "/api");
    assert_eq!(info["adapters"][0]["resources"][0], "urn:my-notes:notes");
}

async fn a_note_can_be_created_read_updated_and_deleted(svc: &Service) {
    let (status, id) = svc
        .post("/api/notes", json!({ "title": "Shopping", "body": "milk" }))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = serde_json::from_value(id["id"].clone()).unwrap();

    let (status, note) = svc.get(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(note["title"], "Shopping");
    assert_eq!(note["body"], "milk");
    assert_eq!(note["archived"], false);

    let (status, all) = svc.get("/api/notes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["items"].as_array().unwrap().len(), 1);

    let status = svc
        .put(
            &format!("/api/notes/{id}"),
            json!({ "title": "Groceries", "body": "eggs" }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (_, updated) = svc.get(&format!("/api/notes/{id}")).await;
    assert_eq!(updated["title"], "Groceries");

    let (status, removed) = svc.delete(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["title"], "Groceries");

    let (status, _) = svc.get(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, all) = svc.get("/api/notes").await;
    assert!(all["items"].as_array().unwrap().is_empty());
}

async fn listings_can_be_sorted_filtered_and_paged(svc: &Service) {
    for title in ["Alpha", "Beta", "Gamma", "Delta"] {
        svc.post("/api/notes", json!({ "title": title, "body": "x" }))
            .await;
    }

    let titles = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["title"].as_str().unwrap().to_string())
            .collect()
    };

    let (status, body) = svc.get("/api/notes?sort=title").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(titles(&body), ["Alpha", "Beta", "Delta", "Gamma"]);

    let (_, body) = svc.get("/api/notes?sort=-title").await;
    assert_eq!(titles(&body), ["Gamma", "Delta", "Beta", "Alpha"]);

    let (_, body) = svc.get("/api/notes?filter=title:begins:a").await;
    assert_eq!(titles(&body), ["Alpha"]);

    let (_, body) = svc
        .get("/api/notes?filter=title:contains:a&sort=title")
        .await;
    assert_eq!(titles(&body), ["Alpha", "Beta", "Delta", "Gamma"]);

    let (_, body) = svc.get("/api/notes?sort=title&page=2&page_size=2").await;
    assert_eq!(titles(&body), ["Delta", "Gamma"]);

    // A path outside the allowlist is refused rather than reaching storage.
    let (status, body) = svc.get("/api/notes?sort=password_hash").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"].as_str().unwrap().contains("not queryable"),
        "got {}",
        body["detail"]
    );

    // So is a malformed one.
    let (status, _) = svc.get("/api/notes?filter=title:nope:x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for title in titles(&svc.get("/api/notes").await.1) {
        let (_, all) = svc.get("/api/notes").await;
        let id = all["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["title"] == title)
            .map(|n| n["id"].as_str().unwrap().to_string())
            .unwrap();
        svc.delete(&format!("/api/notes/{id}")).await;
    }
}

async fn a_domain_rule_becomes_the_right_status(svc: &Service) {
    let (_, id) = svc
        .post("/api/notes", json!({ "title": "Archive me", "body": "" }))
        .await;
    let id: Uuid = serde_json::from_value(id["id"].clone()).unwrap();

    assert_eq!(
        svc.post_empty(&format!("/api/notes/{id}/archive")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        svc.post_empty(&format!("/api/notes/{id}/archive")).await,
        StatusCode::CONFLICT,
        "archiving twice is a conflict the domain raised, mapped to 409"
    );

    // An archived note is immutable — again, a domain rule, surfaced as 409.
    let status = svc
        .put(&format!("/api/notes/{id}"), json!({ "title": "Nope" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    svc.delete(&format!("/api/notes/{id}")).await;
}

async fn a_note_can_carry_an_attachment(svc: &Service) {
    let (_, id) = svc.post("/api/notes", json!({ "title": "Receipt" })).await;
    let id: Uuid = serde_json::from_value(id["id"].clone()).unwrap();
    let attachment = svc.url(&format!("/api/notes/{id}/attachment"));

    let response = svc
        .client
        .put(&attachment)
        .header("content-type", "image/png")
        .body(&b"\x89PNG not really"[..])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = svc.client.get(&attachment).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(&response.bytes().await.unwrap()[..], b"\x89PNG not really");

    // A file has a GET and a PUT, but no JSON to patch.
    let (status, _) = svc
        .patch(
            &format!("/api/notes/{id}/attachment"),
            json!([{ "op": "remove", "path": "/x" }]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Deleting the note deletes its file.
    let (status, _) = svc.delete(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    let response = svc.client.get(&attachment).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

async fn notes_link_to_each_other(svc: &Service) {
    let mut ids = Vec::new();
    for title in ["Recipe", "Shopping", "Pantry"] {
        let (_, id) = svc.post("/api/notes", json!({ "title": title })).await;
        ids.push(serde_json::from_value::<Uuid>(id["id"].clone()).unwrap());
    }
    let [recipe, shopping, pantry] = ids[..] else {
        unreachable!()
    };
    let link = |from: Uuid, to: Uuid| format!("/api/notes/{from}/links/{to}");

    // Linking twice is linking once.
    for (from, to) in [(recipe, shopping), (recipe, pantry), (recipe, pantry)] {
        assert_eq!(
            svc.put(&link(from, to), json!(null)).await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        svc.put(&link(shopping, pantry), json!(null)).await,
        StatusCode::NO_CONTENT
    );

    let (status, links) = svc.get(&format!("/api/notes/{recipe}/links")).await;
    assert_eq!(status, StatusCode::OK);
    let mut to = vec![shopping, pantry];
    to.sort();
    assert_eq!(links, json!({ "to": to, "from": [] }));
    let (_, links) = svc.get(&format!("/api/notes/{pantry}/links")).await;
    let mut from = vec![recipe, shopping];
    from.sort();
    assert_eq!(links, json!({ "to": [], "from": from }));

    // A note does not link to itself, nor to one that does not exist.
    assert_eq!(
        svc.put(&link(recipe, recipe), json!(null)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        svc.put(&link(recipe, Uuid::new_v4()), json!(null)).await,
        StatusCode::NOT_FOUND
    );

    let (status, _) = svc.delete(&link(recipe, shopping)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, links) = svc.get(&format!("/api/notes/{shopping}/links")).await;
    assert_eq!(links, json!({ "to": [pantry], "from": [] }));

    // A deleted note takes its links with it.
    let (status, _) = svc.delete(&format!("/api/notes/{pantry}")).await;
    assert_eq!(status, StatusCode::OK);
    let (_, links) = svc.get(&format!("/api/notes/{recipe}/links")).await;
    assert_eq!(links, json!({ "to": [], "from": [] }));
    let (status, _) = svc.get(&format!("/api/notes/{pantry}/links")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for id in [recipe, shopping] {
        svc.delete(&format!("/api/notes/{id}")).await;
    }
}

async fn notes_can_be_patched_and_writes_can_be_made_conditional(svc: &Service) {
    let (_, id) = svc
        .post("/api/notes", json!({ "title": "Shopping", "body": "milk" }))
        .await;
    let id: Uuid = serde_json::from_value(id["id"].clone()).unwrap();
    let note = format!("/api/notes/{id}");
    assert_eq!(svc.etag(&note).await, r#""1""#);

    // A patch derived from GET and PUT: no PATCH handler exists in the adapter.
    let replace_body = json!([{ "op": "replace", "path": "/body", "value": "eggs" }]);
    let (status, _) = svc.patch(&note, replace_body.clone(), Some(r#""1""#)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, patched) = svc.get(&note).await;
    assert_eq!(patched["title"], "Shopping");
    assert_eq!(patched["body"], "eggs");
    assert_eq!(svc.etag(&note).await, r#""2""#);

    // The same precondition again: the note moved on, so nothing is overwritten.
    let (status, problem) = svc.patch(&note, replace_body, Some(r#""1""#)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(problem["type"], "urn:jenny:problem:precondition-failed");

    // `archived` is in what GET returns but not in what PUT takes: refused, not dropped.
    let (status, problem) = svc
        .patch(
            &note,
            json!([{ "op": "replace", "path": "/archived", "value": true }]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(problem["detail"].as_str().unwrap().contains("/archived"));

    // A plain JSON body is not a patch.
    let status = svc
        .client
        .patch(svc.url(&note))
        .json(&json!({ "body": "x" }))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // PUT and DELETE honour If-Match too.
    let put = |tag: &'static str| {
        svc.client
            .put(svc.url(&note))
            .header("if-match", tag)
            .json(&json!({ "title": "Groceries", "body": "eggs" }))
            .send()
    };
    assert_eq!(
        put(r#""1""#).await.unwrap().status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        put(r#""2""#).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );

    let delete = |tag: &'static str| {
        svc.client
            .delete(svc.url(&note))
            .header("if-match", tag)
            .send()
    };
    assert_eq!(
        delete(r#""2""#).await.unwrap().status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(delete(r#""3""#).await.unwrap().status(), StatusCode::OK);

    // The collection has no PUT, so it has no derived PATCH either.
    let (status, _) = svc.patch("/api/notes", json!([]), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

async fn failures_are_problem_documents(svc: &Service) {
    // A value object refused to be constructed -> 400 with the reason.
    let (status, body) = svc.post("/api/notes", json!({ "title": "   " })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["type"], "urn:jenny:problem:invalid");
    assert_eq!(body["status"], 400);
    // The message is field-scoped because the `Dto` derive reports it that way.
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("title: must not be empty"),
        "got {}",
        body["detail"]
    );

    // A malformed body gets the same shape rather than a bare string.
    let malformed = svc
        .client
        .post(svc.url("/api/notes"))
        .header("content-type", "application/json")
        .body("{ not json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        malformed.headers().get("content-type").unwrap(),
        "application/problem+json"
    );

    // So does a route that does not exist...
    let (status, body) = svc.get("/api/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["type"], "urn:jenny:problem:not-found");

    // ...and a method that is not allowed on one that does.
    let status = svc.put("/api/notes", json!({ "title": "x" })).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

/// The service's own counter, recorded by the archive use case, beside the framework's
/// HTTP metrics, by route template.
#[cfg(feature = "telemetry-prometheus")]
async fn service_and_framework_metrics_are_scraped(svc: &Service) {
    let response = svc.client.get(svc.url("/j/metrics")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(
        text.lines()
            .any(|l| l.starts_with("notes_archived_total{") && l.contains(r#"by="user""#)),
        "{text}"
    );
    assert!(
        text.lines().any(
            |l| l.starts_with("http_server_request_duration_seconds_count{")
                && l.contains(r#"http_route="/api/notes/{id}/archive""#)
        ),
        "{text}"
    );
}

/// The same handlers speak binary protobuf when asked to (ADR-021): a note created
/// from a protobuf body reads back as protobuf and as JSON.
#[cfg(feature = "protobuf")]
async fn a_note_travels_as_protobuf(svc: &Service) {
    use crate::adapter::inbound::rest::{Created, NoteList, NoteRequest, NoteResponse};
    use jenny::proto::Message;

    const PROTOBUF: &str = "application/protobuf";

    let request: NoteRequest =
        serde_json::from_value(json!({ "title": "Binary", "body": "bytes" })).unwrap();
    let response = svc
        .client
        .post(svc.url("/api/notes"))
        .header("content-type", PROTOBUF)
        .header("accept", PROTOBUF)
        .body(request.encode_to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], PROTOBUF);
    let created = Created::decode(response.bytes().await.unwrap()).unwrap();
    let id = serde_json::to_value(&created).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/api/notes/{id}");

    let response = svc
        .client
        .get(svc.url(&path))
        .header("accept", PROTOBUF)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], PROTOBUF);
    assert_eq!(response.headers()["etag"], "\"1\"");
    assert_eq!(response.headers()["vary"], "accept");
    let note = NoteResponse::decode(response.bytes().await.unwrap()).unwrap();
    let expected = json!({ "id": id, "title": "Binary", "body": "bytes", "archived": false });
    assert_eq!(serde_json::to_value(&note).unwrap(), expected);

    // The same note, as JSON.
    let (status, note) = svc.get(&path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(note, expected);

    // A list is a message too.
    let response = svc
        .client
        .get(svc.url("/api/notes"))
        .header("accept", PROTOBUF)
        .send()
        .await
        .unwrap();
    let list = NoteList::decode(response.bytes().await.unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&list).unwrap()["items"],
        json!([expected])
    );

    // A failure is a problem in JSON, however the client asked.
    let response = svc
        .client
        .get(svc.url(&format!("/api/notes/{}", Uuid::new_v4())))
        .header("accept", PROTOBUF)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );

    let (status, _) = svc.delete(&path).await;
    assert_eq!(status, StatusCode::OK);
}

/// A gRPC client of the notes service over one h2c connection to `addr`: tonic's client
/// with `tonic-prost`'s codec over the DTOs, no generated code (ADR-021).
#[cfg(feature = "grpc")]
mod grpc_client {
    use crate::adapter::inbound::grpc::{ListNotes, NoteRef, UpdateNote, VersionedNote};
    use crate::adapter::inbound::rest::{Created, NoteList, NoteRequest};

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

    pub struct Notes {
        client: tonic::client::Grpc<H2>,
        /// `ApiKey <key>`, when the service wants one.
        key: Option<String>,
    }

    impl Notes {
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

        async fn call<Req, Resp>(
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

        pub async fn create(&mut self, json: serde_json::Value) -> Result<Created, tonic::Status> {
            let request: NoteRequest = serde_json::from_value(json).unwrap();
            self.call("/notes.v1.Notes/Create", request).await
        }

        pub async fn get(&mut self, id: uuid::Uuid) -> Result<VersionedNote, tonic::Status> {
            let request: NoteRef = serde_json::from_value(serde_json::json!({ "id": id })).unwrap();
            self.call("/notes.v1.Notes/Get", request).await
        }

        pub async fn update(
            &mut self,
            json: serde_json::Value,
        ) -> Result<VersionedNote, tonic::Status> {
            let request: UpdateNote = serde_json::from_value(json).unwrap();
            self.call("/notes.v1.Notes/Update", request).await
        }

        pub async fn list(&mut self, json: serde_json::Value) -> Result<NoteList, tonic::Status> {
            let request: ListNotes = serde_json::from_value(json).unwrap();
            self.call("/notes.v1.Notes/List", request).await
        }

        /// A server-streaming method's responses.
        #[cfg(feature = "streams")]
        pub async fn stream<Req, Resp>(
            &mut self,
            method: &'static str,
            message: Req,
        ) -> Result<tonic::Streaming<Resp>, tonic::Status>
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
                .server_streaming(
                    request,
                    http::uri::PathAndQuery::from_static(method),
                    tonic_prost::ProstCodec::default(),
                )
                .await
                .map(tonic::Response::into_inner)
        }
    }
}

/// The same use cases over gRPC, on the API's port (ADR-021): a note created there is
/// the REST API's too, an update names the version it read, and a listing takes REST's
/// filter syntax.
#[cfg(feature = "grpc")]
async fn notes_are_served_over_grpc_too(svc: &Service, addr: std::net::SocketAddr) {
    let mut grpc = grpc_client::Notes::connect(addr, None).await;
    let created = grpc
        .create(json!({ "title": "Over gRPC", "body": "hello" }))
        .await
        .unwrap();
    let id = serde_json::to_value(&created).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let id: Uuid = id.parse().unwrap();

    // One store behind both protocols.
    let (status, note) = svc.get(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(note["title"], "Over gRPC");

    let read = serde_json::to_value(grpc.get(id).await.unwrap()).unwrap();
    assert_eq!(read["note"]["title"], "Over gRPC");
    let version = read["version"].as_u64().unwrap();

    // gRPC's If-Match: the version read, as a field.
    let updated = grpc
        .update(json!({ "id": id, "title": "Edited", "expected_version": version }))
        .await
        .unwrap();
    let updated = serde_json::to_value(updated).unwrap();
    assert_eq!(updated["note"]["title"], "Edited");
    assert_eq!(updated["version"].as_u64().unwrap(), version + 1);
    let stale = grpc
        .update(json!({ "id": id, "title": "Lost", "expected_version": version }))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition, "{stale:?}");

    // REST's listing syntax, in string fields.
    let list = grpc
        .list(json!({ "filter": ["title:contains:Edit"], "sort": ["-title"], "page_size": 5 }))
        .await
        .unwrap();
    let list = serde_json::to_value(list).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["items"][0]["id"], id.to_string());
    let refused = grpc
        .list(json!({ "filter": ["secret:eq:x"] }))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);

    // Failures are the domain's, as statuses.
    let blank = grpc.create(json!({ "title": "  " })).await.unwrap_err();
    assert_eq!(blank.code(), tonic::Code::InvalidArgument);
    let missing = grpc.get(Uuid::new_v4()).await.unwrap_err();
    assert_eq!(missing.code(), tonic::Code::NotFound);

    // The other suites list every note: with a shared store, leave none behind.
    let (status, _) = svc.delete(&format!("/api/notes/{id}")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_example_service_works_end_to_end() {
    let args = ServerArgs {
        // Port 0: let the OS pick, then ask what it picked.
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(format!(
            "{}/../../examples/kitchen-sink/config.yaml",
            env!("CARGO_MANIFEST_DIR")
        )),
        ..Default::default()
    };

    let parts = crate::build(JennyServer::from_parsed_args(args, jenny::service!()).unwrap())
        .unwrap()
        .bind()
        .await
        .unwrap();

    let addr = parts.local_addr().unwrap();
    let svc = Service {
        client: Client::new(),
        base: format!("http://{addr}"),
    };
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    health_endpoints_describe_the_service(&svc).await;
    a_note_can_be_created_read_updated_and_deleted(&svc).await;
    listings_can_be_sorted_filtered_and_paged(&svc).await;
    a_domain_rule_becomes_the_right_status(&svc).await;
    notes_can_be_patched_and_writes_can_be_made_conditional(&svc).await;
    a_note_can_carry_an_attachment(&svc).await;
    notes_link_to_each_other(&svc).await;
    failures_are_problem_documents(&svc).await;
    #[cfg(feature = "protobuf")]
    a_note_travels_as_protobuf(&svc).await;
    #[cfg(feature = "grpc")]
    notes_are_served_over_grpc_too(&svc, addr).await;
    #[cfg(feature = "telemetry-prometheus")]
    service_and_framework_metrics_are_scraped(&svc).await;

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

/// With `server.management.address` set, here as `JENNY__SERVER__MANAGEMENT__ADDRESS`
/// would in a deployment, the framework's endpoints move to a second listener at the
/// same paths, and the API's listener no longer serves them (ADR-020).
#[tokio::test]
async fn the_management_listener_takes_the_framework_endpoints() {
    // A prefix of its own, so the variable cannot reach the test beside this one.
    let prefix = "BASIC_EXAMPLE_SPLIT";
    // SAFETY: the variable name is unique to this test.
    unsafe {
        std::env::set_var(
            format!("{prefix}__SERVER__MANAGEMENT__ADDRESS"),
            "127.0.0.1:0",
        )
    };
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(format!(
            "{}/../../examples/kitchen-sink/config.yaml",
            env!("CARGO_MANIFEST_DIR")
        )),
        env_prefix: Some(prefix.to_string()),
        ..Default::default()
    };
    // `from_config` rather than `from_parsed_args`: the test beside this one installed
    // the process's telemetry already.
    let source = ConfigSource::load(&args).unwrap();
    let config = source.server_config(&args).unwrap();
    unsafe { std::env::remove_var(format!("{prefix}__SERVER__MANAGEMENT__ADDRESS")) };
    let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();

    let client = Client::new();
    let api = Service {
        client: client.clone(),
        base: format!("http://{}", parts.local_addr().unwrap()),
    };
    let management = Service {
        client,
        base: format!("http://{}", parts.management_addr().unwrap().unwrap()),
    };
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    health_endpoints_describe_the_service(&management).await;
    let (status, problem) = api.get("/j/health/ready").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(problem["type"], "urn:jenny:problem:not-found");

    let (status, _) = api.get("/api/notes").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = management.get("/api/notes").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

/// With a NATS (`JENNY__MESSAGING__NATS__URL`, as CI and `just test-nats` set it) and a
/// stream named in `applications.my-notes.requests_stream`, an archive request on
/// JetStream archives the note: the JetStream handler calls the same use case as
/// `POST /api/notes/{id}/archive`. Skipped without a NATS.
#[cfg(feature = "messaging")]
#[tokio::test]
async fn an_archive_request_on_jetstream_archives_the_note() {
    let Ok(url) = std::env::var("JENNY__MESSAGING__NATS__URL") else {
        eprintln!("skipping: JENNY__MESSAGING__NATS__URL is not set");
        return;
    };
    let stream = format!("NOTES_{}", Uuid::new_v4().simple());
    let jetstream = jenny::messaging::async_nats::jetstream::new(
        jenny::messaging::async_nats::connect(&url).await.unwrap(),
    );
    jetstream
        .create_stream(jenny::messaging::async_nats::jetstream::stream::Config {
            name: stream.clone(),
            subjects: vec!["notes.requests.>".to_string()],
            ..Default::default()
        })
        .await
        .unwrap();

    // The example's configuration, plus the stream.
    let example = std::fs::read_to_string(format!(
        "{}/../../examples/kitchen-sink/config.yaml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let config = std::env::temp_dir().join(format!("{stream}.yaml"));
    std::fs::write(
        &config,
        example
            .replace(
                "    # requests_stream: NOTES",
                &format!("    requests_stream: {stream}"),
            )
            // Buckets of its own, so the end-to-end test's listing never sees this note.
            .replace(
                "messaging:\n",
                &format!(
                    "messaging:\n  namespace: example-{}\n  nats:\n    url: {url}\n",
                    Uuid::new_v4().simple()
                ),
            ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.to_string_lossy().into_owned()),
        // Not `JENNY`: the environment's namespace would share the other test's buckets.
        env_prefix: Some("JENNY_EXAMPLE_JETSTREAM".to_string()),
        ..Default::default()
    };
    // Without telemetry: the end-to-end test installs it, once per process.
    let source = jenny::server::ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let svc = Service {
        client: Client::new(),
        base: format!("http://{}", parts.local_addr().unwrap()),
    };
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let (_, id) = svc
        .post("/api/notes", json!({ "title": "Requested" }))
        .await;
    let id: Uuid = serde_json::from_value(id["id"].clone()).unwrap();
    jetstream
        .publish(
            "notes.requests.archive",
            json!({ "note": id }).to_string().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();

    let mut archived = false;
    for _ in 0..100 {
        let (_, note) = svc.get(&format!("/api/notes/{id}")).await;
        if note["archived"] == true {
            archived = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(archived, "the request was consumed and the note archived");
    let (_, status) = svc.get("/j/health/status").await;
    assert_eq!(status["consumers"][0]["name"], "kitchen-sink-note-requests");

    handle.shutdown();
    serving.await.unwrap().unwrap();
    jetstream.delete_stream(&stream).await.unwrap();
    let _ = std::fs::remove_file(&config);
}

/// `security.policies`: the example's own files, as `config.yaml` names them.
#[cfg(feature = "security")]
fn policies_section() -> String {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/kitchen-sink/policies"
    );
    format!("  policies:\n    files: [{dir}/]\n    entities: {dir}/entities.json\n")
}

/// With `security.signed_keys` set, the notes API wants a key, and a key restricted to a
/// scope reaches what is in that scope and nothing else (ADR-023). One key is minted
/// offline, as `kitchen-sink keys mint` would, the others over `POST /j/keys` by an operator
/// with a hashed API key. With a revocation list, a revoked key is refused at once.
#[cfg(feature = "security")]
#[tokio::test]
async fn a_scoped_key_reaches_its_scope_and_nothing_else() {
    use jenny::server::keys::{Command, KeysCommand, MintArgs};
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-keys-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let hashed: String = sha2::Sha256::digest(b"operator-secret")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({ hashed: { "id": "operator", "roles": ["Admin", "Writer"] } }).to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             \x20   revocation: {{ store: memory }}\n\
             {policies}\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        env_prefix: Some("BASIC_EXAMPLE_KEYS".to_string()),
        ..Default::default()
    };

    // Offline, with the service's own binary: `kitchen-sink keys mint …`.
    let mint = Command::Keys(KeysCommand::Mint(MintArgs {
        owner: "writer-1".into(),
        scopes: vec!["notes".into()],
        actions: vec![],
        expires: std::time::Duration::from_secs(3600),
        attributes: vec![("roles".into(), json!(["Writer"]))],
    }));
    let offline = jenny::server::keys::run(&mint, &args, &jenny::service!()).unwrap();

    // `from_config`: the end-to-end test installed the process's telemetry already.
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let keys = server.signed_keys().unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let notes = |key: &str| {
        client
            .get(format!("{base}/api/notes"))
            .header("authorization", format!("ApiKey {key}"))
    };
    let status =
        |request: reqwest::RequestBuilder| async move { request.send().await.unwrap().status() };
    let mint_over_http = |key: &str, body: Value| {
        let request = client
            .post(format!("{base}/j/keys"))
            .header("authorization", format!("ApiKey {key}"))
            .json(&body);
        async move {
            let response = request.send().await.unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        }
    };

    // No key, no notes; the offline key reaches them, verified with no lookup.
    assert_eq!(
        status(client.get(format!("{base}/api/notes"))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(status(notes(&offline)).await, StatusCode::OK);
    let created = client
        .post(format!("{base}/api/notes"))
        .header("authorization", format!("ApiKey {offline}"))
        .json(&json!({ "title": "Scoped" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // Other services verify these keys with the published public keys.
    let (code, jwks) = {
        let response = client
            .get(format!("{base}/j/jwks.json"))
            .send()
            .await
            .unwrap();
        (response.status(), response.json::<Value>().await.unwrap())
    };
    assert_eq!(code, StatusCode::OK);
    assert_eq!(jwks["keys"][0]["kid"], "example-1");
    assert!(jwks["keys"][0].get("d").is_none(), "{jwks}");

    // The operator mints a key for another scope: it does not reach the notes.
    let (code, billing) = mint_over_http(
        "operator-secret",
        json!({ "scopes": ["billing"], "expires_in": "10m" }),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{billing}");
    let billing = billing["key"].as_str().unwrap().to_string();
    assert_eq!(status(notes(&billing)).await, StatusCode::FORBIDDEN);
    // The operator itself may, so it is the key that is narrower, not its owner.
    assert_eq!(status(notes("operator-secret")).await, StatusCode::OK);

    // A read-only key on the notes: GET yes, POST no.
    let (_, reader) = mint_over_http(
        "operator-secret",
        json!({ "scopes": ["notes"], "actions": ["GET"], "expires_in": 600 }),
    )
    .await;
    let reader = reader["key"].as_str().unwrap().to_string();
    assert_eq!(status(notes(&reader)).await, StatusCode::OK);
    let write = client
        .post(format!("{base}/api/notes"))
        .header("authorization", format!("ApiKey {reader}"))
        .json(&json!({ "title": "Nope" }));
    assert_eq!(status(write).await, StatusCode::FORBIDDEN);

    // And a signed key cannot mint another.
    let (code, _) = mint_over_http(&offline, json!({ "expires_in": 60 })).await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Revoked, a key is refused: by its owner, presenting it in full...
    let revoke = |caller: &str, jti: &str, body: Value| {
        client
            .delete(format!("{base}/j/keys/{jti}"))
            .header("authorization", format!("ApiKey {caller}"))
            .json(&body)
    };
    let claims = |key: &str| {
        let claims = keys.verify_ignoring_revocation(key).unwrap();
        json!({ "jti": claims.jti, "exp": claims.exp })
    };
    let jti = claims(&offline)["jti"].as_str().unwrap().to_string();
    assert_eq!(
        status(revoke(&offline, &jti, json!({ "key": offline }))).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(status(notes(&offline)).await, StatusCode::UNAUTHORIZED);
    // ...or by an operator Cedar lets `revoke-key`, with its `jti` and `exp` only.
    let reader_claims = claims(&reader);
    assert_eq!(
        status(revoke(
            "operator-secret",
            reader_claims["jti"].as_str().unwrap(),
            json!({ "expires_at": reader_claims["exp"], "reason": "rotated" })
        ))
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(status(notes(&reader)).await, StatusCode::UNAUTHORIZED);

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Over gRPC, each method is an action of its own (ADR-021): the `grpc-readers` policy
/// lets an `example.com` email `Get` and not `Update`, and a key minted for one method
/// calls that one only, though its owner may call every method.
#[cfg(all(feature = "security", feature = "grpc"))]
#[tokio::test]
async fn a_grpc_method_is_an_action_for_policies_and_keys() {
    use jenny::server::keys::{Command, KeysCommand, MintArgs};

    let dir = std::env::temp_dir().join(format!("kitchen-sink-grpc-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}",
            env!("CARGO_MANIFEST_DIR"),
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        env_prefix: Some("BASIC_EXAMPLE_GRPC".to_string()),
        ..Default::default()
    };
    let mint = |owner: &str, actions: &[&str], attributes: Vec<(String, Value)>| {
        let command = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.into(),
            scopes: vec![],
            actions: actions.iter().map(ToString::to_string).collect(),
            expires: std::time::Duration::from_secs(600),
            attributes,
        }));
        jenny::server::keys::run(&command, &args, &jenny::service!()).unwrap()
    };
    let writer = mint("writer-1", &[], vec![("roles".into(), json!(["Writer"]))]);
    // `kitchen-sink keys mint --action /notes.v1.Notes/Get`: the method's full path.
    let only_get = mint(
        "writer-2",
        &["/notes.v1.Notes/Get"],
        vec![("roles".into(), json!(["Writer"]))],
    );
    let reader = mint(
        "reader-1",
        &[],
        vec![("email".into(), json!("ann@example.com"))],
    );

    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let mut anonymous = grpc_client::Notes::connect(addr, None).await;
    assert_eq!(
        anonymous.list(json!({})).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );

    let mut writer = grpc_client::Notes::connect(addr, Some(&writer)).await;
    let created = writer.create(json!({ "title": "Gated" })).await.unwrap();
    let id: Uuid = serde_json::to_value(created).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let update = json!({ "id": id, "title": "Changed" });
    writer.update(update.clone()).await.unwrap();

    let mut only_get = grpc_client::Notes::connect(addr, Some(&only_get)).await;
    only_get.get(id).await.unwrap();
    for refused in [
        only_get.update(update.clone()).await.unwrap_err(),
        only_get.list(json!({})).await.map(|_| ()).unwrap_err(),
    ] {
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    }

    let mut reader = grpc_client::Notes::connect(addr, Some(&reader)).await;
    reader.get(id).await.unwrap();
    reader.list(json!({})).await.unwrap();
    assert_eq!(
        reader.update(update).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With `security.identity.attributes`, a key carries only the declared attributes:
/// an `email` it says is not verified never becomes one, so the `readers` policy on
/// `principal.email` denies, while a verified one and the `roles` still work (ADR-024).
#[cfg(feature = "security")]
#[tokio::test]
async fn only_declared_and_verified_attributes_reach_the_policies() {
    use jenny::server::keys::{Command, KeysCommand, MintArgs};

    let dir = std::env::temp_dir().join(format!("kitchen-sink-identity-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             \x20 identity:\n    attributes:\n\
             \x20     roles:\n        type: {{ set: string }}\n        from: [{{ claim: roles }}, {{ claim: groups }}]\n\
             \x20     email:\n        type: string\n        from: [{{ claim: email, if: email_verified }}]\n\
             \x20     display_name:\n        type: string\n        user_editable: true\n",
            env!("CARGO_MANIFEST_DIR"),
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        env_prefix: Some("BASIC_EXAMPLE_IDENTITY".to_string()),
        ..Default::default()
    };
    let mint = |owner: &str, attributes: Vec<(String, Value)>| {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.into(),
            scopes: vec![],
            actions: vec![],
            expires: std::time::Duration::from_secs(3600),
            attributes,
        }));
        jenny::server::keys::run(&mint, &args, &jenny::service!()).unwrap()
    };
    let unverified = mint(
        "reader-1",
        vec![
            ("email".into(), json!("ada@example.com")),
            ("email_verified".into(), json!(false)),
        ],
    );
    let verified = mint(
        "reader-2",
        vec![
            ("email".into(), json!("grace@example.com")),
            ("email_verified".into(), json!(true)),
        ],
    );
    // `groups` is a declared source of `roles`, so roles still come through it.
    let writer = mint("writer-1", vec![("groups".into(), json!(["Writer"]))]);

    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    assert!(server.identity_schema().is_some());
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let status = |request: reqwest::RequestBuilder, key: &str| {
        let request = request.header("authorization", format!("ApiKey {key}"));
        async move { request.send().await.unwrap().status() }
    };
    let list = || client.get(format!("{base}/api/notes"));
    let create = || {
        client
            .post(format!("{base}/api/notes"))
            .json(&json!({ "title": "Identity" }))
    };

    // Not verified: no `email`, so `readers` does not hold, and nothing else grants it.
    assert_eq!(status(list(), &unverified).await, StatusCode::FORBIDDEN);
    // Verified: it reads, and only reads.
    assert_eq!(status(list(), &verified).await, StatusCode::OK);
    assert_eq!(status(create(), &verified).await, StatusCode::FORBIDDEN);
    // Roles work as before, from the declared source.
    assert_eq!(status(list(), &writer).await, StatusCode::OK);
    assert_eq!(status(create(), &writer).await, StatusCode::CREATED);

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With `security.identity` and stored profiles, a user sets their own `display_name`,
/// which Cedar sees only as `principal.claimed.display_name` (the `named-readers`
/// policy: read, never write), and cannot set the trusted `department`. An admin writes
/// that through the service's own route, gated by Cedar's `write-profile`, and this
/// process sees it at once; a sync job writing past the cache is seen once `cache_ttl`
/// has passed. A stale `If-Match` is 412 (ADR-024).
///
/// A key minted over HTTP keeps a snapshot of its owner: `department` is
/// `on_api_key: reread`, so withdrawing it from the profile after minting reaches the
/// key, while `email` (the default, `snapshot`) stays as the key's snapshot has it.
///
/// Under the default environment prefix, so `just test-postgres` and `just test-nats`
/// keep these profiles in Postgres and NATS, as the notes.
#[cfg(feature = "security")]
#[tokio::test]
async fn a_user_sets_their_profile_and_an_admin_writes_the_trusted_part() {
    use jenny::server::keys::{Command, KeysCommand, MintArgs};
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-profiles-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // Ids of this run's own: a database kept between runs still starts empty for them.
    let run = Uuid::new_v4().simple().to_string();
    let alice = format!("alice-{run}");
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("alice-secret"): { "id": alice },
            hashed("writer-secret"): { "id": format!("writer-{run}"), "roles": ["Writer"] },
            // Only Admin: what lets it through the admin route is `profile-route`, not `writers`.
            hashed("admin-secret"): { "id": format!("admin-{run}"), "roles": ["Admin"] },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             \x20 identity:\n    attributes:\n\
             \x20     roles:\n        type: {{ set: string }}\n        from: [{{ claim: roles }}]\n\
             \x20     department:\n        type: string\n        from: [{{ profile: department }}]\n        on_api_key: reread\n\
             \x20     email:\n        type: string\n        from: [{{ claim: email, if: email_verified }}, {{ profile: email }}]\n\
             \x20     display_name:\n        type: string\n        user_editable: true\n\
             \x20   profiles:\n      cache_ttl: 2s\n\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let signed = jenny::server::keys::run(
        &Command::Keys(KeysCommand::Mint(MintArgs {
            owner: alice.clone(),
            scopes: vec![],
            actions: vec![],
            expires: std::time::Duration::from_secs(3600),
            attributes: vec![],
        })),
        &args,
        &jenny::service!(),
    )
    .unwrap();

    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let server = crate::build(server).unwrap();
    // What a sync job holds: the store itself, past this process's cache.
    let sync_job = server.profiles().expect("wired by build").inner().clone();
    let parts = server.bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let as_ = |request: reqwest::RequestBuilder, key: &str| {
        request.header("authorization", format!("ApiKey {key}"))
    };
    let status =
        |request: reqwest::RequestBuilder| async move { request.send().await.unwrap().status() };
    let list = |key: &str| as_(client.get(format!("{base}/api/notes")), key);
    let create = |key: &str| {
        as_(client.post(format!("{base}/api/notes")), key).json(&json!({ "title": "Profiles" }))
    };
    let own = |key: &str, if_match: Option<&str>, body: Value| {
        let mut request = as_(client.patch(format!("{base}/j/me/profile")), key).json(&body);
        if let Some(tag) = if_match {
            request = request.header("if-match", tag);
        }
        async move {
            let response = request.send().await.unwrap();
            let etag = response
                .headers()
                .get("etag")
                .map(|tag| tag.to_str().unwrap().to_string());
            (
                response.status(),
                etag,
                response.json::<Value>().await.unwrap(),
            )
        }
    };
    let admin_write = |key: &str, body: Value| {
        as_(client.put(format!("{base}/api/profiles/{alice}")), key).json(&body)
    };
    let admin = format!("admin-{run}");

    // Nobody granted alice anything yet.
    assert_eq!(status(list("alice-secret")).await, StatusCode::FORBIDDEN);

    // She gives a display name: Cedar sees it as principal.claimed.display_name, which
    // lets her read and nothing more.
    let (code, etag, body) = own("alice-secret", None, json!({ "display_name": "Alice" })).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "display_name": "Alice" }));
    assert_eq!(etag.as_deref(), Some("\"1\""));
    assert_eq!(status(list("alice-secret")).await, StatusCode::OK);
    assert_eq!(status(create("alice-secret")).await, StatusCode::FORBIDDEN);

    // The trusted `department` is not hers to set.
    let (code, _, body) = own("alice-secret", None, json!({ "department": "editorial" })).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["field"], "department", "{body}");

    // Conditional writes: the version she read, and then a stale one.
    let (code, etag, _) = own(
        "alice-secret",
        Some("\"1\""),
        json!({ "display_name": "Al" }),
    )
    .await;
    assert_eq!((code, etag.as_deref()), (StatusCode::OK, Some("\"2\"")));
    let (code, _, _) = own(
        "alice-secret",
        Some("\"1\""),
        json!({ "display_name": "A." }),
    )
    .await;
    assert_eq!(code, StatusCode::PRECONDITION_FAILED);

    // A signed key is a snapshot of its owner, not its owner: no profile through it.
    let response = client
        .get(format!("{base}/j/me/profile"))
        .header("authorization", format!("ApiKey {signed}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // A writer passes the HTTP gate of the admin route, but Cedar's `write-profile`
    // wants an admin.
    let editorial = json!({ "attributes": { "department": "editorial" } });
    assert_eq!(
        status(admin_write("writer-secret", editorial.clone())).await,
        StatusCode::FORBIDDEN
    );
    let response = admin_write("admin-secret", editorial).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["etag"], "\"3\"");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["attributes"], json!({ "department": "editorial" }));
    assert_eq!(body["claimed"], json!({ "display_name": "Al" }));
    // Written through this process: the `editors` policy holds at once.
    assert_eq!(status(create("alice-secret")).await, StatusCode::CREATED);

    // The same write in binary protobuf, both ways: the free-form maps travel as
    // `google.protobuf.Struct`s (ADR-021), and come back as the JSON wrote them.
    #[cfg(feature = "protobuf")]
    {
        use crate::adapter::inbound::profiles::{ProfileRequest, ProfileResponse};
        use jenny::proto::Message;

        let request: ProfileRequest =
            serde_json::from_value(json!({ "attributes": { "department": "editorial" } })).unwrap();
        let response = as_(
            client.put(format!("{base}/api/profiles/{alice}")),
            "admin-secret",
        )
        .header("content-type", "application/protobuf")
        .header("accept", "application/protobuf")
        .body(request.encode_to_vec())
        .send()
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/protobuf");
        assert!(response.headers().contains_key("etag"));
        let saved = ProfileResponse::decode(response.bytes().await.unwrap()).unwrap();
        let saved = serde_json::to_value(&saved).unwrap();
        assert_eq!(saved["id"], json!(alice));
        assert_eq!(saved["attributes"], json!({ "department": "editorial" }));
        assert_eq!(saved["claimed"], json!({ "display_name": "Al" }));
    }

    // The admin puts themselves in editorial with an example.com email (the `readers`
    // policy), then mints a key over HTTP: a snapshot of the admin as they are now.
    let response = as_(
        client.put(format!("{base}/api/profiles/{admin}")),
        "admin-secret",
    )
    .json(&json!({ "attributes": { "department": "editorial", "email": "ada@example.com" } }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = as_(client.post(format!("{base}/j/keys")), "admin-secret")
        .json(&json!({ "expires_in": 600 }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let minted = response.json::<Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(status(create(&minted)).await, StatusCode::CREATED);

    // A sync job moves alice out of editorial, and takes the admin's department and
    // email away, past the cache: alice is still an editor until `cache_ttl` (2 s) has
    // passed, and not after.
    for id in [&alice, &admin] {
        let current = sync_job.load(id).await.unwrap().unwrap();
        let version = current.version();
        let mut profile = current.into_inner();
        profile.set_attribute("department", Value::Null);
        profile.set_attribute("email", Value::Null);
        sync_job.save(profile, Some(version)).await.unwrap();
    }
    assert_eq!(status(create("alice-secret")).await, StatusCode::CREATED);
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(status(create("alice-secret")).await, StatusCode::FORBIDDEN);
    assert_eq!(status(list("alice-secret")).await, StatusCode::OK);
    // The admin's key followed the reread `department` out of editorial...
    assert_eq!(status(create(&minted)).await, StatusCode::FORBIDDEN);
    // ...while its snapshot's email stands, so `readers` still lets it read; the admin's
    // hashed key reads the profile, which no longer has one.
    assert_eq!(status(list(&minted)).await, StatusCode::OK);
    assert_eq!(status(list("admin-secret")).await, StatusCode::FORBIDDEN);

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With `security.scopes`, scopes are stored beside the notes (ADR-025). The notes are
/// in `Scope::"notes"` (`policies/entities.json`), and `scope-members` lets a member of
/// that scope, or of a scope nested in it, read them: a non-member is denied, and a
/// member removed loses access at once.
///
/// Under the default environment prefix, so `just test-postgres` and `just test-nats`
/// keep these scopes in Postgres and NATS, as the notes.
#[cfg(feature = "security")]
#[tokio::test]
async fn a_scopes_members_read_its_notes_and_a_non_member_is_denied() {
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-scopes-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // Ids of this run's own: a database kept between runs still starts empty for them.
    let run = Uuid::new_v4().simple().to_string();
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("admin-secret"): { "id": format!("admin-{run}"), "roles": ["Admin"] },
            hashed("member-secret"): { "id": format!("member-{run}") },
            hashed("nested-secret"): { "id": format!("nested-{run}") },
            hashed("outsider-secret"): { "id": format!("outsider-{run}") },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             \x20 scopes:\n    refresh_interval: 1s\n    max_staleness: 30s\n\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let as_ = |request: reqwest::RequestBuilder, key: &str| {
        request.header("authorization", format!("ApiKey {key}"))
    };
    let status =
        |request: reqwest::RequestBuilder| async move { request.send().await.unwrap().status() };
    let list = |key: &str| as_(client.get(format!("{base}/api/notes")), key);
    let admin = |request: reqwest::RequestBuilder| as_(request, "admin-secret");

    // Nobody is a member yet.
    for key in ["member-secret", "nested-secret", "outsider-secret"] {
        assert_eq!(status(list(key)).await, StatusCode::FORBIDDEN, "{key}");
    }

    // The `notes` scope, kept between runs in a database; a scope of this run's nested in it.
    let created =
        status(admin(client.post(format!("{base}/j/scopes"))).json(&json!({ "id": "notes" })))
            .await;
    assert!(
        created == StatusCode::CREATED || created == StatusCode::CONFLICT,
        "{created}"
    );
    let team = format!("team-{run}");
    assert_eq!(
        status(
            admin(client.post(format!("{base}/j/scopes")))
                .json(&json!({ "id": team, "parents": ["notes"], "name": "A team" }))
        )
        .await,
        StatusCode::CREATED
    );
    // Only an admin manages them.
    assert_eq!(
        status(
            as_(client.post(format!("{base}/j/scopes")), "outsider-secret")
                .json(&json!({ "id": format!("mine-{run}") }))
        )
        .await,
        StatusCode::FORBIDDEN
    );

    let member = |scope: &str, who: &str| format!("{base}/j/scopes/{scope}/members/{who}-{run}");
    assert_eq!(
        status(admin(client.put(member("notes", "member")))).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(admin(client.put(member(&team, "nested")))).await,
        StatusCode::NO_CONTENT
    );

    // Members read, directly or through the nested scope; the outsider still cannot, and
    // reading is all `scope-members` grants.
    assert_eq!(status(list("member-secret")).await, StatusCode::OK);
    assert_eq!(status(list("nested-secret")).await, StatusCode::OK);
    assert_eq!(status(list("outsider-secret")).await, StatusCode::FORBIDDEN);
    assert_eq!(
        status(
            as_(client.post(format!("{base}/api/notes")), "member-secret")
                .json(&json!({ "title": "Nope" }))
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // Removed, a member loses access at once; the team can then go.
    assert_eq!(
        status(admin(client.delete(member(&team, "nested")))).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(status(list("nested-secret")).await, StatusCode::FORBIDDEN);
    assert_eq!(
        status(admin(client.delete(format!("{base}/j/scopes/{team}")))).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(admin(client.delete(member("notes", "member")))).await,
        StatusCode::NO_CONTENT
    );

    // Readiness includes the stored scopes.
    let ready = client
        .get(format!("{base}/j/health/status"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(ready.to_string().contains("\"scopes\""), "{ready}");

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Delegation through a template (ADR-025): the notes are in `Scope::"shared"` as well
/// (`policies/entities.json`), where membership alone grants nothing. A `Delegate` links
/// the `@delegable` `scope-reader` for a member, who may then read the notes; a
/// non-member cannot be granted and cannot read; unlinked, the member loses access at
/// once.
///
/// Under the default environment prefix, so `just test-postgres` and `just test-nats`
/// keep these scopes and links in Postgres and NATS, as the notes.
#[cfg(feature = "security")]
#[tokio::test]
async fn a_delegate_links_a_template_for_a_member_who_can_then_read() {
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-links-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // Ids of this run's own: a database kept between runs still starts empty for them.
    let run = Uuid::new_v4().simple().to_string();
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("admin-secret"): { "id": format!("admin-{run}"), "roles": ["Admin"] },
            hashed("delegate-secret"): { "id": format!("delegate-{run}"), "roles": ["Delegate"] },
            hashed("member-secret"): { "id": format!("member-{run}") },
            hashed("outsider-secret"): { "id": format!("outsider-{run}") },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             \x20 scopes:\n    refresh_interval: 1s\n    max_staleness: 30s\n\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let as_ = |request: reqwest::RequestBuilder, key: &str| {
        request.header("authorization", format!("ApiKey {key}"))
    };
    let status =
        |request: reqwest::RequestBuilder| async move { request.send().await.unwrap().status() };
    let list = |key: &str| as_(client.get(format!("{base}/api/notes")), key);
    let links = format!("{base}/j/scopes/shared/links");
    let reader_for = |who: &str| json!({ "template": "scope-reader", "principal": { "kind": "user", "id": format!("{who}-{run}") } });

    // `shared`, kept between runs in a database, and this run's member in it.
    let created = status(
        as_(client.post(format!("{base}/j/scopes")), "admin-secret")
            .json(&json!({ "id": "shared" })),
    )
    .await;
    assert!(
        created == StatusCode::CREATED || created == StatusCode::CONFLICT,
        "{created}"
    );
    let member = format!("{base}/j/scopes/shared/members/member-{run}");
    assert_eq!(
        status(as_(client.put(&member), "admin-secret")).await,
        StatusCode::NO_CONTENT
    );
    // Being a member of `shared` grants nothing by itself.
    assert_eq!(status(list("member-secret")).await, StatusCode::FORBIDDEN);

    // The delegate sees what may be linked, and nothing of the other policies.
    let listing: Value = as_(client.get(&links), "delegate-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let templates = listing["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 1, "{listing}");
    assert_eq!(templates[0]["id"], "scope-reader");
    assert_eq!(templates[0]["description"], "Read the notes of a scope");
    for hidden in ["writers", "scope-admins", "minting", "delegates"] {
        assert!(!listing.to_string().contains(hidden), "{hidden}: {listing}");
    }

    // A non-member cannot be granted; the member can, and then reads.
    assert_eq!(
        status(as_(client.post(&links), "delegate-secret").json(&reader_for("outsider"))).await,
        StatusCode::BAD_REQUEST
    );
    let linked = as_(client.post(&links), "delegate-secret")
        .json(&reader_for("member"))
        .send()
        .await
        .unwrap();
    assert_eq!(linked.status(), StatusCode::CREATED);
    let link: Value = linked.json().await.unwrap();
    assert_eq!(status(list("member-secret")).await, StatusCode::OK);
    assert_eq!(status(list("outsider-secret")).await, StatusCode::FORBIDDEN);
    // Reading is all the template grants; and only a delegate links.
    assert_eq!(
        status(
            as_(client.post(format!("{base}/api/notes")), "member-secret")
                .json(&json!({ "title": "Nope" }))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(as_(client.post(&links), "member-secret").json(&reader_for("member"))).await,
        StatusCode::FORBIDDEN
    );

    // Unlinked, the member loses access at once.
    let id = link["id"].as_str().unwrap();
    assert_eq!(
        status(as_(
            client.delete(format!("{links}/{id}")),
            "delegate-secret"
        ))
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(status(list("member-secret")).await, StatusCode::FORBIDDEN);
    assert_eq!(
        status(as_(client.delete(&member), "admin-secret")).await,
        StatusCode::NO_CONTENT
    );

    handle.shutdown();
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The next SSE event on `response`: its `event` and its `data`, as JSON. Heartbeats
/// (comment lines) are skipped.
#[cfg(all(feature = "security", feature = "streams"))]
async fn next_event(response: &mut reqwest::Response, buffer: &mut String) -> (String, Value) {
    let (_, event, data) = next_frame(response, buffer).await;
    (event, data)
}

/// [`next_event`], with the event's `id` when it has one.
#[cfg(all(feature = "security", feature = "streams"))]
async fn next_frame(
    response: &mut reqwest::Response,
    buffer: &mut String,
) -> (Option<String>, String, Value) {
    loop {
        while let Some(end) = buffer.find("\n\n") {
            let frame: String = buffer.drain(..end + 2).collect();
            let field = |name: &str| {
                frame
                    .lines()
                    .find_map(|line| line.strip_prefix(&format!("{name}: ")))
                    .map(str::to_string)
            };
            if let Some(event) = field("event") {
                let data = field("data").unwrap_or_default();
                return (
                    field("id"),
                    event,
                    serde_json::from_str(&data).unwrap_or(Value::Null),
                );
            }
        }
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), response.chunk())
            .await
            .expect("an event within 10 s")
            .unwrap()
            .expect("the stream is still open");
        buffer.push_str(std::str::from_utf8(&chunk).unwrap());
    }
}

/// With `streams`, a note's changes and a scope's notes as Server-Sent Events (ADR-022),
/// and a live note's patches: a `Writer` may follow them (`stream-followers`), a reader
/// who may `GET` every note may not, since no route grant covers `subscribe`. Under the default environment
/// prefix, so `just test-postgres` runs it with the notes in Postgres and their events
/// through the outbox.
#[cfg(all(feature = "security", feature = "streams"))]
#[tokio::test]
async fn a_writer_follows_a_notes_changes_as_server_sent_events() {
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-streams-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = Uuid::new_v4().simple().to_string();
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("writer-secret"): { "id": format!("writer-{run}"), "roles": ["Writer"] },
            hashed("reader-secret"): { "id": format!("reader-{run}"), "email": "reader@example.com" },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let base = format!("http://{}", parts.local_addr().unwrap());
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let as_ = |request: reqwest::RequestBuilder, key: &str| {
        request.header("authorization", format!("ApiKey {key}"))
    };
    let follow = |path: &str, key: &str| {
        as_(client.get(format!("{base}/api{path}")), key)
            .header("accept", "text/event-stream")
            .send()
    };
    let create = |title: &str| {
        let request = as_(client.post(format!("{base}/api/notes")), "writer-secret")
            .json(&json!({ "title": title }));
        async move {
            let created = request.send().await.unwrap();
            assert_eq!(created.status(), StatusCode::CREATED);
            created.json::<Value>().await.unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };

    let id = create("Followed").await;
    let mut note = follow(&format!("/notes/{id}/events"), "writer-secret")
        .await
        .unwrap();
    assert_eq!(note.status(), StatusCode::OK);
    assert_eq!(note.headers()["content-type"], "text/event-stream");
    let mut scope = follow("/notes/events?scope=notes", "writer-secret")
        .await
        .unwrap();
    assert_eq!(scope.status(), StatusCode::OK);

    // A change through the use case (and, with an outbox, through the relay) reaches
    // the note's stream, with what it is about and where.
    let edited = as_(
        client.put(format!("{base}/api/notes/{id}")),
        "writer-secret",
    )
    .json(&json!({ "title": "Followed, edited" }))
    .send()
    .await
    .unwrap();
    assert_eq!(edited.status(), StatusCode::NO_CONTENT);
    let mut buffer = String::new();
    let (event, data) = next_event(&mut note, &mut buffer).await;
    assert_eq!(event, "note.updated");
    assert_eq!(data["resource"], id.as_str());
    assert_eq!(data["scopes"], json!(["notes"]));
    let archived = as_(
        client.post(format!("{base}/api/notes/{id}/archive")),
        "writer-secret",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(archived.status(), StatusCode::NO_CONTENT);
    assert_eq!(next_event(&mut note, &mut buffer).await.0, "note.archived");

    // The scope's stream saw those, and sees a new note in it.
    let other = create("In the scope").await;
    let mut buffer = String::new();
    loop {
        let (event, data) = next_event(&mut scope, &mut buffer).await;
        if event == "note.created" && data["resource"] == other.as_str() {
            break;
        }
    }

    // Resuming gets `reset` first: there is no replay.
    let mut resumed = as_(
        client.get(format!("{base}/api/notes/{other}/events")),
        "writer-secret",
    )
    .header("last-event-id", Uuid::new_v4().to_string())
    .send()
    .await
    .unwrap();
    assert_eq!(
        next_event(&mut resumed, &mut String::new()).await.0,
        "reset"
    );

    // A reader may `GET` the note, and follow nothing: `subscribe` is granted on its own.
    let read = as_(
        client.get(format!("{base}/api/notes/{other}")),
        "reader-secret",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    for path in [
        format!("/notes/{other}/events"),
        "/notes/events?scope=notes".to_string(),
    ] {
        let refused = follow(&path, "reader-secret").await.unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
    }
    // Another scope, a missing note, no scope.
    for (path, expected) in [
        (
            "/notes/events?scope=elsewhere".to_string(),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/notes/{}/events", Uuid::new_v4()),
            StatusCode::NOT_FOUND,
        ),
        ("/notes/events".to_string(), StatusCode::BAD_REQUEST),
    ] {
        let refused = follow(&path, "writer-secret").await.unwrap();
        assert_eq!(refused.status(), expected, "{path}");
    }

    // A live note: read it, follow its patches from that version on, apply each to the
    // copy read, and it is the note as it is now.
    let live = create("Live").await;
    let read = as_(
        client.get(format!("{base}/api/notes/{live}")),
        "writer-secret",
    )
    .send()
    .await
    .unwrap();
    let since = read.headers()["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_string();
    let mut copy: Value = read.json().await.unwrap();
    let mut changes = follow(
        &format!("/notes/{live}/changes?since={since}"),
        "writer-secret",
    )
    .await
    .unwrap();
    assert_eq!(changes.status(), StatusCode::OK);
    let edited = as_(
        client.put(format!("{base}/api/notes/{live}")),
        "writer-secret",
    )
    .json(&json!({ "title": "Live, edited", "body": "and a body" }))
    .send()
    .await
    .unwrap();
    assert_eq!(edited.status(), StatusCode::NO_CONTENT);
    let (version, event, operations) = next_frame(&mut changes, &mut String::new()).await;
    assert_eq!((version.as_deref(), event.as_str()), (Some("2"), "patch"));
    let operations: json_patch::Patch = serde_json::from_value(operations).unwrap();
    json_patch::patch(&mut copy, &operations).unwrap();
    let now = as_(
        client.get(format!("{base}/api/notes/{live}")),
        "writer-secret",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(now.headers()["etag"], "\"2\"");
    assert_eq!(copy, now.json::<Value>().await.unwrap());
    // A copy read before that is told to re-read.
    let mut behind = follow(&format!("/notes/{live}/changes?since=1"), "writer-secret")
        .await
        .unwrap();
    let (_, event, data) = next_frame(&mut behind, &mut String::new()).await;
    assert_eq!((event.as_str(), data), ("reset", json!({ "version": 2 })));
    // The reader may read it, and not follow it.
    let refused = follow(&format!("/notes/{live}/changes"), "reader-secret")
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    // Open streams do not hold the shutdown: they end when the listeners close.
    handle.shutdown();
    serving.await.unwrap().unwrap();
    drop((note, scope, resumed, changes, behind));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With `streams` and `grpc`, the same streams as gRPC methods (ADR-022): a `Writer`
/// follows a note's events (`WatchEvents`) and its patches (`Watch`), through the gate
/// and `subscribe` like over SSE; a reader may not. Under the default environment prefix,
/// so `just test-postgres` and `just test-nats` run it against their stores too.
#[cfg(all(feature = "security", feature = "streams", feature = "grpc"))]
#[tokio::test]
async fn a_writer_follows_a_note_over_grpc() {
    use jenny::grpc::streams::{
        Change, StreamEvent, Subscribe, WatchRequest, change, stream_event, to_json,
    };
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-grpc-streams-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = Uuid::new_v4().simple().to_string();
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("writer-secret"): { "id": format!("writer-{run}"), "roles": ["Writer"] },
            hashed("reader-secret"): { "id": format!("reader-{run}"), "email": "reader@example.com" },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let base = format!("http://{addr}");
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();
    let as_writer =
        |request: reqwest::RequestBuilder| request.header("authorization", "ApiKey writer-secret");
    let created = as_writer(client.post(format!("{base}/api/notes")))
        .json(&json!({ "title": "Followed over gRPC" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = created.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let edit = |title: &str| {
        let request = as_writer(client.put(format!("{base}/api/notes/{id}")))
            .json(&json!({ "title": title }));
        async move {
            assert_eq!(
                request.send().await.unwrap().status(),
                StatusCode::NO_CONTENT
            );
        }
    };
    async fn next<T>(message: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), message)
            .await
            .expect("a message within 10 s")
    }

    let mut writer = grpc_client::Notes::connect(addr, Some("writer-secret")).await;
    let subscribe = Subscribe {
        resource: id.clone(),
        ..Default::default()
    };
    let mut events = writer
        .stream::<_, StreamEvent>("/notes.v1.Notes/WatchEvents", subscribe.clone())
        .await
        .unwrap();
    // The copy a live note's patches apply to, and the version it was read at.
    let read = as_writer(client.get(format!("{base}/api/notes/{id}")))
        .send()
        .await
        .unwrap();
    let since: u64 = read.headers()["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .parse()
        .unwrap();
    let mut copy: Value = read.json().await.unwrap();
    let mut changes = writer
        .stream::<_, Change>(
            "/notes.v1.Notes/Watch",
            WatchRequest {
                id: id.clone(),
                since,
            },
        )
        .await
        .unwrap();

    edit("Followed over gRPC, edited").await;
    match next(events.message()).await.unwrap().unwrap().kind {
        Some(stream_event::Kind::Event(event)) => {
            assert_eq!(event.name, "note.updated");
            assert_eq!(event.resource, id);
            assert_eq!(event.scopes, ["notes"]);
            assert_eq!(to_json(event.payload.as_ref().unwrap())["id"], id.as_str());
        }
        other => panic!("not an event: {other:?}"),
    }
    match next(changes.message()).await.unwrap().unwrap().kind {
        Some(change::Kind::Patch(patch)) => {
            assert_eq!(patch.version, since + 1);
            let operations = Value::Array(patch.operations.iter().map(to_json).collect());
            let operations: json_patch::Patch = serde_json::from_value(operations).unwrap();
            json_patch::patch(&mut copy, &operations).unwrap();
        }
        other => panic!("not a patch: {other:?}"),
    }
    let now = as_writer(client.get(format!("{base}/api/notes/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(copy, now.json::<Value>().await.unwrap());

    // A reader may `Get` the note over gRPC, and follow nothing; a missing note is
    // NOT_FOUND.
    let mut reader = grpc_client::Notes::connect(addr, Some("reader-secret")).await;
    reader.get(id.parse().unwrap()).await.unwrap();
    let refused = reader
        .stream::<_, StreamEvent>("/notes.v1.Notes/WatchEvents", subscribe)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    let missing = writer
        .stream::<_, Change>(
            "/notes.v1.Notes/Watch",
            WatchRequest {
                id: Uuid::new_v4().to_string(),
                since: 0,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code(), tonic::Code::NotFound);

    // Open streams do not hold the shutdown: they end when the listeners close.
    handle.shutdown();
    serving.await.unwrap().unwrap();
    drop((events, changes));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With `websocket`, a note's socket (ADR-022): the handshake passes the gate and
/// `subscribe` like the note's SSE stream, its events arrive as text frames, and a rename
/// sent on it goes through the `rename` use case, which authorizes each message itself.
/// Under the default environment prefix, so `just test-postgres` and `just test-nats`
/// run it against their stores too; `test-postgres` runs it apart from the SSE test, as
/// both servers would relay from the one outbox table.
#[cfg(all(feature = "security", feature = "websocket"))]
#[tokio::test]
async fn a_writer_follows_and_renames_a_note_over_a_websocket() {
    use sha2::Digest;
    use tokio_tungstenite::tungstenite::Error as WsError;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let dir = std::env::temp_dir().join(format!("kitchen-sink-socket-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = Uuid::new_v4().simple().to_string();
    let hashed = |secret: &str| -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let store = dir.join("api-keys.json");
    std::fs::write(
        &store,
        json!({
            hashed("writer-secret"): { "id": format!("writer-{run}"), "roles": ["Writer"] },
            hashed("reader-secret"): { "id": format!("reader-{run}"), "email": "reader@example.com" },
        })
        .to_string(),
    )
    .unwrap();
    let policies = policies_section();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "service_name: kitchen-sink\n\
             server:\n  shutdown_delay_seconds: 0\n\
             security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        path: {}/../../docs/data/test-keys/ed25519.pem\n\
             {policies}\
             applications:\n  my-notes:\n    api_keys: {{ path: {}, static_load: true }}\n",
            env!("CARGO_MANIFEST_DIR"),
            store.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(config.display().to_string()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let server_config = source.server_config(&args).unwrap();
    let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let base = format!("http://{addr}");
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let client = Client::new();

    let created = client
        .post(format!("{base}/api/notes"))
        .header("authorization", "ApiKey writer-secret")
        .json(&json!({ "title": "Before", "body": "kept" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = created.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = |key: &str| {
        let mut request = format!("ws://{addr}/api/notes/{id}/socket")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("authorization", format!("ApiKey {key}").parse().unwrap());
        headers.insert("sec-websocket-protocol", "jenny.json".parse().unwrap());
        tokio_tungstenite::connect_async(request)
    };
    let (mut socket, response) = open("writer-secret").await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "jenny.json");

    // A rename through the use case: answered on the socket, and its event follows (with
    // an outbox, through the relay), in whichever order they arrive.
    socket_send(&mut socket, json!({ "title": "Renamed" })).await;
    let (mut renamed, mut updated) = (false, false);
    while !(renamed && updated) {
        let frame = socket_next(&mut socket).await;
        if frame["renamed"] == id.as_str() {
            renamed = true;
        } else if frame["event"] == "note.updated" {
            assert_eq!(frame["resource"], id.as_str());
            assert_eq!(frame["scopes"], json!(["notes"]));
            updated = true;
        } else {
            panic!("unexpected frame {frame}");
        }
    }
    let note = client
        .get(format!("{base}/api/notes/{id}"))
        .header("authorization", "ApiKey writer-secret")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        (note["title"].as_str(), note["body"].as_str()),
        (Some("Renamed"), Some("kept"))
    );

    // What the use case refuses is answered on the socket, which stays open.
    socket_send(&mut socket, json!({ "title": "  " })).await;
    assert_eq!(socket_next(&mut socket).await["error"]["status"], 400);
    // The note is the route's: a message cannot name another.
    socket_send(
        &mut socket,
        json!({ "note": Uuid::new_v4(), "title": "Elsewhere" }),
    )
    .await;
    let refused = socket_next(&mut socket).await;
    assert_eq!(
        refused["error"]["type"], "urn:jenny:problem:invalid",
        "{refused}"
    );

    // A reader may `GET` the note and open no socket: `subscribe` is granted on its own.
    match open("reader-secret").await {
        Err(WsError::Http(response)) => assert_eq!(response.status(), StatusCode::FORBIDDEN),
        other => panic!("the reader's handshake: {other:?}"),
    }

    // The listeners close: so does the socket, with 1001 (going away).
    handle.shutdown();
    assert_eq!(socket_next(&mut socket).await, json!({ "closed": 1001 }));
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The next text frame as JSON, or `{ "closed": <code> }`; pings and pongs are skipped.
#[cfg(all(feature = "security", feature = "websocket"))]
async fn socket_next<S>(socket: &mut S) -> Value
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("a frame within 10 s")
            .expect("the socket is open")
            .unwrap();
        match frame {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(frame) => return json!({ "closed": frame.map(|f| u16::from(f.code)) }),
            _ => {}
        }
    }
}

#[cfg(all(feature = "security", feature = "websocket"))]
async fn socket_send<S>(socket: &mut S, message: Value)
where
    S: futures::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    use futures::SinkExt;
    socket
        .send(tokio_tungstenite::tungstenite::Message::text(
            message.to_string(),
        ))
        .await
        .unwrap();
}

/// The protobuf contract of the notes API, as the DTOs derive it and the gRPC service
/// declares it (ADR-021).
///
/// It fails when the committed file differs from what the derives and the service
/// render now, and lists what would break clients. After a deliberate change, rerun it
/// with `UPDATE_PROTO=1` to rewrite the file, and commit both together;
/// `cargo jenny proto` does the same in a generated project.
///
/// The committed file holds the streaming methods, so it is compared whole only with
/// `streams` too.
#[cfg(all(feature = "grpc", feature = "streams"))]
#[test]
fn the_committed_notes_contract_is_current() {
    use crate::adapter::inbound::grpc;

    grpc::contract()
        .service(notes_service().descriptor().clone())
        .assert_committed(NOTES_PROTO);
}

#[cfg(feature = "protobuf")]
const NOTES_PROTO: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/kitchen-sink/proto/notes.v1.proto"
);

/// The gRPC service with its streams, over memory stores: only its descriptor is used.
#[cfg(all(feature = "grpc", feature = "streams"))]
fn notes_service() -> jenny::grpc::GrpcRoutes<crate::application::Notes> {
    use jenny::domain::ValueKind;
    use jenny::memory::{Memory, MemoryBlobs, MemoryFeed};
    use jenny::port::Events;

    use std::sync::Arc;

    let feed = Arc::new(MemoryFeed::new());
    let notes = crate::application::Notes::new(
        Arc::new(
            Memory::<crate::domain::model::Note>::new().queryable([("title", ValueKind::Text)]),
        ),
        Arc::new(MemoryBlobs::new()),
        Arc::new(crate::adapter::outbound::links::MemoryLinks::default()),
        Events::new(feed.clone()),
    );
    crate::adapter::inbound::grpc::methods(&notes, feed)
}

/// Without `grpc` the service and its own messages are not built, and without `streams`
/// its streaming methods and jenny's stream messages, so what is built is checked block
/// by block against the committed file.
#[cfg(all(feature = "protobuf", not(all(feature = "grpc", feature = "streams"))))]
#[test]
fn the_committed_notes_contract_holds_what_is_built() {
    let committed = std::fs::read_to_string(NOTES_PROTO)
        .unwrap()
        .replace("\r\n", "\n");
    #[cfg(feature = "grpc")]
    let rendered = crate::adapter::inbound::grpc::contract().render();
    #[cfg(not(feature = "grpc"))]
    let rendered = crate::adapter::inbound::rest::contract().render();
    for block in rendered
        .split("\n\n")
        .filter(|block| block.contains("message "))
    {
        assert!(committed.contains(block), "not in notes.v1.proto:\n{block}");
    }
    #[cfg(feature = "grpc")]
    for method in crate::adapter::inbound::grpc::methods()
        .descriptor()
        .methods
        .iter()
    {
        let declared = format!("  rpc {}(", method.name);
        assert!(
            committed.contains(&declared),
            "not in notes.v1.proto: {declared}"
        );
    }
}

/// The same for the admin profile route, which only exists with `security`.
#[cfg(all(feature = "protobuf", feature = "security"))]
#[test]
fn the_committed_profiles_contract_is_current() {
    use crate::adapter::inbound::profiles::{ProfileRequest, ProfileResponse};

    jenny::proto::ProtoContract::new("profiles.v1")
        .message::<ProfileRequest>()
        .message::<ProfileResponse>()
        .assert_committed(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/kitchen-sink/proto/profiles.v1.proto"
        ));
}
