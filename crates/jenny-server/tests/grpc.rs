//! gRPC beside REST (ADR-021), against real listeners on port 0: the shared API
//! listener (HTTP/1.1 REST and h2c gRPC in plain text, ALPN `h2` with TLS), a gRPC
//! listener of its own with TLS, client certificates, health and reflection.
#![cfg(feature = "grpc")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use jenny_core::domain::{AuthenticationError, Credentials, Principal};
use jenny_core::port::Context;
use jenny_core::port::outbound::Authenticator;
use jenny_core::proto::ProtoContract;
use jenny_grpc::health::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
use jenny_grpc::security::Authentication;
use jenny_grpc::{GrpcAdapter, GrpcResult, GrpcRoutes, State};
use jenny_macros::Dto;
use jenny_rest::{RestAdapter, Routes};
use jenny_server::{ConfigSource, JennyServer, ServerArgs, ServerParts};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tonic::Code;
use tonic_prost::ProstCodec;

/// Who called: the request id and the principal.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Ping {
    #[dto(tag = 1)]
    text: String,
}

/// The answer.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Pong {
    #[dto(tag = 1)]
    text: String,
    #[dto(tag = 2)]
    principal: String,
}

async fn ping(State(()): State<()>, cx: Context, request: Ping) -> GrpcResult<Pong> {
    Ok(Pong {
        text: request.text,
        principal: cx
            .principal()
            .map(|principal| principal.id().to_string())
            .unwrap_or_else(|| "anonymous".into()),
    })
}

/// Certificates name their principal by the common name `client`.
struct ByCertificate;

#[async_trait]
impl Authenticator for ByCertificate {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        match credentials {
            Credentials::Certificate(_) => Ok(Principal::builder("certified").build()),
            _ => Err(AuthenticationError::unauthenticated("certificates only")),
        }
    }
}

fn grpc(authenticated: bool) -> GrpcAdapter {
    let adapter = GrpcAdapter::new("grpc-test")
        .unwrap()
        .contract(
            ProtoContract::new("ping.v1")
                .message::<Ping>()
                .message::<Pong>(),
        )
        .mount(
            "pings",
            GrpcRoutes::service("ping.v1.Pings").unary("Ping", ping),
        )
        .unwrap();
    if authenticated {
        adapter.authenticate(Authentication::optional(Arc::new(ByCertificate)))
    } else {
        adapter
    }
}

fn server(yaml: &str, adapter: GrpcAdapter) -> anyhow::Result<JennyServer> {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_GRPC_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("grpc-test", "1.0.0"),
    )?
    .register(
        RestAdapter::new("grpc-test")?
            .mount(Routes::new("rest").get("/rest", || async { "rest" }))?,
    )?
    .register_grpc(adapter)
}

async fn bind(yaml: &str, adapter: GrpcAdapter) -> ServerParts {
    server(yaml, adapter).unwrap().bind().await.unwrap()
}

/// An HTTP/2 connection as a tower service for `tonic::client::Grpc`.
#[derive(Clone)]
struct H2(hyper::client::conn::http2::SendRequest<tonic::body::Body>);

impl tower::Service<http::Request<tonic::body::Body>> for H2 {
    type Response = http::Response<hyper::body::Incoming>;
    type Error = hyper::Error;
    type Future = BoxFuture<'static, Result<Self::Response, hyper::Error>>;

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

type Client = tonic::client::Grpc<H2>;

async fn h2<IO>(io: IO, scheme: &str) -> Client
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(io))
            .await
            .unwrap();
    tokio::spawn(connection);
    tonic::client::Grpc::with_origin(H2(sender), format!("{scheme}://localhost").parse().unwrap())
}

async fn h2c(addr: SocketAddr) -> Client {
    h2(TcpStream::connect(addr).await.unwrap(), "http").await
}

async fn call_ping(
    client: &mut Client,
    text: &str,
) -> Result<tonic::Response<Pong>, tonic::Status> {
    client.ready().await.unwrap();
    client
        .unary::<Ping, Pong, _>(
            tonic::Request::new(Ping { text: text.into() }),
            http::uri::PathAndQuery::from_static("/ping.v1.Pings/Ping"),
            ProstCodec::default(),
        )
        .await
}

