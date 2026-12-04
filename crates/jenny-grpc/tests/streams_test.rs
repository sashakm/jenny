//! Streams over gRPC (ADR-022), in-process: the runtime every service stream gets
//! (expiry, the shared limits, the metrics), and with `streams` the event streams and
//! live resources, through a `GrpcRouter` with authentication and a gate.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt as _;
use http::uri::PathAndQuery;
use jenny_core::domain::{
    AuthenticationError, AuthorizationError, CredentialDescriptor, CredentialKind, Credentials,
    Principal,
};
use jenny_core::port::Context;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer};
use jenny_core::proto::ProtoContract;
use jenny_core::streams::StreamLimits;
use jenny_grpc::security::{Authentication, Authorization};
use jenny_grpc::{GrpcAdapter, GrpcHealth, GrpcResult, GrpcRouter, GrpcRoutes, State};
use jenny_macros::Dto;
use tokio::sync::watch;
use tonic::{Code, Request, Status, Streaming};
use tonic_prost::ProstCodec;

/// The id of a note.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct NoteId {
    #[dto(tag = 1)]
    id: String,
}

/// A note.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Note {
    #[dto(tag = 1)]
    id: String,
}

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

/// Every method for everyone but `mallory`; `subscribe` within `Scope::"acme"` for ada
/// and bob, and on the adapter for root. Records the `subscribe` checks.
#[derive(Default)]
struct Policies(Mutex<Vec<AccessRequest>>);

#[async_trait]
impl Authorizer for Policies {
    async fn authorize(
        &self,
        principal: &Principal,
        request: &AccessRequest,
    ) -> Result<(), AuthorizationError> {
        let who = principal.id();
        let granted = if request.action() == "subscribe" {
            self.0.lock().unwrap().push(request.clone());
            let resource = request.resource();
            let uid = |kind: &str, id: &str| format!("{kind}::{id}");
            let mut uids = vec![uid(resource.kind(), resource.id())];
            uids.extend(resource.parents().iter().map(|p| uid(p.kind(), p.id())));
            (["ada", "bob"].contains(&who) && uids.iter().any(|u| u == "Scope::acme"))
                || (who == "root" && uids.iter().any(|u| u == "Adapter::urn:my-notes"))
        } else {
            request.action().starts_with('/') && who != "mallory"
        };
        if granted {
            Ok(())
        } else {
            Err(AuthorizationError::denied("denied"))
        }
    }
}

async fn forever(
    State(()): State<()>,
    _: Context,
    request: NoteId,
) -> GrpcResult<futures::stream::BoxStream<'static, GrpcResult<Note>>> {
    let first = Note { id: request.id };
    Ok(futures::stream::once(async move { Ok(first) })
        .chain(futures::stream::pending())
        .boxed())
}

fn contract() -> ProtoContract {
    ProtoContract::new("notes.v1")
        .message::<NoteId>()
        .message::<Note>()
}

async fn refusing(
    State(()): State<()>,
    _: Context,
    _: NoteId,
) -> GrpcResult<futures::stream::BoxStream<'static, GrpcResult<Note>>> {
    Err(jenny_core::domain::DomainError::not_found().into())
}

fn plain() -> GrpcRoutes {
    GrpcRoutes::service("notes.v1.Notes")
        .server_streaming("Forever", forever)
        .server_streaming("Measured", forever)
        .server_streaming("Refusing", refusing)
        .with_state(())
}

struct Server {
    router: GrpcRouter,
    _stop: watch::Sender<bool>,
}

fn serve(adapter: GrpcAdapter) -> Server {
    let (stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping)
        .adapter(adapter, 64 * 1024)
        .unwrap();
    Server {
        router,
        _stop: stop,
    }
}

fn gated(adapter: GrpcAdapter, policies: Arc<Policies>) -> GrpcAdapter {
    adapter
        .authenticate(Authentication::required(Arc::new(ByName)))
        .authorize(Authorization::new(policies))
}

fn as_user<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

