//! A live resource over SSE (ADR-022, decision 11), end to end: a real adapter with the
//! authentication and authorization layers, Cedar with the reference HTTP schema and
//! the `subscribe` declaration merged in, a `Memory` store whose changes announce their
//! patches, and a `MemoryFeed` they are published to.
#![cfg(feature = "streams")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, BodyDataStream};
use axum::{Extension, Router};
use futures::StreamExt;
use jenny_core::domain::{Aggregate, AuthenticationError, Credentials, Principal, ScopeId};
use jenny_core::memory::{Memory, MemoryFeed};
use jenny_core::port::outbound::{Authenticator, Authorizer, EventEnvelope, Resource};
use jenny_core::port::{Context, EventFeed, Events, Store, StoreExt, Version};
use jenny_core::streams::{
    LiveResource, StreamLimits, StreamRuntime, subscribe_schema_fragment_for,
};
use jenny_rest::security::{Authentication, Authorization};
use jenny_rest::{RestAdapter, Routes, StatusCode};
use jenny_security::CedarAuthorizer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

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

const SCHEMA_EXTRA: &str = "entity Doc in [Scope];\n";

/// Everyone may read every route; `subscribe` is granted on its own, in `acme`.
const POLICIES: &str = r#"
permit (principal, action in Action::"read", resource);

permit (principal, action == Action::"subscribe", resource in Scope::"acme")
when { ["ada", "bob"].contains(principal.id) };
"#;

fn authorizer() -> Arc<dyn Authorizer> {
    let schema = std::fs::read_to_string("../../docs/data/cedar/http.cedarschema").unwrap();
    Arc::new(
        CedarAuthorizer::new(POLICIES)
            .unwrap()
            .with_schema_fragment(subscribe_schema_fragment_for(["Doc"]))
            .unwrap()
            .with_schema(&format!("{schema}\n{SCHEMA_EXTRA}"))
            .unwrap(),
    )
}

#[derive(Clone, Serialize, Deserialize)]
struct Doc {
    id: String,
    title: String,
    scope: ScopeId,
}

impl Aggregate for Doc {
    type Id = String;
    const KIND: &'static str = "doc";

    fn id(&self) -> String {
        self.id.clone()
    }

    fn scopes(&self) -> Vec<ScopeId> {
        vec![self.scope.clone()]
    }
}

/// What the opening read does besides reading, on its second call (after subscribing).
const PLAIN: u8 = 0;
/// A writer's change lands before the read: the read sees it.
const CHANGE_BEFORE_READING: u8 = 1;
/// A writer's change lands right after the read: only the feed has it.
const CHANGE_AFTER_READING: u8 = 2;
/// The resource is gone by the second read.
const GONE: u8 = 3;

#[derive(Clone)]
struct Service {
    feed: MemoryFeed,
    docs: Arc<Memory<Doc>>,
    events: Arc<Events>,
    reads: Arc<AtomicUsize>,
    meanwhile: Arc<AtomicU8>,
    router: Router,
}

impl Service {
    async fn retitle(&self, id: &str, title: &str) -> Version {
        retitle(&self.docs, &self.events, id, title).await
    }
}

async fn retitle(docs: &Memory<Doc>, events: &Events, id: &str, title: &str) -> Version {
    let cx = Context::new();
    let title = title.to_string();
    docs.change(&id.to_string(), move |doc| {
        doc.title = title;
        Ok(())
    })
    .raising(events, &cx)
    .announcing_changes()
    .await
    .unwrap()
    .aggregate
    .version()
}