async fn health(client: &mut Client) -> Result<i32, tonic::Status> {
    client.ready().await.unwrap();
    client
        .unary::<HealthCheckRequest, HealthCheckResponse, _>(
            tonic::Request::new(HealthCheckRequest::default()),
            http::uri::PathAndQuery::from_static("/grpc.health.v1.Health/Check"),
            ProstCodec::default(),
        )
        .await
        .map(|response| response.into_inner().status)
}

async fn reflection_answers(client: &mut Client) -> Result<(), tonic::Status> {
    use jenny_grpc::reflection::{
        MessageRequest, ServerReflectionRequest, ServerReflectionResponse,
    };
    client.ready().await.unwrap();
    let request = ServerReflectionRequest {
        host: String::new(),
        message_request: Some(MessageRequest::ListServices(String::new())),
    };
    let mut answers = client
        .streaming::<_, ServerReflectionRequest, ServerReflectionResponse, _>(
            tonic::Request::new(futures::stream::iter([request])),
            http::uri::PathAndQuery::from_static(
                "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
            ),
            ProstCodec::default(),
        )
        .await?
        .into_inner();
    answers.message().await?.expect("an answer");
    Ok(())
}

/// `GET path` over plain HTTP/1.1: status and body.
async fn http1(addr: SocketAddr, path: &str) -> (u16, String) {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(
        TcpStream::connect(addr).await.unwrap(),
    ))
    .await
    .unwrap();
    tokio::spawn(connection);
    let response = sender
        .send_request(
            hyper::Request::get(path)
                .header(hyper::header::HOST, "localhost")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn the_api_listener_serves_http1_rest_and_h2c_grpc_on_one_port() {
    let parts = bind("", grpc(false)).await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    assert_eq!(http1(addr, "/api/rest").await, (200, "rest".to_string()));

    let mut client = h2c(addr).await;
    let response = call_ping(&mut client, "hello").await.unwrap();
    assert!(response.metadata().get("x-request-id").is_some());
    assert_eq!(response.into_inner().text, "hello");
    // Health is on by default, beside the probes; reflection is off.
    assert_eq!(
        health(&mut client).await.unwrap(),
        ServingStatus::Serving as i32
    );
    assert_eq!(
        reflection_answers(&mut client).await.unwrap_err().code(),
        Code::Unimplemented
    );
}

#[tokio::test]
async fn health_reports_not_serving_once_shutdown_begins() {
    let parts = bind("server:\n  shutdown_delay_seconds: 5\n", grpc(false)).await;
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    tokio::spawn(parts.serve());
    let mut client = h2c(addr).await;
    assert_eq!(
        health(&mut client).await.unwrap(),
        ServingStatus::Serving as i32
    );
    handle.shutdown();
    let mut status = 0;
    for _ in 0..50 {
        status = health(&mut client).await.unwrap();
        if status == ServingStatus::NotServing as i32 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, ServingStatus::NotServing as i32);
}

// --- TLS -------------------------------------------------------------------------------

struct Ca(CertifiedIssuer<'static, KeyPair>);

struct Issued {
    cert: String,
    key: String,
}

impl Ca {
    fn new(name: &str) -> Self {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        Self(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    fn issue(&self, params: CertificateParams) -> Issued {
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.0).unwrap();
        Issued {
            cert: cert.pem(),
            key: key.serialize_pem(),
        }
    }

    fn server(&self) -> Issued {
        self.issue(CertificateParams::new(vec!["localhost".to_string()]).unwrap())
    }

    fn client(&self, cn: &str) -> Issued {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, cn);
        self.issue(params)
    }
}

/// A `tls:` block (indented `indent` spaces) serving a certificate of `server_ca`,
/// asking for an optional client certificate of `client_ca`.
fn tls_yaml(dir: &tempfile::TempDir, server_ca: &Ca, client_ca: &Ca, indent: usize) -> String {
    let issued = server_ca.server();
    let (cert, key, ca) = (
        dir.path().join("server.crt"),
        dir.path().join("server.key"),
        dir.path().join("ca.crt"),
    );
    std::fs::write(&cert, issued.cert).unwrap();
    std::fs::write(&key, issued.key).unwrap();
    std::fs::write(&ca, client_ca.0.pem()).unwrap();
    let pad = " ".repeat(indent);
    format!(
        "{pad}cert: {}\n{pad}key: {}\n{pad}client_ca: {}\n{pad}client_auth: optional\n",
        cert.display(),
        key.display(),
        ca.display()
    )
}

async fn tls(
    addr: SocketAddr,
    trust: &Ca,
    client: Option<&Issued>,
    alpn: &[u8],
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(trust.0.pem().as_bytes()).unwrap())
        .unwrap();
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let mut config = match client {
        Some(issued) => builder
            .with_client_auth_cert(
                vec![CertificateDer::from_pem_slice(issued.cert.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(issued.key.as_bytes()).unwrap(),
            )
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![alpn.to_vec()];
    TlsConnector::from(Arc::new(config))
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn over_tls_grpc_takes_alpn_h2_and_a_client_certificate_authenticates_it() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server:\n  tls:\n{}",
        tls_yaml(&dir, &server_ca, &client_ca, 4)
    );
    let parts = bind(&yaml, grpc(true)).await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    // REST over HTTP/1.1 on the same TLS listener.
    let stream = tls(addr, &server_ca, None, b"http/1.1").await;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let response = sender
        .send_request(
            hyper::Request::get("/api/rest")
                .header(hyper::header::HOST, "localhost")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let mut anonymous = h2(tls(addr, &server_ca, None, b"h2").await, "https").await;
    assert_eq!(
        call_ping(&mut anonymous, "a")
            .await
            .unwrap()
            .into_inner()
            .principal,
        "anonymous"
    );
    let client = client_ca.client("client");
    let mut certified = h2(tls(addr, &server_ca, Some(&client), b"h2").await, "https").await;
    assert_eq!(
        call_ping(&mut certified, "b")
            .await
            .unwrap()
            .into_inner()
            .principal,
        "certified"
    );
}

#[tokio::test]
async fn a_grpc_listener_of_its_own_with_tls_takes_grpc_from_the_api_listener() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server:\n  grpc:\n    address: \"127.0.0.1:0\"\n    tls:\n{}  endpoints:\n    \
         grpc_reflection:\n      enabled: true\n",
        tls_yaml(&dir, &server_ca, &client_ca, 6)
    );
    let parts = bind(&yaml, grpc(true)).await;
    let api = parts.local_addr().unwrap();
    let grpc = parts.grpc_addr().unwrap().unwrap();
    tokio::spawn(parts.serve());

    // The API listener keeps REST and refuses the application's gRPC.
    assert_eq!(http1(api, "/api/rest").await.0, 200);
    let mut shared = h2c(api).await;
    assert_eq!(
        call_ping(&mut shared, "x").await.unwrap_err().code(),
        Code::Unimplemented
    );

    let client = client_ca.client("client");
    let mut own = h2(tls(grpc, &server_ca, Some(&client), b"h2").await, "https").await;
    assert_eq!(
        call_ping(&mut own, "y")
            .await
            .unwrap()
            .into_inner()
            .principal,
        "certified"
    );
    // Health and reflection follow the services onto it.
    assert_eq!(
        health(&mut own).await.unwrap(),
        ServingStatus::Serving as i32
    );
    reflection_answers(&mut own).await.unwrap();
}

#[tokio::test]
async fn misplaced_grpc_settings_stop_the_service_naming_the_key() {
    let bind_err = async |yaml: &str| match server(yaml, grpc(false)).unwrap().bind().await {
        Ok(_) => panic!("must not bind: {yaml}"),
        Err(e) => format!("{e:#}"),
    };
    let error = bind_err("server:\n  endpoints:\n    grpc_health:\n      path: /x\n").await;
    assert!(
        error.contains("`server.endpoints.grpc_health.path`"),
        "{error}"
    );
    let error =
        bind_err("server:\n  endpoints:\n    grpc_health:\n      listener: management\n").await;
    assert!(error.contains("`server.management` is"), "{error}");
    let error = bind_err(
        "server:\n  endpoints:\n    grpc_reflection:\n      enabled: true\n      listener: grpc\n",
    )
    .await;
    assert!(error.contains("`server.grpc.address` is not"), "{error}");
    let error = bind_err("server:\n  endpoints:\n    probes:\n      listener: grpc\n").await;
    assert!(error.contains("gRPC groups"), "{error}");
    let error = bind_err("server:\n  grpc:\n    tls:\n      cert: a\n      key: b\n").await;
    assert!(error.contains("`server.grpc.tls`"), "{error}");
}

#[tokio::test]
async fn two_grpc_adapters_of_one_name_are_refused() {
    let error = server("", grpc(false))
        .unwrap()
        .register_grpc(grpc(false))
        .err()
        .unwrap();
    assert!(error.to_string().contains("registered already"), "{error}");
}

/// One Cedar gate for both protocols (ADR-021, Decisions 9), with the reference HTTP
/// schema and gRPC's declarations merged into it.
#[cfg(feature = "security")]
mod cedar {
    use super::*;
    use jenny_core::domain::{CredentialDescriptor, CredentialKind};
    use jenny_grpc::GrpcRouter;
    use jenny_grpc::security::Authorization;
    use jenny_security::CedarAuthorizer;
    use tower::ServiceExt as _;

    /// `Bearer <who>` is the user `<who>`, with the role of the same name; `Bearer
    /// key` a key restricted to `/ping.v1.Pings/Ping`.
    struct Tokens;

    #[async_trait]
    impl Authenticator for Tokens {
        async fn authenticate(
            &self,
            credentials: &Credentials,
        ) -> Result<Principal, AuthenticationError> {
            let Credentials::JsonWebToken(who) = credentials else {
                return Err(AuthenticationError::unauthenticated("tokens only"));
            };
            let principal =
                Principal::builder(who.as_str()).with_attribute("roles", [who.as_str()]);
            Ok(match who.as_str() {
                "key" => principal
                    .with_attribute("roles", ["Admin"])
                    .build()
                    .with_credential(
                        CredentialDescriptor::new(CredentialKind::SignedKey)
                            .with_actions(["/ping.v1.Pings/Ping"]),
                    ),
                _ => principal.build(),
            })
        }
    }

    const POLICIES: &str = r#"
        // One policy for the resource, whatever the protocol.
        permit (principal in Role::"Reader", action, resource in Resource::"urn:grpc-test:pings");
        // One method and not the other.
        permit (principal in Role::"Pinger", action == Action::"/ping.v1.Pings/Ping", resource);
        permit (principal in Role::"Admin", action, resource);
    "#;

    fn authorizer(adapter: &GrpcAdapter) -> Arc<CedarAuthorizer> {
        let schema = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/http.cedarschema"
        );
        Arc::new(
            CedarAuthorizer::new(POLICIES)
                .unwrap()
                .with_schema_fragment(adapter.cedar_schema().unwrap())
                .unwrap()
                .with_schema_file(schema)
                .unwrap(),
        )
    }

    fn adapter() -> GrpcAdapter {
        GrpcAdapter::new("grpc-test")
            .unwrap()
            .contract(
                ProtoContract::new("ping.v1")
                    .message::<Ping>()
                    .message::<Pong>(),
            )
            .mount(
                "pings",
                GrpcRoutes::service("ping.v1.Pings")
                    .unary("Ping", ping)
                    .unary("Shout", ping),
            )
            .unwrap()
    }

    struct Both {
        rest: axum::Router,
        grpc: tonic::client::Grpc<GrpcRouter>,
    }

    fn both() -> Both {
        let adapter = adapter();
        let authorizer = authorizer(&adapter);
        let authenticator = Arc::new(Tokens);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        std::mem::forget(stop);
        let grpc = GrpcRouter::new(stopping)
            .adapter(
                adapter
                    .authenticate(Authentication::required(authenticator.clone()))
                    .authorize(Authorization::new(authorizer.clone())),
                1024,
            )
            .unwrap();
        let rest = RestAdapter::new("grpc-test")
            .unwrap()
            .mount(Routes::new("pings").get("/pings", || async { "pong" }))
            .unwrap()
            .mount(Routes::new("other").get("/other", || async { "other" }))
            .unwrap()
            .layer(jenny_rest::security::Authorization::new(authorizer))
            .layer(jenny_rest::security::Authentication::required(
                authenticator,
            ));
        Both {
            rest: rest.into_router(),
            grpc: tonic::client::Grpc::new(grpc),
        }
    }

    impl Both {
        async fn rest(&self, path: &str, who: &str) -> u16 {
            self.rest
                .clone()
                .oneshot(
                    http::Request::get(path)
                        .header("authorization", format!("Bearer {who}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
                .as_u16()
        }

        async fn grpc(&mut self, method: &'static str, who: &str) -> Code {
            self.grpc.ready().await.unwrap();
            let mut request = tonic::Request::new(Ping::default());
            request
                .metadata_mut()
                .insert("authorization", format!("Bearer {who}").parse().unwrap());
            match self
                .grpc
                .unary::<Ping, Pong, _>(
                    request,
                    http::uri::PathAndQuery::from_static(method),
                    ProstCodec::default(),
                )
                .await
            {
                Ok(_) => Code::Ok,
                Err(status) => status.code(),
            }
        }
    }

    #[tokio::test]
    async fn a_resource_policy_covers_the_rest_route_and_the_grpc_methods_alike() {
        let mut both = both();
        assert_eq!(both.rest("/api/pings", "Reader").await, 200);
        assert_eq!(both.grpc("/ping.v1.Pings/Ping", "Reader").await, Code::Ok);
        assert_eq!(both.grpc("/ping.v1.Pings/Shout", "Reader").await, Code::Ok);
        // Another resource of the same adapter is not covered.
        assert_eq!(both.rest("/api/other", "Reader").await, 403);
    }

    #[tokio::test]
    async fn a_policy_on_one_method_allows_it_and_not_the_other() {
        let mut both = both();
        assert_eq!(both.grpc("/ping.v1.Pings/Ping", "Pinger").await, Code::Ok);
        assert_eq!(
            both.grpc("/ping.v1.Pings/Shout", "Pinger").await,
            Code::PermissionDenied
        );
        // A REST action is not a gRPC method.
        assert_eq!(both.rest("/api/pings", "Pinger").await, 403);
    }

    #[tokio::test]
    async fn a_key_restricted_to_one_method_calls_only_that_one() {
        let mut both = both();
        assert_eq!(both.grpc("/ping.v1.Pings/Ping", "key").await, Code::Ok);
        assert_eq!(
            both.grpc("/ping.v1.Pings/Shout", "key").await,
            Code::PermissionDenied
        );
        assert_eq!(both.rest("/api/pings", "key").await, 403);
    }

    #[test]
    fn a_schema_that_declares_grpc_service_itself_is_refused() {
        let adapter = adapter();
        let schema = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/http.cedarschema"
        ))
        .unwrap()
            + "\nentity GrpcService in [Resource];\n";
        assert!(
            CedarAuthorizer::new(POLICIES)
                .unwrap()
                .with_schema_fragment(adapter.cedar_schema().unwrap())
                .unwrap()
                .with_schema(&schema)
                .is_err()
        );
    }
}

/// gRPC streams on a real server (ADR-022): the same `server.streams` limits as the
/// SSE routes, and Cedar's `subscribe` merged beside gRPC's declarations.
#[cfg(all(feature = "streams", feature = "security"))]
mod streams {
    use super::*;
    use jenny_core::streams::EventStream;
    use jenny_grpc::security::Authorization;
    use jenny_grpc::streams::{StreamEvent, Subscribe};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// `Bearer <who>` is the user `<who>`.
    struct ByName;

    #[async_trait]
    impl Authenticator for ByName {
        async fn authenticate(
            &self,
            credentials: &Credentials,
        ) -> Result<Principal, AuthenticationError> {
            Ok(Principal::builder(credentials.secret().unwrap_or_default()).build())
        }
    }

    const POLICIES: &str = r#"
        permit (principal, action == Action::"GET", resource);
        permit (principal, action == Action::"/notes.v1.Notes/WatchAll", resource);
        permit (principal == User::"root", action == Action::"subscribe", resource == Adapter::"urn:my-notes");
    "#;

    async fn serve(dir: &std::path::Path) -> (jenny_server::ServerHandle, SocketAddr) {
        let http = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/http.cedarschema"
        ))
        .unwrap();
        std::fs::write(dir.join("notes.cedar"), POLICIES).unwrap();
        std::fs::write(dir.join("schema.cedarschema"), http).unwrap();
        let yaml = format!(
            "server:\n  shutdown_delay_seconds: 0\n  streams: {{ max_per_principal: 1 }}\n\
             security:\n  policies:\n    files: [{}]\n    schema: {}\n",
            dir.join("notes.cedar").display(),
            dir.join("schema.cedarschema").display(),
        );
        let config = dir.join("config.yaml");
        std::fs::write(&config, yaml).unwrap();
        let args = ServerArgs {
            address: Some("127.0.0.1:0".into()),
            config_path: Some(config.to_string_lossy().into_owned()),
            env_prefix: Some("JENNY_TEST_GRPC_STREAMS_NONE".into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();
        let mut server = JennyServer::from_config(
            config,
            source,
            jenny_core::Service::new("grpc-streams-test", "1.0.0"),
        )
        .unwrap();
        let feed = server.feed().unwrap();
        let policies: Arc<dyn jenny_core::port::outbound::Authorizer> =
            server.policies().unwrap().clone();
        let all = || {
            EventStream::of(["note.updated"])
                .unscoped()
                .feed(feed.clone())
        };
        let rest = RestAdapter::new("my-notes")
            .unwrap()
            .mount(Routes::new("notes").events("/all/events", all()))
            .unwrap()
            .layer(jenny_rest::security::Authorization::new(policies.clone()))
            .layer(jenny_rest::security::Authentication::required(Arc::new(
                ByName,
            )));
        let grpc = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(jenny_grpc::streams::messages(ProtoContract::new(
                "notes.v1",
            )))
            .mount(
                "notes",
                GrpcRoutes::service("notes.v1.Notes").events("WatchAll", all()),
            )
            .unwrap()
            .authenticate(Authentication::required(Arc::new(ByName)))
            .authorize(Authorization::new(policies));
        let parts = server
            .register(rest)
            .unwrap()
            .register_grpc(grpc)
            .unwrap()
            .bind()
            .await
            .unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        tokio::spawn(parts.serve());
        (handle, addr)
    }

    async fn watch_all(
        client: &mut Client,
        who: &str,
    ) -> Result<tonic::Streaming<StreamEvent>, tonic::Status> {
        client.ready().await.unwrap();
        let mut request = tonic::Request::new(Subscribe::default());
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {who}").parse().unwrap());
        client
            .server_streaming::<Subscribe, StreamEvent, _>(
                request,
                http::uri::PathAndQuery::from_static("/notes.v1.Notes/WatchAll"),
                ProstCodec::default(),
            )
            .await
            .map(tonic::Response::into_inner)
    }

    /// The status line of `GET /api/all/events` as `who`, and the open connection.
    async fn sse(addr: SocketAddr, who: &str) -> (String, TcpStream) {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(
                format!(
                    "GET /api/all/events HTTP/1.1\r\nhost: test\r\nauthorization: Bearer {who}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte))
                .await
                .expect("a status line")
                .unwrap();
            assert!(n > 0, "closed before the status line");
            head.push(byte[0]);
        }
        (String::from_utf8(head).unwrap(), socket)
    }

    #[tokio::test]
    async fn grpc_and_sse_streams_share_the_limits_and_subscribe_is_asked_of_cedar() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, addr) = serve(dir.path()).await;
        let mut client = h2c(addr).await;

        // The method is granted to everyone, `subscribe` on the adapter to root only.
        let refused = watch_all(&mut client, "ada").await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);

        let grpc = watch_all(&mut client, "root").await.unwrap();
        assert!(sse(addr, "root").await.0.starts_with("HTTP/1.1 429"));
        drop(grpc);
        // The gRPC stream's slot is freed once the server sees it cancelled.
        let mut opened = None;
        for _ in 0..50 {
            let (status, socket) = sse(addr, "root").await;
            if status.starts_with("HTTP/1.1 200") {
                opened = Some(socket);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _open = opened.expect("the SSE stream opens once the gRPC one is gone");
        // root's one slot is the SSE stream's now.
        let exhausted = watch_all(&mut client, "root").await.unwrap_err();
        assert_eq!(exhausted.code(), Code::ResourceExhausted);
        handle.shutdown();
    }
}