async fn open<Req, Resp>(
    router: &GrpcRouter,
    path: &'static str,
    request: Request<Req>,
) -> Result<Streaming<Resp>, Status>
where
    Req: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    let mut client = tonic::client::Grpc::new(router.clone());
    client.ready().await.unwrap();
    client
        .server_streaming(
            request,
            PathAndQuery::from_static(path),
            ProstCodec::<Req, Resp>::default(),
        )
        .await
        .map(tonic::Response::into_inner)
}

async fn forever_as(router: &GrpcRouter, token: &str) -> Result<Streaming<Note>, Status> {
    let request = as_user(NoteId { id: "n-1".into() }, token);
    open(router, "/notes.v1.Notes/Forever", request).await
}

/// The next message, or how the stream ended; fails the test after 5 s of silence.
async fn next<T>(stream: &mut Streaming<T>) -> Result<Option<T>, Status> {
    tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the stream sent something or ended within 5 s")
}

/// Whether the stream stays silent for a moment.
async fn quiet<T: std::fmt::Debug>(stream: &mut Streaming<T>) {
    let sent = tokio::time::timeout(Duration::from_millis(150), stream.message()).await;
    assert!(sent.is_err(), "expected nothing, got {sent:?}");
}

#[tokio::test]
async fn a_server_stream_ends_unauthenticated_when_its_credential_expires() {
    let adapter = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", plain())
        .unwrap();
    let server = serve(gated(adapter, Arc::default()));
    let mut stream = forever_as(&server.router, "ada:1").await.unwrap();
    assert_eq!(next(&mut stream).await.unwrap().unwrap().id, "n-1");
    let ended = next(&mut stream).await.unwrap_err();
    assert_eq!(ended.code(), Code::Unauthenticated);
    assert_eq!(ended.message(), "credential expired");

    // A credential that does not expire keeps its stream.
    let mut stream = forever_as(&server.router, "ada").await.unwrap();
    next(&mut stream).await.unwrap().unwrap();
    quiet(&mut stream).await;
}

#[tokio::test]
async fn a_server_stream_holds_a_slot_of_the_shared_limits() {
    let limits = StreamLimits::new(10, 2);
    let adapter = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", plain())
        .unwrap()
        .stream_limits(limits.clone());
    let server = serve(gated(adapter, Arc::default()));
    let ada = Principal::builder("ada").build();

    // An SSE stream of ada's, as jenny-rest would hold it, on the same limits.
    let sse = limits.acquire(&ada).unwrap();
    let mut grpc = forever_as(&server.router, "ada").await.unwrap();
    next(&mut grpc).await.unwrap().unwrap();
    assert_eq!(limits.open_for(&ada), 2);

    let refused = forever_as(&server.router, "ada").await.unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    // Another principal has slots of its own.
    let mut bob = forever_as(&server.router, "bob").await.unwrap();
    next(&mut bob).await.unwrap().unwrap();

    drop(sse);
    let mut again = forever_as(&server.router, "ada").await.unwrap();
    next(&mut again).await.unwrap().unwrap();
    // A stream that ends frees its slot.
    drop((grpc, again, bob));
    tokio::time::timeout(Duration::from_secs(5), async {
        while limits.open() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every slot is freed");
}

#[tokio::test]
async fn an_anonymous_stream_counts_against_the_instance_and_without_limits_nothing_does() {
    let limits = StreamLimits::new(1, 1);
    let adapter = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", plain())
        .unwrap()
        .stream_limits(limits.clone());
    let server = serve(adapter);
    let anonymous = || Request::new(NoteId { id: "n-1".into() });
    let mut first = open::<_, Note>(&server.router, "/notes.v1.Notes/Forever", anonymous())
        .await
        .unwrap();
    next(&mut first).await.unwrap().unwrap();
    let refused = open::<_, Note>(&server.router, "/notes.v1.Notes/Forever", anonymous())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);

    let unlimited = serve(
        GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(contract())
            .mount("notes", plain())
            .unwrap(),
    );
    let mut streams = Vec::new();
    for _ in 0..20 {
        let mut stream = open::<_, Note>(&unlimited.router, "/notes.v1.Notes/Forever", anonymous())
            .await
            .unwrap();
        next(&mut stream).await.unwrap().unwrap();
        streams.push(stream);
    }
}

#[tokio::test]
async fn health_watch_is_neither_counted_nor_ended_by_an_expiry() {
    use jenny_grpc::health::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
    let limits = StreamLimits::new(10, 1);
    let adapter = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", plain())
        .unwrap()
        .stream_limits(limits.clone());
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = ready.clone();
    let health = GrpcHealth::new(["notes.v1.Notes".to_string()], move || {
        let ready = flag.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { ready })
    });
    let (_stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping)
        .adapter(gated(adapter, Arc::default()), 64 * 1024)
        .unwrap()
        .health(health, false)
        .unwrap();

    // With a credential about to expire, which health never reads.
    let request = as_user(HealthCheckRequest::default(), "ada:1");
    let mut watching: Streaming<HealthCheckResponse> =
        open(&router, "/grpc.health.v1.Health/Watch", request)
            .await
            .unwrap();
    let first = next(&mut watching).await.unwrap().unwrap();
    assert_eq!(first.status, ServingStatus::Serving as i32);
    assert_eq!(limits.open(), 0);
    // ada's one slot is still free for a stream of the service.
    let mut stream = forever_as(&router, "ada").await.unwrap();
    next(&mut stream).await.unwrap().unwrap();

    tokio::time::sleep(Duration::from_millis(1100)).await;
    ready.store(false, std::sync::atomic::Ordering::SeqCst);
    let changed = next(&mut watching).await.unwrap().unwrap();
    assert_eq!(changed.status, ServingStatus::NotServing as i32);
}

