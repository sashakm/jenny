//! WebSocket routes (ADR-022), end to end over a real listener: the authentication and
//! authorization layers, Cedar from `jenny-security` with the reference HTTP schema and
//! the `subscribe` declaration merged in, a `MemoryFeed`, and `tokio-tungstenite` as the
//! client.
#![cfg(feature = "websocket")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Body;
use axum::{Extension, Router};
use futures::{SinkExt, StreamExt};
use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, DomainError,
    DomainResult, Principal, ScopeId,
};
use jenny_core::memory::MemoryFeed;
use jenny_core::port::outbound::{Authenticator, Authorizer, EventEnvelope, Resource};
use jenny_core::port::{Context, EventFeed, Feed, FeedRequest, ScopeTree, ScopesStale};
use jenny_core::streams::{
    EventStream, StreamLimits, StreamRuntime, subscribe_schema_fragment_for,
};
use jenny_rest::security::{Authentication, Authorization};
use jenny_rest::socket::{PathParams, Socket, SocketHandler, SocketSender};
use jenny_rest::{RestAdapter, Routes, StatusCode};
use jenny_security::CedarAuthorizer;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;

/// `Bearer <id>` is user `<id>`; `Bearer <id>:<seconds>` one whose credential expires
/// that many seconds from now.
struct ByName;

#[async_trait]
impl Authenticator for ByName {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        let secret = credentials.secret().unwrap_or_default();
        let (id, expiry) = match secret.split_once(':') {
            Some((id, seconds)) => (id, Some(seconds.parse::<u64>().unwrap())),
            None => (secret, None),
        };
        let mut credential = CredentialDescriptor::new(CredentialKind::JsonWebToken);
        if let Some(seconds) = expiry {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            credential = credential.with_expires_at_unix(now.as_secs() + seconds);
        }
        Ok(Principal::builder(id).build().with_credential(credential))
    }
}

/// Everyone but `mallory` may `GET` every route, a handshake included; `subscribe` is
/// granted on its own, in `acme`.
const POLICIES: &str = r#"
permit (principal, action == Action::"GET", resource)
unless { principal.id == "mallory" };

permit (principal, action == Action::"subscribe", resource in Scope::"acme")
when { ["ada", "bob", "cyd"].contains(principal.id) };
"#;

fn authorizer() -> Arc<dyn Authorizer> {
    // The reference schema declares `Scope`; the notes are in one.
    let schema = std::fs::read_to_string("../../docs/data/cedar/http.cedarschema").unwrap();
    Arc::new(
        CedarAuthorizer::new(POLICIES)
            .unwrap()
            .with_schema_fragment(subscribe_schema_fragment_for(["Note"]))
            .unwrap()
            .with_schema(&format!("{schema}\nentity Note in [Scope];\n"))
            .unwrap(),
    )
}

const KINDS: [&str; 2] = ["note.updated", "note.archived"];

/// Notes `n-1` (in `acme`) and `n-2` (in `globex`); `missing` is not found.
async fn load(id: String, _cx: Context) -> DomainResult<Resource> {
    let scope = match id.as_str() {
        "n-1" => "acme",
        "n-2" => "globex",
        _ => return Err(DomainError::not_found()),
    };
    Ok(Resource::new("Note", id).within(Resource::new("Scope", scope)))
}

#[derive(Deserialize)]
struct Say {
    text: String,
}

/// Answers who sent what, under which request id; fails on `conflict` and `boom`.
struct Echo;

#[async_trait]
impl SocketHandler<Say> for Echo {
    async fn handle(&self, say: Say, cx: &Context, out: &SocketSender) -> DomainResult<()> {
        match say.text.as_str() {
            "conflict" => Err(DomainError::conflict("the note moved on")),
            "boom" => Err(DomainError::internal("db-primary.internal refused")),
            "forbidden" => Err(DomainError::forbidden("not ada's note")),
            "unavailable" => Err(DomainError::unavailable(
                "scopes stale at db-7",
                std::time::Duration::from_millis(2_500),
            )),
            "ack, then conflict" => {
                out.send(&json!({ "ack": true })).await?;
                Err(DomainError::conflict("after the ack"))
            }
            "whose" => {
                let params = cx.get::<PathParams>().expect("the route's parameters");
                out.send(&json!({ "id": params.get("id"), "all": params.iter().count() }))
                    .await
            }
            "slow" => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                out.send(&json!({ "text": "slow" })).await
            }
            text => {
                out.send(&json!({
                    "principal": cx.principal().map(|p| p.id().to_string()),
                    "request_id": cx.request_id(),
                    "text": text,
                }))
                .await
            }
        }
    }
}