/// Docs `d-1` (in `acme`) and `d-2` (in `globex`), both at version 1.
async fn serve_docs(feed: MemoryFeed, runtime: Option<StreamRuntime>) -> Service {
    let docs = Arc::new(Memory::<Doc>::new());
    for (id, scope) in [("d-1", "acme"), ("d-2", "globex")] {
        docs.insert(Doc {
            id: id.to_string(),
            title: "first".to_string(),
            scope: ScopeId::new(scope).unwrap(),
        })
        .await
        .unwrap();
    }
    let events = Arc::new(Events::new(Arc::new(feed.clone())));
    let reads = Arc::new(AtomicUsize::new(0));
    let meanwhile = Arc::new(AtomicU8::new(PLAIN));
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());

    let (store, publish, count, when) = (
        docs.clone(),
        events.clone(),
        reads.clone(),
        meanwhile.clone(),
    );
    let live = LiveResource::<Doc>::of("id", move |id: String, _cx: Context| {
        let (docs, events, reads, meanwhile) =
            (store.clone(), publish.clone(), count.clone(), when.clone());
        async move {
            let second = reads.fetch_add(1, Ordering::SeqCst) % 2 == 1;
            let meanwhile = if second {
                meanwhile.load(Ordering::SeqCst)
            } else {
                PLAIN
            };
            if meanwhile == GONE {
                return Err(jenny_core::domain::DomainError::not_found());
            }
            if meanwhile == CHANGE_BEFORE_READING {
                retitle(&docs, &events, &id, "meanwhile").await;
            }
            let doc = docs.load(&id).await?;
            if meanwhile == CHANGE_AFTER_READING {
                retitle(&docs, &events, &id, "meanwhile").await;
            }
            Ok((
                doc.version(),
                Resource::new("Doc", doc.id()).within(Resource::new("Scope", doc.scope.as_str())),
            ))
        }
    })
    .feed(shared);

    let router = RestAdapter::new("my-docs")
        .unwrap()
        .mount(
            Routes::new("docs")
                .get("/docs/{id}", || async { "a doc" })
                .changes("/docs/{id}/changes", live),
        )
        .unwrap()
        .layer(Authorization::new(authorizer()))
        .layer(Authentication::required(Arc::new(ByName)))
        .into_router()
        .layer(Extension(runtime.unwrap_or_else(|| {
            StreamRuntime::new(StreamLimits::default(), Duration::from_secs(3600))
        })));
    Service {
        feed,
        docs,
        events,
        reads,
        meanwhile,
        router,
    }
}

async fn open(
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

/// One SSE event: its `id` (none for a reset), `event` and `data`.
#[derive(Debug, PartialEq)]
struct Frame {
    id: Option<u64>,
    event: String,
    data: Value,
}

fn patch(version: u64, title: &str) -> Frame {
    Frame {
        id: Some(version),
        event: "patch".to_string(),
        data: json!([{ "op": "replace", "path": "/title", "value": title }]),
    }
}

fn reset(version: u64) -> Frame {
    Frame {
        id: None,
        event: "reset".to_string(),
        data: json!({ "version": version }),
    }
}

/// Reads SSE frames, each up to its blank line.
struct Frames {
    body: BodyDataStream,
    buffer: String,
}

impl Frames {
    fn of(response: axum::response::Response) -> Self {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        Self {
            body: response.into_body().into_data_stream(),
            buffer: String::new(),
        }
    }

    /// The next raw frame, or `None` when the stream ended.
    async fn raw(&mut self) -> Option<String> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let frame = self.buffer[..end].to_string();
                self.buffer.drain(..end + 2);
                return Some(frame);
            }
            match tokio::time::timeout(Duration::from_secs(5), self.body.next())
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

    async fn next(&mut self) -> Frame {
        let frame = self.raw().await.expect("an event");
        let field = |name: &str| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}:")))
                .map(|value| value.trim_start().to_string())
        };
        Frame {
            id: field("id").map(|id| id.parse().unwrap()),
            event: field("event").unwrap_or_else(|| panic!("no event in {frame:?}")),
            data: serde_json::from_str(&field("data").unwrap()).unwrap(),
        }
    }

    /// Nothing more arrives for a moment.
    async fn quiet(&mut self) {
        let more = tokio::time::timeout(Duration::from_millis(200), self.body.next()).await;
        assert!(more.is_err(), "nothing more, got {more:?}");
    }
}

async fn problem(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn an_up_to_date_client_gets_patches_with_consecutive_ids() {
    let service = serve_docs(MemoryFeed::new(), None).await;
    // `?since=` with the ETag as read, and a reconnecting browser's `Last-Event-ID`.
    let mut by_since = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=%221%22",
            None,
        )
        .await,
    );
    let mut by_last_id =
        Frames::of(open(&service.router, "bob", "/api/docs/d-1/changes", Some("1")).await);
    assert_eq!(service.retitle("d-1", "second").await, Version::new(2));
    assert_eq!(service.retitle("d-1", "third").await, Version::new(3));
    // Another doc's changes are not this stream's.
    service.retitle("d-2", "elsewhere").await;
    for frames in [&mut by_since, &mut by_last_id] {
        assert_eq!(frames.next().await, patch(2, "second"));
        assert_eq!(frames.next().await, patch(3, "third"));
        frames.quiet().await;
    }

    // The patches turn the copy read at 1 into the current one.
    let mut copy = json!({ "id": "d-1", "title": "first", "scope": "acme" });
    for operations in [patch(2, "second").data, patch(3, "third").data] {
        let operations: json_patch::Patch = serde_json::from_value(operations).unwrap();
        json_patch::patch(&mut copy, &operations).unwrap();
    }
    let current = service.docs.load(&"d-1".to_string()).await.unwrap();
    assert_eq!(copy["title"], current.title);
}