#[tokio::test]
async fn stream_metrics_carry_grpc_and_the_method_path() {
    let recording = jenny_core::testing::metrics::recording();
    let limits = StreamLimits::new(10, 1);
    let adapter = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", plain())
        .unwrap()
        .stream_limits(limits);
    let server = serve(gated(adapter, Arc::default()));
    let route = "/notes.v1.Notes/Measured";
    let request = || as_user(NoteId { id: "n-1".into() }, "ada:1");
    let mut stream: Streaming<Note> = open(&server.router, route, request()).await.unwrap();
    next(&mut stream).await.unwrap().unwrap();
    let refused = open::<_, Note>(&server.router, route, request())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(
        next(&mut stream).await.unwrap_err().code(),
        Code::Unauthenticated
    );

    let mine = |name: &str| {
        recording
            .points(name)
            .into_iter()
            .filter(|p| p.attribute("jenny.stream.route") == Some(route))
            .collect::<Vec<_>>()
    };
    for name in [
        "jenny.streams.open",
        "jenny.streams.opened",
        "jenny.streams.events",
    ] {
        let points = mine(name);
        assert!(!points.is_empty(), "{name}");
        for point in points {
            assert_eq!(
                point.keys(),
                ["jenny.stream.protocol", "jenny.stream.route"]
            );
            assert_eq!(point.attribute("jenny.stream.protocol"), Some("grpc"));
        }
    }
    // A handler that refuses opened no stream, and frees its slot.
    let refused = open::<_, Note>(&server.router, "/notes.v1.Notes/Refusing", request())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::NotFound);
    let refusing = |name: &str| {
        recording
            .points(name)
            .into_iter()
            .filter(|p| p.attribute("jenny.stream.route") == Some("/notes.v1.Notes/Refusing"))
            .count()
    };
    assert_eq!(refusing("jenny.streams.opened"), 0);
    assert_eq!(refusing("jenny.streams.open"), 0);

    for (name, reason) in [
        ("jenny.streams.refused", "limit"),
        ("jenny.streams.dropped", "expired"),
    ] {
        let points = mine(name);
        assert_eq!(points.len(), 1, "{name}");
        assert_eq!(
            points[0].keys(),
            ["jenny.stream.protocol", "jenny.stream.route", "reason"]
        );
        assert_eq!(points[0].attribute("reason"), Some(reason));
    }
}

