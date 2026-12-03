//! Event streams over SSE (ADR-022), end to end: a real adapter with the authentication
//! and authorization layers, Cedar from `jenny-security` with the reference HTTP schema
//! and the `subscribe` declaration merged in, and a `MemoryFeed`.
#![cfg(feature = "streams")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::{Body, BodyDataStream};
use axum::{Extension, Router};
use futures::StreamExt;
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
use jenny_rest::{RestAdapter, Routes, StatusCode};
use jenny_security::CedarAuthorizer;
use serde_json::Value;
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

/// The reference schema declares `Scope`; the notes are in one.
const SCHEMA_EXTRA: &str = "entity Note in [Scope];\n";

/// Everyone may `GET` every route; `subscribe` is granted on its own.
const POLICIES: &str = r#"
permit (principal, action == Action::"GET", resource);

permit (principal, action == Action::"subscribe", resource in Scope::"acme")
when { ["ada", "bob", "cyd"].contains(principal.id) };

permit (principal == User::"root", action == Action::"subscribe", resource == Adapter::"urn:my-notes");
"#;

fn authorizer() -> Arc<dyn Authorizer> {
    let schema = std::fs::read_to_string("../../docs/data/cedar/http.cedarschema").unwrap();
    Arc::new(
        CedarAuthorizer::new(POLICIES)
            .unwrap()
            .with_schema_fragment(subscribe_schema_fragment_for(["Note"]))
            .unwrap()
            .with_schema(&format!("{schema}\n{SCHEMA_EXTRA}"))
            .unwrap(),
    )
}

/// Records what each subscription asked the feed for.
struct Recorded {
    feed: MemoryFeed,
    asked: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl EventFeed for Recorded {
    async fn subscribe(&self, request: FeedRequest, cx: &Context) -> DomainResult<Feed> {
        self.asked.lock().unwrap().push(request.events().to_vec());
        self.feed.subscribe(request, cx).await
    }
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

struct Service {
    feed: MemoryFeed,
    recorded: Arc<Recorded>,
    router: Router,
}

fn service(feed: MemoryFeed, runtime: Option<StreamRuntime>) -> Service {
    let recorded = Arc::new(Recorded {
        feed: feed.clone(),
        asked: Mutex::new(Vec::new()),
    });
    let shared: Arc<dyn EventFeed> = recorded.clone();
    let routes = Routes::new("notes")
        .get("/notes/{id}", || async { "a note" })
        .events(
            "/notes/{id}/events",
            EventStream::of(KINDS)
                .for_resource("id", load)
                .feed(shared.clone()),
        )
        .events(
            "/notes/events",
            EventStream::of(KINDS).within_scope().feed(shared.clone()),
        )
        .events(
            "/all/events",
            EventStream::of(KINDS).unscoped().feed(shared),
        );
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .mount(routes)
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router();
    let router = match runtime {
        Some(runtime) => router.layer(Extension(runtime)),
        None => router.layer(Extension(StreamRuntime::new(
            StreamLimits::default(),
            Duration::from_secs(3600),
        ))),
    };
    Service {
        feed,
        recorded,
        router,
    }
}

async fn open(router: &Router, who: &str, uri: &str) -> axum::response::Response {
    open_with(router, who, uri, None).await
}

async fn open_with(
    router: &Router,
    who: &str,
    uri: &str,
    last_event_id: Option<&str>,
) -> axum::response::Response {
    let mut request = http::Request::get(uri).header("authorization", format!("Bearer {who}"));
    if let Some(id) = last_event_id {
        request = request.header("last-event-id", id);
    }
    router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// Reads SSE frames, each up to its blank line.
struct Frames {
    body: BodyDataStream,
    buffer: String,
    /// How long a frame may take: long under a paused clock, which skips ahead.
    patience: Duration,
}

impl Frames {
    fn of(response: axum::response::Response) -> Self {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/event-stream",
            "an event stream"
        );
        Self {
            body: response.into_body().into_data_stream(),
            buffer: String::new(),
            patience: Duration::from_secs(5),
        }
    }

    /// Under a paused clock: wait as long as it takes.
    fn paused(mut self) -> Self {
        self.patience = Duration::from_secs(24 * 3600);
        self
    }

    /// The next frame, or `None` when the stream ended.
    async fn next(&mut self) -> Option<String> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let frame = self.buffer[..end].to_string();
                self.buffer.drain(..end + 2);
                return Some(frame);
            }
            match tokio::time::timeout(self.patience, self.body.next())
                .await
                .expect("a frame in time")
            {
                Some(chunk) => self
                    .buffer
                    .push_str(std::str::from_utf8(&chunk.unwrap()).unwrap()),
                None => return None,
            }
        }
    }

    /// The next frame as `(id, event, data)`.
    async fn event(&mut self) -> (String, String, Value) {
        let frame = self.next().await.expect("an event");
        let field = |name: &str| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}:")))
                .map(|value| value.trim_start().to_string())
                .unwrap_or_else(|| panic!("no `{name}` in {frame:?}"))
        };
        let data = field("data");
        (
            field("id"),
            field("event"),
            serde_json::from_str(&data).unwrap(),
        )
    }
}

