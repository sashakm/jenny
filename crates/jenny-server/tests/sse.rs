//! Event streams served by the runtime (ADR-022): `server.streams`' limits reach every
//! events route, Cedar's `subscribe` is merged into a strict schema once `feed()` is
//! used, and an open stream ends when the listeners close, so shutdown does not wait for
//! it.
#![cfg(all(feature = "streams", feature = "security"))]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jenny_core::domain::{AuthenticationError, Credentials, Principal};
use jenny_core::port::outbound::Authenticator;
use jenny_core::streams::EventStream;
use jenny_rest::security::{Authentication, Authorization};
use jenny_rest::{RestAdapter, Routes};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `Bearer <id>` is user `<id>`.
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
permit (principal == User::"root", action == Action::"subscribe", resource == Adapter::"urn:my-notes");
permit (principal, action == Action::"subscribe", resource in Scope::"acme");
"#;

/// The reference HTTP schema, with `Scope` and a `Note` type: `subscribe` is not
/// declared, so the policies load only if the runtime merges it.
fn schema() -> String {
    let http = std::fs::read_to_string("../../docs/data/cedar/http.cedarschema").unwrap();
    format!("{http}\nentity Scope in [Scope];\nentity Note in [Scope];\n")
}

fn server(dir: &Path, streams: &str) -> JennyServer {
    std::fs::write(dir.join("notes.cedar"), POLICIES).unwrap();
    std::fs::write(dir.join("schema.cedarschema"), schema()).unwrap();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "server:\n  shutdown_delay_seconds: 1\n  shutdown_timeout_seconds: 30\n  \
             streams: {streams}\nsecurity:\n  policies:\n    files: [{}]\n    schema: {}\n",
            dir.join("notes.cedar").display(),
            dir.join("schema.cedarschema").display(),
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(config.to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_SSE_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let config = source.server_config(&args).unwrap();
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("sse-test", "1.0.0"),
    )
    .unwrap()
}

/// An unscoped stream at `/api/all/events`, gated by the server's policies.
fn with_stream(mut server: JennyServer) -> JennyServer {
    let feed = server.feed().unwrap();
    let policies: Arc<dyn jenny_core::port::outbound::Authorizer> =
        server.policies().unwrap().clone();
    let rest = RestAdapter::new("my-notes")
        .unwrap()
        .mount(Routes::new("notes").events(
            "/all/events",
            EventStream::of(["note.updated"]).unscoped().feed(feed),
        ))
        .unwrap()
        .layer(Authorization::new(policies))
        .layer(Authentication::required(Arc::new(ByName)));
    server
        .stream_resource_kinds(["Note"])
        .register(rest)
        .unwrap()
}

/// Opens the stream as `who` and returns the connection and the response head.
async fn open(addr: std::net::SocketAddr, who: &str) -> (TcpStream, String) {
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
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte))
            .await
            .expect("a response head")
            .unwrap();
        assert!(n > 0, "closed before the head");
        head.push(byte[0]);
    }
    (socket, String::from_utf8(head).unwrap())
}

#[tokio::test]
async fn an_open_stream_ends_when_the_listeners_close_and_shutdown_does_not_wait() {
    let dir = tempfile::tempdir().unwrap();
    let parts = with_stream(server(dir.path(), "{}")).bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let (mut socket, head) = open(addr, "root").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("text/event-stream"), "{head}");

    let started = tokio::time::Instant::now();
    handle.shutdown();
    // The response ends, and the connection closes, after `shutdown_delay`.
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), socket.read_to_end(&mut rest))
        .await
        .expect("the stream ends at shutdown")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("shutdown well within its timeout of 30 s")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn the_configured_limits_apply_and_subscribe_needs_a_grant() {
    let dir = tempfile::tempdir().unwrap();
    let parts = with_stream(server(
        dir.path(),
        "{ max_per_principal: 1, heartbeat_seconds: 1 }",
    ))
    .bind()
    .await
    .unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let (mut first, head) = open(addr, "root").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    // The configured heartbeat: a comment line within a second or so.
    let mut chunk = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(5), first.read(&mut chunk))
        .await
        .expect("a heartbeat")
        .unwrap();
    assert!(String::from_utf8_lossy(&chunk[..n]).contains(':'));

    let (_, head) = open(addr, "root").await;
    assert!(head.starts_with("HTTP/1.1 429"), "{head}");
    // `GET` is granted to everyone, `subscribe` on the adapter to root only.
    let (_, head) = open(addr, "ada").await;
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");

    handle.shutdown();
    drop(first);
    serving.await.unwrap().unwrap();
}