#[cfg(feature = "streams")]
mod events {
    use jenny_core::domain::{Aggregate, DomainError, ScopeId};
    use jenny_core::memory::{Memory, MemoryFeed};
    use jenny_core::port::outbound::{EventEnvelope, Resource};
    use jenny_core::port::{EventFeed, Events, ScopeTree, ScopesStale, Store, StoreExt, Version};
    use jenny_core::streams::{EventStream, LiveResource};
    use jenny_grpc::streams::{
        Change, Patch, Reset, StreamEvent, Subscribe, WatchRequest, change, messages, stream_event,
        to_json,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::*;

    /// Notes `n-1` in `acme` and `n-2` in `globex` (`missing` is not found).
    fn load(
        id: String,
        _: Context,
    ) -> futures::future::BoxFuture<'static, Result<Resource, DomainError>> {
        Box::pin(async move {
            let scope = match id.as_str() {
                "n-1" => "acme",
                "n-2" => "globex",
                _ => return Err(DomainError::not_found()),
            };
            Ok(Resource::new("Note", id).within(Resource::new("Scope", scope)))
        })
    }

    fn event_streams(feed: &MemoryFeed) -> GrpcRoutes {
        let feed: Arc<dyn EventFeed> = Arc::new(feed.clone());
        let kinds = ["note.updated", "note.archived"];
        GrpcRoutes::service("notes.v1.Notes")
            .events(
                "WatchEvents",
                EventStream::of(kinds)
                    .for_resource("id", load)
                    .feed(feed.clone()),
            )
            .events(
                "WatchScope",
                EventStream::of(kinds).within_scope().feed(feed.clone()),
            )
            .events("WatchAll", EventStream::of(kinds).unscoped().feed(feed))
    }

    struct Streams {
        router: GrpcRouter,
        feed: MemoryFeed,
        policies: Arc<Policies>,
        _stop: watch::Sender<bool>,
    }

    fn serve_events(feed: MemoryFeed) -> Streams {
        let policies = Arc::new(Policies::default());
        let adapter = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(messages(contract()))
            .mount("notes", event_streams(&feed))
            .unwrap();
        let server = serve(gated(adapter, policies.clone()));
        Streams {
            router: server.router,
            feed,
            policies,
            _stop: server._stop,
        }
    }

    fn subscribe(resource: &str, scope: &str) -> Subscribe {
        Subscribe {
            resource: resource.into(),
            scope: scope.into(),
            last_event_id: String::new(),
        }
    }

    async fn watch(
        events: &Streams,
        path: &'static str,
        message: Subscribe,
        token: &str,
    ) -> Result<Streaming<StreamEvent>, Status> {
        open(&events.router, path, as_user(message, token)).await
    }

    fn publish(feed: &MemoryFeed, name: &str, resource: &str, scope: &str) {
        feed.publish(
            &EventEnvelope::new(
                name,
                serde_json::to_vec(&json!({ "id": resource })).unwrap(),
            )
            .with_resource(Some(resource.to_string()))
            .with_scopes([ScopeId::new(scope).unwrap()]),
        );
    }