fn scope(id: &str) -> ScopeId {
    ScopeId::new(id).unwrap()
}

fn event(name: &str, note: &str, scopes: &[&str]) -> EventEnvelope {
    EventEnvelope::new(name, format!(r#"{{"id":"{note}"}}"#).into_bytes())
        .with_resource(Some(note.to_string()))
        .with_scopes(scopes.iter().map(|s| scope(s)))
}

async fn problem(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn a_resource_stream_gets_its_resources_declared_kinds_only() {
    let service = service(MemoryFeed::new(), None);
    let mut frames = Frames::of(open(&service.router, "ada", "/api/notes/n-1/events").await);

    service
        .feed
        .publish(&event("note.updated", "n-2", &["globex"]));
    service
        .feed
        .publish(&event("note.created", "n-1", &["acme"]));
    let updated = event("note.updated", "n-1", &["acme"]);
    service.feed.publish(&updated);
    service
        .feed
        .publish(&event("note.archived", "n-1", &["acme"]));

    let (id, name, data) = frames.event().await;
    assert_eq!(id, updated.id().to_string());
    assert_eq!(name, "note.updated");
    assert_eq!(data["resource"], "n-1");
    assert_eq!(data["scopes"], serde_json::json!(["acme"]));
    assert_eq!(data["payload"], serde_json::json!({ "id": "n-1" }));
    assert!(data["occurred_at"].is_string());
    let (_, name, _) = frames.event().await;
    assert_eq!(name, "note.archived");
    assert_eq!(*service.recorded.asked.lock().unwrap(), [KINDS.to_vec()]);
}

#[tokio::test]
async fn a_scope_stream_gets_its_scope_and_no_kind_the_client_names() {
    let service = service(MemoryFeed::new(), None);
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/notes/events?scope=acme&events=note.created&events=other.thing",
        )
        .await,
    );

    service
        .feed
        .publish(&event("note.created", "n-1", &["acme"]));
    service
        .feed
        .publish(&event("note.updated", "n-2", &["globex"]));
    service.feed.publish(&event("note.updated", "n-3", &[]));
    service
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));

    let (_, name, data) = frames.event().await;
    assert_eq!(
        (name.as_str(), &data["resource"]),
        ("note.updated", &Value::from("n-1"))
    );
    // Only the declared kinds ever reached the feed.
    assert_eq!(*service.recorded.asked.lock().unwrap(), [KINDS.to_vec()]);
}

#[tokio::test]
async fn an_unscoped_stream_gets_every_tenant() {
    let service = service(MemoryFeed::new(), None);
    let mut frames = Frames::of(open(&service.router, "root", "/api/all/events").await);
    service
        .feed
        .publish(&event("note.updated", "n-2", &["globex"]));
    service.feed.publish(&event("note.archived", "n-3", &[]));
    assert_eq!(frames.event().await.2["resource"], "n-2");
    assert_eq!(frames.event().await.2["resource"], "n-3");
}