#[tokio::test]
async fn a_client_behind_or_without_a_version_resets_first() {
    let service = serve_docs(MemoryFeed::new(), None).await;
    service.retitle("d-1", "second").await;
    for (uri, last_event_id) in [
        ("/api/docs/d-1/changes?since=1", None),
        ("/api/docs/d-1/changes", None),
        // An id that is no version (an event stream's uuid) is no version.
        (
            "/api/docs/d-1/changes",
            Some("8f14e45f-ea1a-4a2c-9a1e-2d4c1f0b3a77"),
        ),
        // `Last-Event-ID` wins over `?since=`.
        ("/api/docs/d-1/changes?since=2", Some("1")),
    ] {
        let mut frames = Frames::of(open(&service.router, "ada", uri, last_event_id).await);
        assert_eq!(frames.next().await, reset(2), "{uri} {last_event_id:?}");
    }
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    assert_eq!(frames.next().await, reset(2));
    service.retitle("d-1", "third").await;
    assert_eq!(frames.next().await, patch(3, "third"));
}

#[tokio::test]
async fn a_missing_patch_resets_and_the_stream_goes_on() {
    let service = serve_docs(MemoryFeed::new(), None).await;
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    // Patches 2 and 3 as the feed delivers them: 2 was lost on the way.
    let updated = |version: u64| {
        let payload = json!({
            "id": "d-1",
            "version": version,
            "changes": [{ "op": "replace", "path": "/title", "value": format!("v{version}") }],
        });
        EventEnvelope::new("doc.updated", payload.to_string().into_bytes())
            .with_resource(Some("d-1".to_string()))
            .with_scopes([ScopeId::new("acme").unwrap()])
    };
    service.feed.publish(&updated(3));
    service.feed.publish(&updated(4));
    // Late, and already behind the reset.
    service.feed.publish(&updated(2));
    service.feed.publish(&updated(5));
    assert_eq!(frames.next().await, reset(3));
    assert_eq!(frames.next().await, patch(4, "v4"));
    assert_eq!(frames.next().await, patch(5, "v5"));
    frames.quiet().await;
}

#[tokio::test]
async fn a_change_between_subscribing_and_reading_arrives_exactly_once() {
    // Read after it: the version read has it, and its buffered patch is dropped.
    let service = serve_docs(MemoryFeed::new(), None).await;
    service
        .meanwhile
        .store(CHANGE_BEFORE_READING, Ordering::SeqCst);
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    assert_eq!(frames.next().await, reset(2));
    service.retitle("d-1", "third").await;
    assert_eq!(frames.next().await, patch(3, "third"));
    frames.quiet().await;
    assert_eq!(
        service.reads.load(Ordering::SeqCst),
        2,
        "read, then read again"
    );

    // Read before it: only the feed has it, and it is sent once.
    let service = serve_docs(MemoryFeed::new(), None).await;
    service
        .meanwhile
        .store(CHANGE_AFTER_READING, Ordering::SeqCst);
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    assert_eq!(frames.next().await, patch(2, "meanwhile"));
    service.retitle("d-1", "third").await;
    assert_eq!(frames.next().await, patch(3, "third"));
    frames.quiet().await;
}