struct Server {
    addr: SocketAddr,
    feed: MemoryFeed,
    router: Router,
}

/// The routes, behind the layers a service has, served on a free port.
async fn start(feed: MemoryFeed, runtime: StreamRuntime) -> Server {
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());
    let routes = Routes::new("notes")
        .socket(
            "/notes/{id}/socket",
            Socket::new()
                .events(
                    EventStream::of(KINDS)
                        .for_resource("id", load)
                        .feed(shared.clone()),
                )
                .on_message(Echo),
        )
        .socket(
            "/notes/socket",
            Socket::new().events(EventStream::of(KINDS).within_scope().feed(shared.clone())),
        )
        // Messages only, from a closure: no event stream, so no `subscribe` check.
        .socket(
            "/chat",
            Socket::new().on_message(|say: Say, cx: Arc<Context>, out: SocketSender| async move {
                let from = cx.require_principal()?.id().to_string();
                out.send(&json!({ "from": from, "text": say.text })).await
            }),
        )
        .events(
            "/notes/{id}/events",
            EventStream::of(KINDS).for_resource("id", load).feed(shared),
        );
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .mount(routes)
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router()
        .layer(Extension(runtime));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router.clone()).into_future());
    Server { addr, feed, router }
}

/// A runtime whose heartbeat never gets in the way.
fn quiet() -> StreamRuntime {
    StreamRuntime::new(StreamLimits::default(), Duration::from_secs(3600))
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The handshake as `who` (`None`: no credentials) naming `protocol`, if any: the
/// connection and the handshake's response headers, or the refusal's status and problem.
async fn connect_as(
    server: &Server,
    who: Option<&str>,
    path: &str,
    protocol: Option<&str>,
) -> Result<(Ws, http::HeaderMap), (StatusCode, Value)> {
    let mut request = format!("ws://{}/api{path}", server.addr)
        .into_client_request()
        .unwrap();
    if let Some(who) = who {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {who}").parse().unwrap());
    }
    if let Some(protocol) = protocol {
        request
            .headers_mut()
            .insert("sec-websocket-protocol", protocol.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, response)) => Ok((ws, response.headers().clone())),
        Err(WsError::Http(response)) => {
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
            let body = response.body().clone().unwrap_or_default();
            Err((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
        }
        Err(e) => panic!("the handshake failed: {e}"),
    }
}

async fn connect(server: &Server, who: &str, path: &str) -> Ws {
    connect_as(server, Some(who), path, None)
        .await
        .unwrap_or_else(|refused| panic!("{path} refused: {refused:?}"))
        .0
}

async fn refused(server: &Server, who: Option<&str>, path: &str) -> (StatusCode, Value) {
    match connect_as(server, who, path, None).await {
        Ok(_) => panic!("{path} opened for {who:?}"),
        Err(refused) => refused,
    }
}

/// The next text frame, as JSON; pings and pongs are skipped.
async fn text(ws: &mut Ws) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a frame within 5 s")
            .expect("the connection is open")
            .unwrap();
        match frame {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

/// The close frame's code, whatever comes before it but text.
async fn closed(ws: &mut Ws) -> u16 {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a close within 5 s")
            .expect("a close frame before the end")
            .unwrap();
        match frame {
            Message::Close(Some(frame)) => return u16::from(frame.code),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

async fn say(ws: &mut Ws, text: &str) {
    ws.send(Message::text(json!({ "text": text }).to_string()))
        .await
        .unwrap();
}

fn scope(id: &str) -> ScopeId {
    ScopeId::new(id).unwrap()
}

fn event(name: &str, note: &str, scopes: &[&str]) -> EventEnvelope {
    EventEnvelope::new(name, format!(r#"{{"id":"{note}"}}"#).into_bytes())
        .with_resource(Some(note.to_string()))
        .with_scopes(scopes.iter().map(|s| scope(s)))
}

/// Until `condition` holds, for at most 5 s.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..100 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn the_gate_then_subscribe_refuse_a_handshake_with_problem_json() {
    let server = start(MemoryFeed::new(), quiet()).await;

    // The gate: no `GET` for mallory, and no principal at all.
    let (status, body) = refused(&server, Some("mallory"), "/notes/n-1/socket").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = refused(&server, None, "/chat").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // `GET` granted, `subscribe` not: eve is refused by the stream's own check, and so is
    // ada on a note in another scope.
    let (status, body) = refused(&server, Some("eve"), "/notes/n-1/socket").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["type"], "urn:jenny:problem:forbidden", "{body}");
    let (status, _) = refused(&server, Some("ada"), "/notes/n-2/socket").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = refused(&server, Some("eve"), "/notes/socket?scope=acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The loader's 404, and a scope stream without its scope.
    let (status, _) = refused(&server, Some("ada"), "/notes/missing/socket").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = refused(&server, Some("ada"), "/notes/socket").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A socket without an event stream asks no `subscribe`: the gate alone decides.
    let mut chat = connect(&server, "eve", "/chat").await;
    say(&mut chat, "hello").await;
    assert_eq!(
        text(&mut chat).await,
        json!({ "from": "eve", "text": "hello" })
    );
    // And one with a stream opens once both agree.
    connect(&server, "ada", "/notes/n-1/socket").await;
}

#[tokio::test]
async fn jenny_json_is_echoed_defaulted_and_nothing_else_is_spoken() {
    let server = start(MemoryFeed::new(), quiet()).await;

    let (mut ws, headers) = connect_as(&server, Some("ada"), "/chat", Some("jenny.json"))
        .await
        .unwrap();
    assert_eq!(headers["sec-websocket-protocol"], "jenny.json");
    say(&mut ws, "json").await;
    assert_eq!(text(&mut ws).await["text"], "json");

    let (_, headers) = connect_as(&server, Some("ada"), "/chat", Some("other, jenny.json"))
        .await
        .unwrap();
    assert_eq!(headers["sec-websocket-protocol"], "jenny.json");

    // None named: JSON, and nothing echoed.
    let (mut ws, headers) = connect_as(&server, Some("ada"), "/chat", None)
        .await
        .unwrap();
    assert!(!headers.contains_key("sec-websocket-protocol"));
    say(&mut ws, "default").await;
    assert_eq!(text(&mut ws).await["text"], "default");

    // Only others, the reserved `jenny.proto` included.
    for protocols in ["jenny.proto", "graphql-ws, jenny.proto"] {
        let Err((status, body)) = connect_as(&server, Some("ada"), "/chat", Some(protocols)).await
        else {
            panic!("{protocols} accepted");
        };
        assert_eq!(status, StatusCode::BAD_REQUEST, "{protocols}");
        assert!(
            body["detail"].as_str().unwrap().contains("jenny.json"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn each_message_reaches_the_handler_with_the_handshakes_context() {
    let server = start(MemoryFeed::new(), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;

    say(&mut ws, "first").await;
    let first = text(&mut ws).await;
    assert_eq!(first["principal"], "ada");
    assert_eq!(first["text"], "first");
    say(&mut ws, "second").await;
    let second = text(&mut ws).await;
    assert_eq!(second["text"], "second");
    // And the route's path parameters, as the handshake matched them.
    say(&mut ws, "whose").await;
    assert_eq!(text(&mut ws).await, json!({ "id": "n-1", "all": 1 }));
    // One context for the connection: the handshake's request id, every time.
    assert_eq!(first["request_id"], second["request_id"]);
    assert!(first["request_id"].is_string());
}

#[tokio::test]
async fn a_message_longer_than_the_read_buffer_arrives_whole() {
    let server = start(MemoryFeed::new(), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;

    // Many times the 4 KiB read buffer, so it takes many reads.
    let long: String = (0..64 * 1024)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect();
    say(&mut ws, &long).await;
    assert_eq!(text(&mut ws).await["text"], long.as_str());
    // The buffer it grew to does not hold back the next, short, message.
    say(&mut ws, "after").await;
    assert_eq!(text(&mut ws).await["text"], "after");
}

#[tokio::test]
async fn a_failed_message_is_answered_and_the_connection_stays_open() {
    let server = start(MemoryFeed::new(), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;

    say(&mut ws, "conflict").await;
    let answer = text(&mut ws).await;
    assert_eq!(answer["error"]["status"], 409, "{answer}");
    assert_eq!(answer["error"]["detail"], "the note moved on");
    assert!(
        answer["error"]["instance"]
            .as_str()
            .unwrap()
            .starts_with("urn:uuid:")
    );

    // An internal failure's detail is for operators, as over REST.
    say(&mut ws, "boom").await;
    let answer = text(&mut ws).await;
    assert_eq!(answer["error"]["status"], 500, "{answer}");
    assert!(answer["error"].get("detail").is_none(), "{answer}");
    assert!(answer.get("retry_after").is_none(), "{answer}");

    // A frame has no headers: a 503's `Retry-After` is in the frame, rounded up.
    say(&mut ws, "unavailable").await;
    let answer = text(&mut ws).await;
    assert_eq!(answer["error"]["status"], 503, "{answer}");
    assert_eq!(answer["retry_after"], 3, "{answer}");
    assert!(answer["error"].get("detail").is_none(), "{answer}");
    assert!(answer["error"].get("retry_after").is_none(), "{answer}");

    // A final refusal has nothing to retry.
    say(&mut ws, "forbidden").await;
    let answer = text(&mut ws).await;
    assert_eq!(answer["error"]["status"], 403, "{answer}");
    assert!(answer.get("retry_after").is_none(), "{answer}");

    // A message that does not decode.
    ws.send(Message::text(r#"{"title": 1}"#)).await.unwrap();
    let answer = text(&mut ws).await;
    assert_eq!(
        answer["error"]["type"], "urn:jenny:problem:invalid",
        "{answer}"
    );
    assert_eq!(answer["error"]["status"], 400);

    // What a handler sent before failing arrives before its error.
    say(&mut ws, "ack, then conflict").await;
    assert_eq!(text(&mut ws).await, json!({ "ack": true }));
    assert_eq!(text(&mut ws).await["error"]["detail"], "after the ack");

    // Still open.
    say(&mut ws, "still here").await;
    assert_eq!(text(&mut ws).await["text"], "still here");

    // A socket without a handler answers that it takes none.
    let mut events = connect(&server, "ada", "/notes/socket?scope=acme").await;
    say(&mut events, "hello").await;
    let answer = text(&mut events).await;
    assert_eq!(answer["error"]["status"], 400, "{answer}");

    // A binary frame is not `jenny.json`: closed with 1003.
    ws.send(Message::binary(vec![1, 2, 3])).await.unwrap();
    assert_eq!(closed(&mut ws).await, 1003);
}

#[tokio::test]
async fn events_arrive_as_frames_and_a_resuming_client_is_told_to_reset() {
    let server = start(MemoryFeed::new(), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    let mut scoped = connect(&server, "ada", "/notes/socket?scope=acme").await;

    // Another note's event, and a kind the socket does not declare, never arrive.
    server
        .feed
        .publish(&event("note.updated", "n-2", &["globex"]));
    server
        .feed
        .publish(&event("note.created", "n-1", &["acme"]));
    let published = event("note.updated", "n-1", &["acme"]);
    server.feed.publish(&published);

    for ws in [&mut ws, &mut scoped] {
        let frame = text(ws).await;
        assert_eq!(frame["id"], published.id().to_string());
        assert_eq!(frame["event"], "note.updated");
        assert_eq!(frame["resource"], "n-1");
        assert_eq!(frame["scopes"], json!(["acme"]));
        assert!(frame["occurred_at"].is_string());
        assert_eq!(frame["data"], json!({ "id": "n-1" }));
    }

    // A browser cannot set `Last-Event-ID` on a WebSocket: the query names it.
    let mut resumed = connect(
        &server,
        "ada",
        &format!("/notes/n-1/socket?last_event_id={}", published.id()),
    )
    .await;
    assert_eq!(text(&mut resumed).await, json!({ "event": "reset" }));
    server
        .feed
        .publish(&event("note.archived", "n-1", &["acme"]));
    assert_eq!(text(&mut resumed).await["event"], "note.archived");
}

#[tokio::test]
async fn the_server_pings_and_drops_a_client_that_never_answers() {
    let limits = StreamLimits::default();
    let heartbeat = Duration::from_millis(100);
    let server = start(
        MemoryFeed::new(),
        StreamRuntime::new(limits.clone(), heartbeat),
    )
    .await;

    // One client reads, and so answers each ping; the other never reads.
    let mut answering = connect(&server, "ada", "/chat").await;
    let _silent = connect(&server, "bob", "/chat").await;
    assert_eq!(limits.open(), 2);

    let started = tokio::time::Instant::now();
    let mut pings = 0;
    while started.elapsed() < Duration::from_secs(1) {
        if let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(50), answering.next()).await
            && matches!(frame.unwrap(), Message::Ping(_))
        {
            pings += 1;
        }
    }
    assert!(pings >= 3, "{pings} pings in a second");
    // The silent one is gone after two intervals without a pong; the other stays.
    eventually("the silent client is dropped", || limits.open() == 1).await;
    let ada = Principal::builder("ada").build();
    assert_eq!(limits.open_for(&ada), 1);
    say(&mut answering, "alive").await;
    assert_eq!(text(&mut answering).await["text"], "alive");
}

#[tokio::test]
async fn a_handler_slower_than_two_heartbeats_does_not_cost_the_connection() {
    let limits = StreamLimits::default();
    let server = start(
        MemoryFeed::new(),
        StreamRuntime::new(limits.clone(), Duration::from_millis(100)),
    )
    .await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    // Five heartbeats in the handler, during which nothing is read, pongs included.
    say(&mut ws, "slow").await;
    assert_eq!(text(&mut ws).await["text"], "slow");
    say(&mut ws, "after").await;
    assert_eq!(text(&mut ws).await["text"], "after");
    assert_eq!(limits.open(), 1);
}

#[tokio::test]
async fn a_socket_closes_with_1001_at_shutdown() {
    let runtime = quiet();
    let server = start(MemoryFeed::new(), runtime.clone()).await;
    let mut events = connect(&server, "ada", "/notes/n-1/socket").await;
    let mut chat = connect(&server, "ada", "/chat").await;
    runtime.stop();
    assert_eq!(closed(&mut events).await, 1001);
    assert_eq!(closed(&mut chat).await, 1001);
}

#[tokio::test]
async fn a_socket_closes_with_1008_when_its_credential_expires() {
    let server = start(MemoryFeed::new(), quiet()).await;
    let mut ws = connect(&server, "ada:1", "/notes/n-1/socket").await;
    // Within two seconds, as the expiry is in whole seconds.
    assert_eq!(closed(&mut ws).await, 1008);
}

#[tokio::test]
async fn a_socket_closes_with_1013_when_it_falls_behind() {
    let server = start(MemoryFeed::new().with_capacity(1), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    for _ in 0..3 {
        server
            .feed
            .publish(&event("note.updated", "n-1", &["acme"]));
    }
    assert_eq!(text(&mut ws).await["event"], "note.updated");
    assert_eq!(closed(&mut ws).await, 1013);
}

#[tokio::test]
async fn a_burst_of_events_arrives_whole_and_in_order_across_batches() {
    // More than one batch of frames written before a flush, all queued before the
    // connection runs (the test's runtime is single-threaded).
    let server = start(MemoryFeed::new().with_capacity(1000), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    let published: Vec<_> = (0..300)
        .map(|_| {
            let event = event("note.updated", "n-1", &["acme"]);
            server.feed.publish(&event);
            event.id().to_string()
        })
        .collect();
    for id in &published {
        assert_eq!(&text(&mut ws).await["id"], id);
    }
    // The connection is still open, and the next event still arrives.
    let later = event("note.archived", "n-1", &["acme"]);
    server.feed.publish(&later);
    assert_eq!(text(&mut ws).await["id"], later.id().to_string());
}

#[tokio::test]
async fn a_message_sent_during_a_burst_is_still_answered() {
    let server = start(MemoryFeed::new().with_capacity(1000), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    for _ in 0..500 {
        server
            .feed
            .publish(&event("note.updated", "n-1", &["acme"]));
    }
    say(&mut ws, "mid-burst").await;
    // The reply comes among or after the events, none of which is lost.
    let (mut events, mut answered) = (0, false);
    while events < 500 || !answered {
        let frame = text(&mut ws).await;
        if frame["text"] == "mid-burst" {
            answered = true;
        } else {
            assert_eq!(frame["event"], "note.updated");
            events += 1;
        }
    }
}

#[tokio::test]
async fn a_socket_that_falls_behind_in_a_burst_gets_what_its_queue_held_then_1013() {
    let server = start(MemoryFeed::new().with_capacity(100), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/n-1/socket").await;
    // The queue holds the first hundred, then the feed ends on `Lagged`: in the second
    // batch, after the events before it.
    let published: Vec<_> = (0..150)
        .map(|_| {
            let event = event("note.updated", "n-1", &["acme"]);
            server.feed.publish(&event);
            event.id().to_string()
        })
        .collect();
    for id in &published[..100] {
        assert_eq!(&text(&mut ws).await["id"], id);
    }
    assert_eq!(closed(&mut ws).await, 1013);
}

/// A scope tree that can be made stale.
#[derive(Default)]
struct Staling(AtomicBool);

impl ScopeTree for Staling {
    fn ancestors(&self, scope: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
        if self.0.load(Ordering::SeqCst) {
            Err(ScopesStale::new("for the test"))
        } else {
            Ok(vec![scope.clone()])
        }
    }
}

#[tokio::test]
async fn a_socket_closes_with_1013_when_the_scopes_go_stale() {
    let tree = Arc::new(Staling::default());
    let server = start(MemoryFeed::new().with_scope_tree(tree.clone()), quiet()).await;
    let mut ws = connect(&server, "ada", "/notes/socket?scope=acme").await;
    server
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    assert_eq!(text(&mut ws).await["event"], "note.updated");
    tree.0.store(true, Ordering::SeqCst);
    server
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    assert_eq!(closed(&mut ws).await, 1013);
}

/// A feed whose subscriptions end at once, as a broken hub's would.
struct Ending;

#[async_trait]
impl EventFeed for Ending {
    async fn subscribe(&self, _: FeedRequest, _: &Context) -> DomainResult<Feed> {
        Ok(Feed::new(futures::stream::empty()))
    }
}

#[tokio::test]
async fn a_socket_closes_with_1011_when_its_feed_ends_while_the_server_runs() {
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .mount(
            Routes::new("broken").socket(
                "/broken/{id}/socket",
                Socket::new().events(
                    EventStream::of(KINDS)
                        .for_resource("id", load)
                        .feed(Arc::new(Ending)),
                ),
            ),
        )
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router()
        .layer(Extension(quiet()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router.clone()).into_future());
    let server = Server {
        addr,
        feed: MemoryFeed::new(),
        router,
    };
    let mut ws = connect(&server, "ada", "/broken/n-1/socket").await;
    assert_eq!(closed(&mut ws).await, 1011);
}

/// An SSE stream through the same router, in process: its response body is the stream.
async fn sse(server: &Server, who: &str) -> axum::response::Response {
    let request = http::Request::get("/api/notes/n-1/events")
        .header("authorization", format!("Bearer {who}"))
        .body(Body::empty())
        .unwrap();
    server.router.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn sse_streams_and_sockets_count_against_one_limit() {
    let limits = StreamLimits::new(2, 1);
    let server = start(
        MemoryFeed::new(),
        StreamRuntime::new(limits.clone(), Duration::from_secs(3600)),
    )
    .await;

    // Ada's one stream is SSE: her socket is refused, by principal.
    let stream = sse(&server, "ada").await;
    assert_eq!(stream.status(), StatusCode::OK);
    let (status, body) = refused(&server, Some("ada"), "/chat").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body["detail"].as_str().unwrap().contains("principal"),
        "{body}"
    );
    // Bob's socket takes the instance's second slot, so cyd's SSE stream is refused.
    let mut bob = connect(&server, "bob", "/chat").await;
    assert_eq!(
        sse(&server, "cyd").await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // The SSE client leaves: ada may open a socket, and then no stream.
    drop(stream);
    let _ada = connect(&server, "ada", "/notes/n-1/socket").await;
    assert_eq!(
        sse(&server, "ada").await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // A socket that closes frees its slot too, and its close is answered: a clean one.
    bob.close(None).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), bob.next())
        .await
        .expect("a reply within 5 s");
    assert!(matches!(reply, Some(Ok(Message::Close(_)))), "{reply:?}");
    eventually("bob's slot is freed", || limits.open() == 1).await;
}

#[tokio::test]
async fn a_sockets_metrics_carry_its_protocol_route_and_messages() {
    let recording = jenny_core::testing::metrics::recording();
    let feed = MemoryFeed::new().with_capacity(1);
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .mount(
            Routes::new("metered").socket(
                "/metered/{id}/socket",
                Socket::new()
                    .events(EventStream::of(KINDS).for_resource("id", load).feed(shared))
                    .on_message(Echo),
            ),
        )
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router()
        .layer(Extension(StreamRuntime::new(
            StreamLimits::new(10, 1),
            Duration::from_secs(3600),
        )));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router.clone()).into_future());
    let server = Server { addr, feed, router };

    let mut ws = connect(&server, "ada", "/metered/n-1/socket").await;
    // Refused: eve holds no `subscribe`, and ada is at her limit.
    assert_eq!(
        refused(&server, Some("eve"), "/metered/n-1/socket").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        refused(&server, Some("ada"), "/metered/n-1/socket").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    say(&mut ws, "counted").await;
    assert_eq!(text(&mut ws).await["text"], "counted");
    // One event, then it falls behind and is dropped.
    for _ in 0..3 {
        server
            .feed
            .publish(&event("note.updated", "n-1", &["acme"]));
    }
    assert_eq!(text(&mut ws).await["event"], "note.updated");
    assert_eq!(closed(&mut ws).await, 1013);

    let mine = |name: &str| {
        recording
            .points(name)
            .into_iter()
            .filter(|p| {
                p.attribute("jenny.stream.route")
                    .is_some_and(|route| route.contains("/metered/"))
            })
            .collect::<Vec<_>>()
    };
    for name in [
        "jenny.streams.opened",
        "jenny.streams.open",
        "jenny.streams.events",
        "jenny.streams.messages",
    ] {
        let points = mine(name);
        assert!(!points.is_empty(), "{name}");
        for point in &points {
            assert_eq!(
                point.keys(),
                ["jenny.stream.protocol", "jenny.stream.route"],
                "{name}"
            );
            assert_eq!(point.attribute("jenny.stream.protocol"), Some("websocket"));
            // The template, never the note's id.
            assert_eq!(
                point.attribute("jenny.stream.route"),
                Some("/api/metered/{id}/socket")
            );
        }
    }
    let reasons = |name: &str| {
        mine(name)
            .iter()
            .map(|p| {
                assert_eq!(
                    p.keys(),
                    ["jenny.stream.protocol", "jenny.stream.route", "reason"]
                );
                p.attribute("reason").unwrap().to_string()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(reasons("jenny.streams.refused"), ["forbidden", "limit"]);
    assert_eq!(reasons("jenny.streams.dropped"), ["lagged"]);
}

#[test]
fn a_socket_declared_wrong_fails_at_mount() {
    let feed: Arc<dyn EventFeed> = Arc::new(MemoryFeed::new());
    let none: [&str; 0] = [];
    for (routes, expected) in [
        (
            Routes::new("a").socket("/s", Socket::new()),
            "an event stream (events), a message handler (on_message) or both",
        ),
        (
            Routes::new("b").socket("/s", Socket::new().on_message(Echo).on_message(Echo)),
            "one message handler",
        ),
        (
            Routes::new("c").socket(
                "/s",
                Socket::new().events(EventStream::of(none).unscoped().feed(feed.clone())),
            ),
            "events it follows",
        ),
        (
            Routes::new("d").socket(
                "/notes/{note}/socket",
                Socket::new().events(
                    EventStream::of(KINDS)
                        .for_resource("id", load)
                        .feed(feed.clone()),
                ),
            ),
            "`{id}`",
        ),
    ] {
        let err = RestAdapter::new("my-notes")
            .unwrap()
            .mount(routes)
            .err()
            .expect("refused");
        assert!(format!("{err:#}").contains(expected), "{err:#}");
    }
}

#[test]
fn a_socket_route_is_never_patched() {
    let adapter = RestAdapter::new("my-notes")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(
            Routes::new("notes")
                .put("/chat", || async { "" })
                .socket("/chat", Socket::new().on_message(Echo)),
        )
        .unwrap();
    assert!(
        !adapter.resources()[0]
            .endpoints()
            .iter()
            .any(|e| e.method == "PATCH")
    );
}