#[tokio::test]
async fn subscribe_is_granted_on_its_own_never_by_a_route_grant() {
    let service = service(MemoryFeed::new(), None);
    // `grace` may GET every route, and subscribe to nothing.
    for uri in [
        "/api/notes/n-1/events",
        "/api/notes/events?scope=acme",
        "/api/all/events",
    ] {
        let (status, body) = problem(open(&service.router, "grace", uri).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(body["type"], "urn:jenny:problem:forbidden");
    }
    assert_eq!(
        open(&service.router, "grace", "/api/notes/n-1")
            .await
            .status(),
        StatusCode::OK
    );
    // A grant on one scope opens neither another tenant's scope nor its notes: the
    // loader's parents decide.
    for uri in ["/api/notes/events?scope=globex", "/api/notes/n-2/events"] {
        assert_eq!(
            open(&service.router, "ada", uri).await.status(),
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
    // Unscoped needs a grant on the adapter.
    assert_eq!(
        open(&service.router, "ada", "/api/all/events")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(service.recorded.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_resource_is_404_and_a_bad_scope_400() {
    let service = service(MemoryFeed::new(), None);
    let (status, _) =
        problem(open(&service.router, "ada", "/api/notes/missing/events").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for uri in ["/api/notes/events", "/api/notes/events?scope=no%20such"] {
        let (status, body) = problem(open(&service.router, "ada", uri).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["type"], "urn:jenny:problem:invalid");
    }
}

#[tokio::test]
async fn a_client_that_resumes_is_told_to_reset_first() {
    let service = service(MemoryFeed::new(), None);
    let mut frames = Frames::of(
        open_with(
            &service.router,
            "ada",
            "/api/notes/n-1/events",
            Some("8f14e45f-ea1a-4a2c-9a1e-2d4c1f0b3a77"),
        )
        .await,
    );
    service
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    let reset = frames.next().await.unwrap();
    assert!(
        reset.lines().any(|line| line == "event: reset"),
        "{reset:?}"
    );
    assert!(reset.lines().any(|line| line == "data: {}"), "{reset:?}");
    assert_eq!(frames.event().await.1, "note.updated");
}

#[tokio::test(start_paused = true)]
async fn an_idle_stream_sends_heartbeats() {
    let runtime = StreamRuntime::new(StreamLimits::default(), Duration::from_secs(15));
    let service = service(MemoryFeed::new(), Some(runtime));
    let mut frames =
        Frames::of(open(&service.router, "ada", "/api/notes/n-1/events").await).paused();
    let started = tokio::time::Instant::now();
    let heartbeat = frames.next().await.unwrap();
    assert!(heartbeat.starts_with(':'), "a comment line: {heartbeat:?}");
    assert!(started.elapsed() >= Duration::from_secs(15));
}

#[tokio::test]
async fn past_either_limit_a_stream_is_refused_and_a_disconnect_frees_its_slot() {
    let limits = StreamLimits::new(2, 1);
    let runtime = StreamRuntime::new(limits.clone(), Duration::from_secs(3600));
    let service = service(MemoryFeed::new(), Some(runtime));
    let ada = open(&service.router, "ada", "/api/notes/n-1/events").await;
    assert_eq!(ada.status(), StatusCode::OK);

    let (status, body) =
        problem(open(&service.router, "ada", "/api/notes/events?scope=acme").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body["detail"].as_str().unwrap().contains("principal"),
        "{body}"
    );

    let bob = open(&service.router, "bob", "/api/notes/n-1/events").await;
    assert_eq!(bob.status(), StatusCode::OK);
    let (status, body) = problem(open(&service.router, "cyd", "/api/notes/n-1/events").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body["detail"].as_str().unwrap().contains("instance"),
        "{body}"
    );

    // The client goes away: its body is dropped, and its slot freed.
    drop(ada);
    assert_eq!(limits.open(), 1);
    let again = open(&service.router, "ada", "/api/notes/n-1/events").await;
    assert_eq!(again.status(), StatusCode::OK);
    drop((again, bob));
    assert_eq!(limits.open(), 0);
}

#[tokio::test]
async fn a_stream_that_falls_behind_ends() {
    let service = service(MemoryFeed::new().with_capacity(1), None);
    let mut frames = Frames::of(open(&service.router, "ada", "/api/notes/n-1/events").await);
    for _ in 0..3 {
        service
            .feed
            .publish(&event("note.updated", "n-1", &["acme"]));
    }
    assert_eq!(frames.event().await.1, "note.updated");
    assert_eq!(frames.next().await, None, "ended after lagging");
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
async fn a_scope_stream_ends_when_the_scopes_go_stale() {
    let tree = Arc::new(Staling::default());
    let service = service(MemoryFeed::new().with_scope_tree(tree.clone()), None);
    let mut frames = Frames::of(open(&service.router, "ada", "/api/notes/events?scope=acme").await);
    service
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    assert_eq!(frames.event().await.1, "note.updated");
    tree.0.store(true, Ordering::SeqCst);
    service
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    assert_eq!(frames.next().await, None, "ended on stale scopes");
}

#[tokio::test(start_paused = true)]
async fn a_stream_ends_when_its_credential_expires() {
    let service = service(MemoryFeed::new(), None);
    let mut frames =
        Frames::of(open(&service.router, "ada:30", "/api/notes/n-1/events").await).paused();
    service
        .feed
        .publish(&event("note.updated", "n-1", &["acme"]));
    assert_eq!(frames.event().await.1, "note.updated");
    let started = tokio::time::Instant::now();
    assert_eq!(frames.next().await, None, "ended at expiry");
    assert!(started.elapsed() >= Duration::from_secs(28));
}

#[tokio::test]
async fn a_stopped_runtime_ends_its_streams() {
    let runtime = StreamRuntime::new(StreamLimits::default(), Duration::from_secs(3600));
    let service = service(MemoryFeed::new(), Some(runtime.clone()));
    let mut frames = Frames::of(open(&service.router, "ada", "/api/notes/n-1/events").await);
    runtime.stop();
    assert_eq!(frames.next().await, None);
}

#[test]
fn a_stream_declared_wrong_fails_at_mount() {
    let feed: Arc<dyn EventFeed> = Arc::new(MemoryFeed::new());
    let none: [&str; 0] = [];
    for (routes, expected) in [
        (
            Routes::new("a").events("/e", EventStream::of(none).unscoped().feed(feed.clone())),
            "events it follows",
        ),
        (
            Routes::new("b").events("/e", EventStream::of(KINDS).feed(feed.clone())),
            "needs a target",
        ),
        (
            Routes::new("c").events(
                "/notes/{note}/events",
                EventStream::of(KINDS)
                    .for_resource("id", load)
                    .feed(feed.clone()),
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
fn an_events_route_is_never_patched() {
    let feed: Arc<dyn EventFeed> = Arc::new(MemoryFeed::new());
    let adapter = RestAdapter::new("my-notes")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(
            Routes::new("notes")
                .put("/notes/events", || async { "" })
                .events(
                    "/notes/events",
                    EventStream::of(KINDS).within_scope().feed(feed),
                ),
        )
        .unwrap();
    assert!(
        !adapter.resources()[0]
            .endpoints()
            .iter()
            .any(|e| e.method == "PATCH")
    );
}

#[tokio::test]
async fn a_streams_metrics_carry_its_route_template_and_why_it_ended() {
    let recording = jenny_core::testing::metrics::recording();
    let feed = MemoryFeed::new().with_capacity(1);
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .mount(Routes::new("metered").events(
            "/metered/{id}/events",
            EventStream::of(KINDS).for_resource("id", load).feed(shared),
        ))
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router()
        .layer(Extension(StreamRuntime::new(
            StreamLimits::new(10, 1),
            Duration::from_secs(3600),
        )));

    let mut frames = Frames::of(open(&router, "ada", "/api/metered/n-1/events").await);
    // Refused: `eve` holds no grant, and `ada` is at her limit.
    let (status, _) = problem(open(&router, "eve", "/api/metered/n-1/events").await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = problem(open(&router, "ada", "/api/metered/n-1/events").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // A missing note is neither: it is not counted.
    let (status, _) = problem(open(&router, "bob", "/api/metered/missing/events").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // One event, then it falls behind and is dropped.
    for _ in 0..3 {
        feed.publish(&event("note.updated", "n-1", &["acme"]));
    }
    assert_eq!(frames.event().await.1, "note.updated");
    assert_eq!(frames.next().await, None);
    drop(frames);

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
        "jenny.streams.refused",
        "jenny.streams.dropped",
    ] {
        let points = mine(name);
        assert!(!points.is_empty(), "{name}");
        for point in &points {
            assert_eq!(point.attribute("jenny.stream.protocol"), Some("sse"));
            // The template, never the note's id.
            assert!(
                point
                    .attribute("jenny.stream.route")
                    .unwrap()
                    .ends_with("/metered/{id}/events"),
                "{point:?}"
            );
        }
    }
    let reasons = |name: &str| {
        mine(name)
            .iter()
            .filter_map(|p| p.attribute("reason").map(str::to_string))
            .collect::<Vec<_>>()
    };
    assert_eq!(reasons("jenny.streams.refused"), ["forbidden", "limit"]);
    assert_eq!(reasons("jenny.streams.dropped"), ["lagged"]);
}