    /// The name and resource of the next event.
    async fn next_event(stream: &mut Streaming<StreamEvent>) -> (String, String) {
        match next(stream).await.unwrap().unwrap().kind {
            Some(stream_event::Kind::Event(event)) => {
                assert_eq!(
                    to_json(event.payload.as_ref().unwrap())["id"],
                    event.resource
                );
                assert!(event.occurred_at.is_some());
                (event.name, event.resource)
            }
            other => panic!("not an event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_gate_runs_before_the_subscribe_check_and_both_must_grant() {
        let events = serve_events(MemoryFeed::new());
        let denied = watch(
            &events,
            "/notes.v1.Notes/WatchEvents",
            subscribe("n-1", ""),
            "mallory",
        )
        .await
        .unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied);
        assert!(
            events.policies.0.lock().unwrap().is_empty(),
            "no subscribe check"
        );

        // The method is granted, `subscribe` is not.
        let refused = watch(
            &events,
            "/notes.v1.Notes/WatchEvents",
            subscribe("n-1", ""),
            "eve",
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);
        let asked = events.policies.0.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].resource().kind(), "Note");
        assert_eq!(asked[0].resource().id(), "n-1");
    }

    #[tokio::test]
    async fn the_target_comes_from_the_request_message() {
        let events = serve_events(MemoryFeed::new());
        for (path, message, code) in [
            (
                "/notes.v1.Notes/WatchEvents",
                subscribe("", ""),
                Code::InvalidArgument,
            ),
            (
                "/notes.v1.Notes/WatchEvents",
                subscribe("missing", ""),
                Code::NotFound,
            ),
            // Another tenant's resource.
            (
                "/notes.v1.Notes/WatchEvents",
                subscribe("n-2", ""),
                Code::PermissionDenied,
            ),
            (
                "/notes.v1.Notes/WatchScope",
                subscribe("", ""),
                Code::InvalidArgument,
            ),
            (
                "/notes.v1.Notes/WatchScope",
                subscribe("", "not a scope!"),
                Code::InvalidArgument,
            ),
            (
                "/notes.v1.Notes/WatchScope",
                subscribe("", "globex"),
                Code::PermissionDenied,
            ),
            (
                "/notes.v1.Notes/WatchAll",
                subscribe("", ""),
                Code::PermissionDenied,
            ),
        ] {
            let status = watch(&events, path, message.clone(), "ada")
                .await
                .unwrap_err();
            assert_eq!(status.code(), code, "{path} {message:?}: {status:?}");
        }
        for (path, message, token) in [
            ("/notes.v1.Notes/WatchEvents", subscribe("n-1", ""), "ada"),
            ("/notes.v1.Notes/WatchScope", subscribe("", "acme"), "ada"),
            ("/notes.v1.Notes/WatchAll", subscribe("", ""), "root"),
        ] {
            watch(&events, path, message, token).await.unwrap();
        }
    }

    #[tokio::test]
    async fn events_are_filtered_by_kind_resource_and_scope() {
        let events = serve_events(MemoryFeed::new());
        let mut one = watch(
            &events,
            "/notes.v1.Notes/WatchEvents",
            subscribe("n-1", ""),
            "ada",
        )
        .await
        .unwrap();
        let mut acme = watch(
            &events,
            "/notes.v1.Notes/WatchScope",
            subscribe("", "acme"),
            "bob",
        )
        .await
        .unwrap();
        let mut all = watch(
            &events,
            "/notes.v1.Notes/WatchAll",
            subscribe("", ""),
            "root",
        )
        .await
        .unwrap();
        publish(&events.feed, "note.created", "n-1", "acme"); // not declared
        publish(&events.feed, "note.updated", "n-2", "globex");
        publish(&events.feed, "note.updated", "n-3", "acme");
        publish(&events.feed, "note.archived", "n-1", "acme");

        assert_eq!(
            next_event(&mut one).await,
            ("note.archived".into(), "n-1".into())
        );
        quiet(&mut one).await;
        assert_eq!(
            next_event(&mut acme).await,
            ("note.updated".into(), "n-3".into())
        );
        assert_eq!(
            next_event(&mut acme).await,
            ("note.archived".into(), "n-1".into())
        );
        quiet(&mut acme).await;
        for expected in [
            ("note.updated", "n-2"),
            ("note.updated", "n-3"),
            ("note.archived", "n-1"),
        ] {
            assert_eq!(
                next_event(&mut all).await,
                (expected.0.to_string(), expected.1.to_string())
            );
        }
    }

    #[tokio::test]
    async fn a_reconnect_gets_a_reset_first() {
        let events = serve_events(MemoryFeed::new());
        let mut message = subscribe("n-1", "");
        message.last_event_id = "an-id-seen-before".into();
        let mut stream = watch(&events, "/notes.v1.Notes/WatchEvents", message, "ada")
            .await
            .unwrap();
        assert_eq!(
            next(&mut stream).await.unwrap().unwrap().kind,
            Some(stream_event::Kind::Reset(Reset { version: 0 }))
        );
        publish(&events.feed, "note.updated", "n-1", "acme");
        assert_eq!(next_event(&mut stream).await.0, "note.updated");
    }

    #[tokio::test]
    async fn a_stream_that_falls_behind_ends_unavailable() {
        let events = serve_events(MemoryFeed::new().with_capacity(1));
        let mut stream = watch(
            &events,
            "/notes.v1.Notes/WatchScope",
            subscribe("", "acme"),
            "ada",
        )
        .await
        .unwrap();
        for _ in 0..5 {
            publish(&events.feed, "note.updated", "n-1", "acme");
        }
        let ended = loop {
            match next(&mut stream).await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("ended without a status"),
                Err(status) => break status,
            }
        };
        assert_eq!(ended.code(), Code::Unavailable);
    }

    /// Stale once told to be.
    #[derive(Default)]
    struct Staling(std::sync::atomic::AtomicBool);

    impl ScopeTree for Staling {
        fn ancestors(&self, scope: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                Err(ScopesStale::new("for the test"))
            } else {
                Ok(vec![scope.clone()])
            }
        }
    }

    #[tokio::test]
    async fn a_scope_stream_ends_unavailable_when_the_scopes_go_stale() {
        let tree = Arc::new(Staling::default());
        let events = serve_events(MemoryFeed::new().with_scope_tree(tree.clone()));
        let mut stream = watch(
            &events,
            "/notes.v1.Notes/WatchScope",
            subscribe("", "acme"),
            "ada",
        )
        .await
        .unwrap();
        publish(&events.feed, "note.updated", "n-1", "acme");
        assert_eq!(next_event(&mut stream).await.0, "note.updated");
        tree.0.store(true, std::sync::atomic::Ordering::SeqCst);
        publish(&events.feed, "note.updated", "n-1", "acme");
        let ended = next(&mut stream).await.unwrap_err();
        assert_eq!(ended.code(), Code::Unavailable);
        assert!(ended.message().contains("stale"), "{ended:?}");
    }

    /// A feed that ends at once, as one whose source went away.
    struct Ending;

    #[async_trait]
    impl EventFeed for Ending {
        async fn subscribe(
            &self,
            _: jenny_core::port::FeedRequest,
            _: &Context,
        ) -> Result<jenny_core::port::Feed, DomainError> {
            Ok(jenny_core::port::Feed::new(futures::stream::empty()))
        }
    }

    #[tokio::test]
    async fn a_feed_that_ends_while_the_server_runs_ends_the_stream_unavailable() {
        let adapter = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(messages(contract()))
            .mount(
                "notes",
                GrpcRoutes::service("notes.v1.Notes").events(
                    "WatchAll",
                    EventStream::of(["note.updated"])
                        .unscoped()
                        .feed(Arc::new(Ending)),
                ),
            )
            .unwrap();
        let server = serve(gated(adapter, Arc::default()));
        let mut stream: Streaming<StreamEvent> = open(
            &server.router,
            "/notes.v1.Notes/WatchAll",
            as_user(subscribe("", ""), "root"),
        )
        .await
        .unwrap();
        let ended = next(&mut stream).await.unwrap_err();
        assert_eq!(ended.code(), Code::Unavailable);
    }

    #[test]
    fn a_stream_declared_wrong_fails_mounting() {
        let feed: Arc<dyn EventFeed> = Arc::new(MemoryFeed::new());
        let error = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(messages(contract()))
            .mount(
                "notes",
                GrpcRoutes::service("notes.v1.Notes")
                    .events("WatchEvents", EventStream::of(["note.updated"]).feed(feed)),
            )
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("`WatchEvents`"), "{error}");
        assert!(error.contains("needs a target"), "{error}");

        // Without the messages in the contract, as for any method.
        let error = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(contract())
            .mount("notes", event_streams(&MemoryFeed::new()))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("`Subscribe`"), "{error}");
    }

    #[test]
    fn the_rendered_contract_holds_the_methods_and_the_messages() {
        let adapter = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(messages(contract()))
            .mount("notes", event_streams(&MemoryFeed::new()))
            .unwrap();
        let proto = adapter.contracts()[0].render();
        for expected in [
            "rpc WatchEvents(Subscribe) returns (stream StreamEvent);",
            "rpc WatchAll(Subscribe) returns (stream StreamEvent);",
            "message Subscribe {",
            "message Event {",
            "message Reset {",
        ] {
            assert!(proto.contains(expected), "{expected}\n{proto}");
        }
    }

    // --- live resources ---------------------------------------------------------------

    #[derive(Clone, Serialize, Deserialize)]
    struct Note {
        id: String,
        title: String,
        scope: ScopeId,
    }

    impl Aggregate for Note {
        type Id = String;
        const KIND: &'static str = "note";

        fn id(&self) -> String {
            self.id.clone()
        }

        fn scopes(&self) -> Vec<ScopeId> {
            vec![self.scope.clone()]
        }
    }

    /// What the opening read does besides reading, on its second call.
    #[derive(Clone, Copy, PartialEq)]
    enum Meanwhile {
        Nothing,
        /// A writer's change lands just before the second read: the read and the feed
        /// both have it.
        ChangeBeforeReading,
        /// A writer's change lands right after the second read: only the feed has it.
        ChangeAfterReading,
    }

    struct Live {
        router: GrpcRouter,
        notes: Arc<Memory<Note>>,
        events: Arc<Events>,
        feed: MemoryFeed,
        meanwhile: Arc<Mutex<Meanwhile>>,
        _stop: watch::Sender<bool>,
    }

    async fn retitle(notes: &Memory<Note>, events: &Events, title: &str) -> Version {
        let title = title.to_string();
        notes
            .change(&"n-1".to_string(), move |note| {
                note.title = title;
                Ok(())
            })
            .raising(events, &Context::new())
            .announcing_changes()
            .await
            .unwrap()
            .aggregate
            .version()
    }

    async fn serve_live() -> Live {
        let notes = Arc::new(Memory::<Note>::new());
        for (id, scope) in [("n-1", "acme"), ("n-2", "globex")] {
            notes
                .insert(Note {
                    id: id.into(),
                    title: "first".into(),
                    scope: ScopeId::new(scope).unwrap(),
                })
                .await
                .unwrap();
        }
        let feed = MemoryFeed::new();
        let events = Arc::new(Events::new(Arc::new(feed.clone())));
        let meanwhile = Arc::new(Mutex::new(Meanwhile::Nothing));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (store, publish, when) = (notes.clone(), events.clone(), meanwhile.clone());
        let live = LiveResource::<Note>::of("id", move |id: String, _cx: Context| {
            let (notes, events, when, reads) =
                (store.clone(), publish.clone(), when.clone(), reads.clone());
            async move {
                let second = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 2 == 1;
                if second && *when.lock().unwrap() == Meanwhile::ChangeBeforeReading {
                    retitle(&notes, &events, "meanwhile").await;
                }
                let note = notes.load(&id).await?;
                if second && *when.lock().unwrap() == Meanwhile::ChangeAfterReading {
                    retitle(&notes, &events, "meanwhile").await;
                }
                Ok((
                    note.version(),
                    Resource::new("Note", note.id())
                        .within(Resource::new("Scope", note.scope.as_str())),
                ))
            }
        })
        .feed(Arc::new(feed.clone()));
        let adapter = GrpcAdapter::new("my-notes")
            .unwrap()
            .contract(messages(contract()))
            .mount(
                "notes",
                GrpcRoutes::service("notes.v1.Notes").live("Watch", live),
            )
            .unwrap();
        let server = serve(gated(adapter, Arc::default()));
        Live {
            router: server.router,
            notes,
            events,
            feed,
            meanwhile,
            _stop: server._stop,
        }
    }

    async fn watch_note(live: &Live, id: &str, since: u64) -> Result<Streaming<Change>, Status> {
        let request = as_user(
            WatchRequest {
                id: id.into(),
                since,
            },
            "ada",
        );
        open(&live.router, "/notes.v1.Notes/Watch", request).await
    }

    async fn next_change(stream: &mut Streaming<Change>) -> change::Kind {
        next(stream).await.unwrap().unwrap().kind.unwrap()
    }

    fn patched(kind: &change::Kind) -> (u64, serde_json::Value) {
        match kind {
            change::Kind::Patch(Patch {
                version,
                operations,
            }) => (
                *version,
                serde_json::Value::Array(operations.iter().map(to_json).collect()),
            ),
            other => panic!("not a patch: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_up_to_date_client_gets_patches_only() {
        let live = serve_live().await;
        let mut stream = watch_note(&live, "n-1", 1).await.unwrap();
        retitle(&live.notes, &live.events, "second").await;
        let (version, operations) = patched(&next_change(&mut stream).await);
        assert_eq!(version, 2);
        assert_eq!(
            operations,
            json!([{ "op": "replace", "path": "/title", "value": "second" }])
        );
    }

    #[tokio::test]
    async fn a_client_behind_or_silent_resets_to_the_current_version() {
        let live = serve_live().await;
        retitle(&live.notes, &live.events, "second").await;
        for since in [1, 0] {
            let mut stream = watch_note(&live, "n-1", since).await.unwrap();
            assert_eq!(
                next_change(&mut stream).await,
                change::Kind::Reset(Reset { version: 2 })
            );
        }
    }

    #[tokio::test]
    async fn a_missing_patch_resets_and_a_late_one_is_dropped() {
        let live = serve_live().await;
        let mut stream = watch_note(&live, "n-1", 1).await.unwrap();
        let updated = |version: u64| {
            EventEnvelope::new(
                "note.updated",
                serde_json::to_vec(&json!({
                    "id": "n-1",
                    "version": version,
                    "changes": [{ "op": "replace", "path": "/title", "value": format!("v{version}") }],
                }))
                .unwrap(),
            )
            .with_resource(Some("n-1".to_string()))
            .with_scopes([ScopeId::new("acme").unwrap()])
        };
        live.feed.publish(&updated(3));
        assert_eq!(
            next_change(&mut stream).await,
            change::Kind::Reset(Reset { version: 3 })
        );
        live.feed.publish(&updated(2));
        live.feed.publish(&updated(4));
        assert_eq!(patched(&next_change(&mut stream).await).0, 4);
    }

    #[tokio::test]
    async fn a_change_between_subscribing_and_reading_arrives_once() {
        let live = serve_live().await;
        *live.meanwhile.lock().unwrap() = Meanwhile::ChangeAfterReading;
        let mut stream = watch_note(&live, "n-1", 1).await.unwrap();
        // The second read saw version 1, and the change to 2 is in the feed only.
        let (version, _) = patched(&next_change(&mut stream).await);
        assert_eq!(version, 2);
        quiet(&mut stream).await;
    }

    #[tokio::test]
    async fn a_change_the_second_read_saw_is_not_sent_again() {
        let live = serve_live().await;
        *live.meanwhile.lock().unwrap() = Meanwhile::ChangeBeforeReading;
        let mut stream = watch_note(&live, "n-1", 1).await.unwrap();
        // The read saw version 2: the client at 1 re-reads, and 2's patch is dropped.
        assert_eq!(
            next_change(&mut stream).await,
            change::Kind::Reset(Reset { version: 2 })
        );
        *live.meanwhile.lock().unwrap() = Meanwhile::Nothing;
        retitle(&live.notes, &live.events, "third").await;
        assert_eq!(patched(&next_change(&mut stream).await).0, 3);
    }

    #[tokio::test]
    async fn a_live_resource_is_opened_like_an_event_stream() {
        let live = serve_live().await;
        for (id, code) in [
            ("", Code::InvalidArgument),
            ("missing", Code::NotFound),
            ("n-2", Code::PermissionDenied),
        ] {
            let status = watch_note(&live, id, 0).await.unwrap_err();
            assert_eq!(status.code(), code, "{id}: {status:?}");
        }
    }
}