#[tokio::test]
async fn opening_is_the_read_then_subscribe_then_the_limits() {
    let service = serve_docs(MemoryFeed::new(), None).await;
    let (status, _) =
        problem(open(&service.router, "ada", "/api/docs/missing/changes", None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // `grace` may GET the doc, and subscribe to nothing.
    let (status, body) =
        problem(open(&service.router, "grace", "/api/docs/d-1/changes", None).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["type"], "urn:jenny:problem:forbidden");
    assert_eq!(
        open(&service.router, "grace", "/api/docs/d-1", None)
            .await
            .status(),
        StatusCode::OK
    );
    // `ada`'s grant in `acme` does not open `globex`'s doc.
    let (status, _) =
        problem(open(&service.router, "ada", "/api/docs/d-2/changes", None).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A `since` that is no version.
    let (status, body) = problem(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=three",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["type"], "urn:jenny:problem:invalid");
    // None of them subscribed.
    assert_eq!(service.feed.subscribers(), 0);

    let limited = serve_docs(
        MemoryFeed::new(),
        Some(StreamRuntime::new(
            StreamLimits::new(10, 1),
            Duration::from_secs(3600),
        )),
    )
    .await;
    let open_one = open(&limited.router, "ada", "/api/docs/d-1/changes", None).await;
    assert_eq!(open_one.status(), StatusCode::OK);
    let (status, _) =
        problem(open(&limited.router, "ada", "/api/docs/d-1/changes", None).await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.feed.subscribers(), 1);
}

#[tokio::test]
async fn a_failure_after_the_slot_was_taken_frees_it() {
    let limits = StreamLimits::new(10, 1);
    let service = serve_docs(
        MemoryFeed::new(),
        Some(StreamRuntime::new(
            limits.clone(),
            Duration::from_secs(3600),
        )),
    )
    .await;
    service.meanwhile.store(GONE, Ordering::SeqCst);
    let (status, _) =
        problem(open(&service.router, "ada", "/api/docs/d-1/changes", None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        service.reads.load(Ordering::SeqCst),
        2,
        "gone at the second read"
    );
    assert_eq!((limits.open(), service.feed.subscribers()), (0, 0));
    // The principal's one slot is free again.
    service.meanwhile.store(PLAIN, Ordering::SeqCst);
    let again = open(&service.router, "ada", "/api/docs/d-1/changes", None).await;
    assert_eq!(again.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_live_resource_ends_like_any_stream() {
    // It falls behind.
    let service = serve_docs(MemoryFeed::new().with_capacity(1), None).await;
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    for title in ["second", "third", "fourth"] {
        service.retitle("d-1", title).await;
    }
    assert_eq!(frames.next().await, patch(2, "second"));
    assert_eq!(frames.raw().await, None, "ended after lagging");

    // The listeners close.
    let runtime = StreamRuntime::new(StreamLimits::default(), Duration::from_secs(3600));
    let service = serve_docs(MemoryFeed::new(), Some(runtime.clone())).await;
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    runtime.stop();
    assert_eq!(frames.raw().await, None);
}

#[tokio::test]
async fn its_metrics_carry_sse_and_the_route_template() {
    let recording = jenny_core::testing::metrics::recording();
    let service = serve_docs(MemoryFeed::new(), None).await;
    let mut frames = Frames::of(
        open(
            &service.router,
            "ada",
            "/api/docs/d-1/changes?since=1",
            None,
        )
        .await,
    );
    service.retitle("d-1", "second").await;
    assert_eq!(frames.next().await, patch(2, "second"));
    let (status, _) =
        problem(open(&service.router, "grace", "/api/docs/d-1/changes", None).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    drop(frames);

    for name in [
        "jenny.streams.opened",
        "jenny.streams.open",
        "jenny.streams.events",
        "jenny.streams.refused",
    ] {
        let points: Vec<_> = recording
            .points(name)
            .into_iter()
            .filter(|p| {
                p.attribute("jenny.stream.route")
                    .is_some_and(|route| route.contains("/docs/"))
            })
            .collect();
        assert!(!points.is_empty(), "{name}");
        for point in points {
            assert_eq!(point.attribute("jenny.stream.protocol"), Some("sse"));
            assert_eq!(
                point.attribute("jenny.stream.route"),
                Some("/api/docs/{id}/changes"),
                "{point:?}"
            );
        }
    }
}

#[test]
fn a_live_resource_declared_wrong_fails_at_mount() {
    let feed: Arc<dyn EventFeed> = Arc::new(MemoryFeed::new());
    let read = |id: String, _cx: Context| async move {
        Ok::<_, jenny_core::domain::DomainError>((Version::FIRST, Resource::new("Doc", id)))
    };
    for (routes, expected) in [
        (
            Routes::new("a").changes("/docs/{id}/changes", LiveResource::<Doc>::of("id", read)),
            "needs a feed",
        ),
        (
            Routes::new("b").changes(
                "/docs/{doc}/changes",
                LiveResource::<Doc>::of("id", read).feed(feed.clone()),
            ),
            "`{id}`",
        ),
    ] {
        let err = RestAdapter::new("my-docs")
            .unwrap()
            .mount(routes)
            .err()
            .expect("refused");
        assert!(format!("{err:#}").contains(expected), "{err:#}");
    }
    // Never patched, and a `HEAD` opens nothing.
    let adapter = RestAdapter::new("my-docs")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(
            Routes::new("docs")
                .put("/docs/{id}/changes", || async { "" })
                .changes(
                    "/docs/{id}/changes",
                    LiveResource::<Doc>::of("id", read).feed(feed),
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
async fn a_head_opens_nothing() {
    let service = serve_docs(MemoryFeed::new(), None).await;
    let response = service
        .router
        .clone()
        .oneshot(
            http::Request::head("/api/docs/d-1/changes")
                .header("authorization", "Bearer ada")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(service.feed.subscribers(), 0);
}
