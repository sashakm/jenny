//! The runtime every stream shares, whatever carries it (ADR-022, decisions 6, 7, 8 and
//! 10): the [`subscribe` check](authorize_subscription), the open-stream
//! [limits](StreamLimits), the [credential's expiry](until_expiry), the stop signal and
//! heartbeat of a [`StreamRuntime`], the declaration of an [`EventStream`], and its
//! [metrics](StreamMetrics).
//!
//! No web crate in here: `jenny-rest` serves an [`EventStream`] as Server-Sent Events and
//! over WebSocket, where the limits count both together, and a [`LiveResource`] as
//! Server-Sent Events (`Routes::changes`, whose read runs again after step 4 for the
//! version it starts from); `jenny-grpc` serves both as server-streaming methods
//! (`GrpcRoutes::events`, `GrpcRoutes::live`) with the same pieces, without depending on
//! it, and gives every other server stream of a service the limits and the expiry.
//!
//! ### Opening a stream
//!
//! In this order, each step refusing before the next:
//!
//! 1. the gate on the route or method (ADR-011, ADR-021), as for any request;
//! 2. [`authorize_subscription`]: a Cedar check on action [`SUBSCRIBE`] about the
//!    resource, the `Scope` or the adapter the stream names. A route grant does not cover
//!    it, so a policy must grant it on purpose;
//! 3. [`StreamLimits::acquire`]: a [`StreamSlot`] for the stream's lifetime;
//! 4. [`EventFeed::subscribe`] for the kinds the stream declares, and nothing a client
//!    sends.
//!
//! The stream then ends when the client goes away, when the feed ends it
//! ([`FeedItem::Lagged`], [`FeedItem::ScopesStale`]), at the credential's expiry
//! ([`until_expiry`]), and when the listeners close at shutdown
//! ([`StreamRuntime::stopped`]).
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::outbound::Resource;
//! use jenny_core::streams::EventStream;
//!
//! let notes = EventStream::of(["note.updated", "note.archived"])
//!     .for_resource("id", |id: String, _cx| async move {
//!         // Usually the use case's read, so it is authorized and a missing note is 404.
//!         Ok(Resource::new("Note", id).within(Resource::new("Scope", "acme")))
//!     })
//!     .feed(Arc::new(MemoryFeed::new()));
//! assert!(notes.validate().is_ok());
//! ```
//!
//! ### The `subscribe` action in a Cedar schema
//!
//! Without a schema, nothing needs declaring. With one, [`subscribe_schema_fragment`] is
//! what `jenny-server` merges into it when the service streams events: action
//! `subscribe` for `User`, `System` and `Certificate` on `Scope` and `Adapter`, so the
//! service's schema must declare `Scope`, `System` and `Certificate`, as the reference
//! `docs/data/cedar/http.cedarschema`
//! does (`entity Scope in [Scope];`), and only once: Cedar refuses a second
//! declaration. Cedar declares an action's `appliesTo` once, so a service whose
//! resource streams name kinds of its own (a loader's `Resource::new("Note", …)`) lists
//! them for the same declaration ([`subscribe_schema_fragment_for`], or
//! `JennyServer::stream_resource_kinds`) rather than declaring `subscribe` itself.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::Utc;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::domain::scope::{Member, SCOPE_KIND};
use crate::domain::{DomainError, DomainResult, Principal, ScopeId, Urn};
use crate::metrics::{Counter, UpDownCounter, framework};
use crate::port::outbound::{AccessRequest, Resource};
use crate::port::{Context, EventFeed, FeedFilter, FeedItem, FeedRequest};

mod live;
pub use live::{LiveResource, LiveUpdate, LiveVersions, VersionedReader};

/// The Cedar action opening a stream asks about. No route grant covers it.
pub const SUBSCRIBE: &str = "subscribe";

/// The Cedar entity type of an adapter, as the REST gate names it:
/// `Adapter::"urn:<adapter>"`.
pub const ADAPTER_KIND: &str = "Adapter";

/// What a stream is about, as [`authorize_subscription`] asks Cedar.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SubscriptionTarget {
    /// One resource, as the stream's loader built it, with its parents (the scopes it is
    /// in): only the service knows them.
    Resource(Resource),
    /// A scope and the scopes below it: `Scope::"<id>"`.
    Scope(ScopeId),
    /// Every tenant, for a stream declared unscoped: `Adapter::"urn:<adapter>"`, from the
    /// URN's root.
    Unscoped(Urn),
}

impl SubscriptionTarget {
    /// The Cedar resource asked about.
    pub fn resource(&self) -> Resource {
        match self {
            Self::Resource(resource) => resource.clone(),
            Self::Scope(scope) => Resource::new(SCOPE_KIND, scope),
            Self::Unscoped(urn) => Resource::new(ADAPTER_KIND, format!("urn:{}", urn.name())),
        }
    }
}

/// Whether `cx`'s principal may open a stream on `target`: action [`SUBSCRIBE`],
/// asked of [`Context::authorizer`] (ADR-022, decision 6).
///
/// [`Unauthenticated`](DomainError::Unauthenticated) without a principal,
/// [`Forbidden`](DomainError::Forbidden) when the policies deny it or when the context
/// has no authorizer, and [`Unavailable`](DomainError::Unavailable) (with its
/// `retry_after`) when the authorizer cannot decide now: no stream opens without a yes.
pub async fn authorize_subscription(cx: &Context, target: SubscriptionTarget) -> DomainResult<()> {
    let principal = cx.require_principal()?;
    let Some(authorizer) = cx.authorizer() else {
        return Err(DomainError::forbidden(
            "no authorizer is attached to this request, so no stream may open",
        ));
    };
    let request = AccessRequest::new(SUBSCRIBE, target.resource());
    Ok(authorizer.authorize(principal, &request).await?)
}

/// The Cedar declaration of action [`SUBSCRIBE`], for `User`, `System` and `Certificate`
/// (a caller that authenticated with a client certificate) on `Scope` and `Adapter`:
/// what `jenny-server` merges into the service's schema when it streams events (see the
/// [module documentation](self)). The service's schema declares the three.
///
/// ```
/// assert_eq!(
///     jenny_core::streams::subscribe_schema_fragment(),
///     "action \"subscribe\"\n  appliesTo { principal: [User, System, Certificate], resource: [Scope, Adapter] };\n",
/// );
/// ```
pub fn subscribe_schema_fragment() -> String {
    subscribe_schema_fragment_for(std::iter::empty::<&str>())
}

/// [`subscribe_schema_fragment`], with the resource types a service's resource streams
/// ask about (its loaders' `Resource` kinds, such as `Note`) beside `Scope` and
/// `Adapter`. Each kind is listed once; the schema must declare it.
///
/// ```
/// assert_eq!(
///     jenny_core::streams::subscribe_schema_fragment_for(["Note", "Scope"]),
///     "action \"subscribe\"\n  appliesTo { principal: [User, System, Certificate], resource: [Scope, Adapter, Note] };\n",
/// );
/// ```
pub fn subscribe_schema_fragment_for(kinds: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut resources = vec![SCOPE_KIND.to_string(), ADAPTER_KIND.to_string()];
    for kind in kinds {
        let kind = kind.as_ref().trim();
        if !kind.is_empty() && !resources.iter().any(|known| known == kind) {
            resources.push(kind.to_string());
        }
    }
    format!(
        "action \"{SUBSCRIBE}\"\n  appliesTo {{ principal: [User, System, Certificate], resource: [{}] }};\n",
        resources.join(", ")
    )
}

/// How many streams may be open at once: on this instance, and for one principal on it
/// (`server.streams.max_per_instance` and `max_per_principal`). Shared by every
/// protocol: cloning shares the counts.
#[derive(Clone)]
pub struct StreamLimits {
    inner: Arc<Limits>,
}

struct Limits {
    per_instance: usize,
    per_principal: usize,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    total: usize,
    by_principal: HashMap<String, usize>,
}

impl StreamLimits {
    /// `server.streams.max_per_instance`'s default.
    pub const DEFAULT_PER_INSTANCE: usize = 1000;
    /// `server.streams.max_per_principal`'s default.
    pub const DEFAULT_PER_PRINCIPAL: usize = 10;

    /// At most `per_instance` streams open on this instance, and `per_principal` for
    /// any one principal.
    pub fn new(per_instance: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(Limits {
                per_instance,
                per_principal,
                open: Mutex::new(Open::default()),
            }),
        }
    }

    /// A slot for one more stream of `principal`'s, held until the [`StreamSlot`] is
    /// dropped, or [`LimitReached`] when either limit is.
    pub fn acquire(&self, principal: &Principal) -> Result<StreamSlot, LimitReached> {
        // The kind is part of the key, so a user can never use up a system principal's.
        let key = slot_key(principal);
        let mut open = self.inner.lock();
        if open.total >= self.inner.per_instance {
            return Err(LimitReached::Instance {
                limit: self.inner.per_instance,
            });
        }
        // Checked before an entry is made, so a refused principal leaves none behind.
        if open.by_principal.get(&key).copied().unwrap_or_default() >= self.inner.per_principal {
            return Err(LimitReached::Principal {
                limit: self.inner.per_principal,
            });
        }
        *open.by_principal.entry(key.clone()).or_default() += 1;
        open.total += 1;
        Ok(StreamSlot {
            limits: self.inner.clone(),
            principal: Some(key),
        })
    }

    /// A slot for a stream no principal opened (a gRPC method served without
    /// authentication): counted against the instance's limit only, since there is no
    /// one to count it for.
    pub fn acquire_anonymous(&self) -> Result<StreamSlot, LimitReached> {
        let mut open = self.inner.lock();
        if open.total >= self.inner.per_instance {
            return Err(LimitReached::Instance {
                limit: self.inner.per_instance,
            });
        }
        open.total += 1;
        Ok(StreamSlot {
            limits: self.inner.clone(),
            principal: None,
        })
    }

    /// The streams open now.
    pub fn open(&self) -> usize {
        self.inner.lock().total
    }

    /// The streams `principal` has open now.
    pub fn open_for(&self, principal: &Principal) -> usize {
        self.inner
            .lock()
            .by_principal
            .get(&slot_key(principal))
            .copied()
            .unwrap_or_default()
    }

    pub fn per_instance(&self) -> usize {
        self.inner.per_instance
    }

    pub fn per_principal(&self) -> usize {
        self.inner.per_principal
    }
}

/// The principal's kind and id, as its scope membership is keyed ([`Member::of`]): a user
/// whose id reads like a system principal's is still another principal, and a client
/// certificate is never the user of its id (ADR-023 Decisions 5).
fn slot_key(principal: &Principal) -> String {
    Member::of(principal).to_string()
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self::new(Self::DEFAULT_PER_INSTANCE, Self::DEFAULT_PER_PRINCIPAL)
    }
}

impl fmt::Debug for StreamLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamLimits")
            .field("per_instance", &self.inner.per_instance)
            .field("per_principal", &self.inner.per_principal)
            .field("open", &self.open())
            .finish()
    }
}

impl Limits {
    fn lock(&self) -> std::sync::MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One open stream's place within the [`StreamLimits`]: dropping it frees the place.
pub struct StreamSlot {
    limits: Arc<Limits>,
    /// `None` for an [anonymous](StreamLimits::acquire_anonymous) one.
    principal: Option<String>,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut open = self.limits.lock();
        open.total = open.total.saturating_sub(1);
        if let Some(principal) = &self.principal
            && let Some(mine) = open.by_principal.get_mut(principal)
        {
            *mine = mine.saturating_sub(1);
            if *mine == 0 {
                open.by_principal.remove(principal);
            }
        }
    }
}

impl fmt::Debug for StreamSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamSlot")
            .field("principal", &self.principal)
            .finish()
    }
}

/// No stream may open: a limit of [`StreamLimits`] is reached. `429` over HTTP,
/// `RESOURCE_EXHAUSTED` over gRPC.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitReached {
    #[error("this instance has {limit} streams open, its limit")]
    Instance { limit: usize },
    #[error("this principal has {limit} streams open, its limit")]
    Principal { limit: usize },
}

/// Resolves at `cx`'s [credential expiry](Context::credential_expiry), at once when it
/// has passed, and never for a credential that does not expire. A stream ends there
/// (ADR-022, decision 7); the client reconnects with a fresh credential.
pub fn until_expiry(cx: &Context) -> impl Future<Output = ()> + Send + 'static {
    let at = cx.credential_expiry();
    async move {
        match at {
            None => std::future::pending().await,
            Some(at) => {
                let left = (at - Utc::now()).to_std().unwrap_or(Duration::ZERO);
                tokio::time::sleep(left).await;
            }
        }
    }
}

/// What every stream on a server shares: the [`StreamLimits`], the heartbeat interval
/// (`server.streams.heartbeat_seconds`) and the stop signal that ends streams when the
/// listeners close. `jenny-server` builds one from `server.streams` and puts it into
/// every API request's extensions, where `jenny-rest`'s events and socket routes read it; without
/// one they use [`StreamRuntime::shared_default`].
#[derive(Clone, Debug)]
pub struct StreamRuntime {
    limits: StreamLimits,
    heartbeat: Duration,
    stop: CancellationToken,
}

impl StreamRuntime {
    /// `server.streams.heartbeat_seconds`'s default.
    pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

    /// A runtime that never stops by itself: [`stop`](Self::stop) ends its streams.
    pub fn new(limits: StreamLimits, heartbeat: Duration) -> Self {
        Self {
            limits,
            heartbeat,
            stop: CancellationToken::new(),
        }
    }

    /// The one default runtime of this process, for adapters without a server's: its
    /// limits are shared by every stream that uses it.
    pub fn shared_default() -> Self {
        static DEFAULT: LazyLock<StreamRuntime> = LazyLock::new(StreamRuntime::default);
        DEFAULT.clone()
    }

    pub fn limits(&self) -> &StreamLimits {
        &self.limits
    }

    /// How often an idle stream sends a heartbeat.
    pub fn heartbeat(&self) -> Duration {
        self.heartbeat
    }

    /// End every stream of this runtime, now and from now on.
    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// Resolves once [`stop`](Self::stop) is called.
    pub fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        self.stop.clone().cancelled_owned()
    }
}

impl Default for StreamRuntime {
    fn default() -> Self {
        Self::new(StreamLimits::default(), Self::DEFAULT_HEARTBEAT)
    }
}

/// Builds the Cedar resource of a resource stream from the id its request names: see
/// [`EventStream::for_resource`].
pub type ResourceLoader = Arc<
    dyn Fn(String, Context) -> Pin<Box<dyn Future<Output = DomainResult<Resource>> + Send>>
        + Send
        + Sync,
>;

/// What a stream is about, as declared. See [`EventStream`].
#[derive(Clone)]
#[non_exhaustive]
pub enum StreamTarget {
    /// One resource, whose id is the request's `param` (the route's path parameter; over
    /// gRPC, the `resource` field of the request message).
    Resource {
        param: String,
        loader: ResourceLoader,
    },
    /// A scope the request names (`?scope=` on the route, the `scope` field over gRPC),
    /// and the scopes below it.
    Scope,
    /// Every event of the declared kinds, in every tenant.
    Unscoped,
}

impl fmt::Debug for StreamTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resource { param, .. } => f
                .debug_struct("Resource")
                .field("param", param)
                .finish_non_exhaustive(),
            Self::Scope => f.write_str("Scope"),
            Self::Unscoped => f.write_str("Unscoped"),
        }
    }
}

/// An event stream as a service declares it: an explicit list of event kinds, exactly
/// one target, and the feed to follow. No protocol in it: `jenny-rest` serves it as SSE
/// (`Routes::events`) and over WebSocket (`Routes::socket`), and `jenny-grpc` as a
/// server-streaming method (`GrpcRoutes::events`).
///
/// Only the kinds declared here ever reach [`EventFeed::subscribe`]; nothing a client
/// sends adds or names one. With a NATS source each distinct name is a subscription kept
/// for the life of the process, so client-chosen names would open unbounded ones.
///
/// Mistakes are reported by [`validate`](Self::validate), which the adapters call while
/// wiring: no kinds, a blank kind, no target or more than one, no feed.
#[derive(Clone)]
pub struct EventStream {
    events: Vec<String>,
    target: Option<StreamTarget>,
    targets: usize,
    feed: Option<Arc<dyn EventFeed>>,
}

impl EventStream {
    /// A stream of these event kinds, such as `["note.updated", "note.archived"]`.
    pub fn of(events: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            events: events.into_iter().map(Into::into).collect(),
            target: None,
            targets: 0,
            feed: None,
        }
    }

    /// The events about one resource, whose id is the request's `param`.
    ///
    /// `loader` builds the Cedar [`Resource`] [`authorize_subscription`] asks about, with
    /// its parents (the scopes it is in), from that id and the request's [`Context`]:
    /// usually through the use case's read, so reading is authorized too, and a
    /// [`NotFound`](DomainError::NotFound) answers `404`. The stream then follows the
    /// events whose [`resource`](crate::domain::DomainEvent::resource) is the loaded
    /// resource's [`id`](Resource::id), so build it with the id the events carry.
    pub fn for_resource<F, Fut>(mut self, param: impl Into<String>, loader: F) -> Self
    where
        F: Fn(String, Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = DomainResult<Resource>> + Send + 'static,
    {
        let loader: ResourceLoader = Arc::new(move |id, cx| Box::pin(loader(id, cx)));
        self.set_target(StreamTarget::Resource {
            param: param.into(),
            loader,
        });
        self
    }

    /// The events within the scope the request names, and the scopes below it.
    pub fn within_scope(mut self) -> Self {
        self.set_target(StreamTarget::Scope);
        self
    }

    /// Every event of the declared kinds, in every tenant: asks Cedar about the adapter.
    pub fn unscoped(mut self) -> Self {
        self.set_target(StreamTarget::Unscoped);
        self
    }

    /// Where the events come from: `JennyServer::feed()`, or a `MemoryFeed` in tests.
    pub fn feed(mut self, feed: Arc<dyn EventFeed>) -> Self {
        self.feed = Some(feed);
        self
    }

    fn set_target(&mut self, target: StreamTarget) {
        self.targets += 1;
        self.target = Some(target);
    }

    /// [`Invalid`](DomainError::Invalid) for a stream that cannot be served: no kinds or
    /// a blank one, no target or more than one, or no feed.
    pub fn validate(&self) -> DomainResult<()> {
        FeedRequest::new(self.events.iter().cloned(), FeedFilter::Unfiltered)?;
        match self.targets {
            0 => {
                return Err(DomainError::invalid(
                    "an event stream needs a target: for_resource, within_scope or unscoped",
                ));
            }
            1 => {}
            _ => {
                return Err(DomainError::invalid(
                    "an event stream takes exactly one of for_resource, within_scope and unscoped",
                ));
            }
        }
        if self.feed.is_none() {
            return Err(DomainError::invalid(
                "an event stream needs a feed: .feed(server.feed()?)",
            ));
        }
        Ok(())
    }

    /// The declared kinds.
    pub fn events(&self) -> &[String] {
        &self.events
    }

    pub fn target(&self) -> Option<&StreamTarget> {
        self.target.as_ref()
    }

    /// Subscribe to the declared kinds under `filter`. Only after the stream was
    /// [authorized](authorize_subscription) and given a [`StreamSlot`].
    pub async fn subscribe(
        &self,
        filter: FeedFilter,
        cx: &Context,
    ) -> DomainResult<crate::port::Feed> {
        let feed = self
            .feed
            .as_ref()
            .ok_or_else(|| DomainError::internal("an event stream without a feed"))?;
        let request = FeedRequest::new(self.events.iter().cloned(), filter)?;
        feed.subscribe(request, cx).await
    }
}

impl fmt::Debug for EventStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventStream")
            .field("events", &self.events)
            .field("target", &self.target)
            .field("feed", &self.feed.is_some())
            .finish()
    }
}

/// Why a stream was refused before it opened: `jenny.streams.refused`'s `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// A [`StreamLimits`] limit.
    Limit,
    /// [`authorize_subscription`] said no.
    Forbidden,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Forbidden => "forbidden",
        }
    }
}

/// Why an open stream was ended by the server: `jenny.streams.dropped`'s `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dropped {
    /// The feed's queue filled ([`FeedItem::Lagged`]).
    Lagged,
    /// The scope ancestry went stale ([`FeedItem::ScopesStale`]).
    ScopesStale,
    /// The credential expired ([`until_expiry`]).
    Expired,
}

impl Dropped {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lagged => "lagged",
            Self::ScopesStale => "scopes_stale",
            Self::Expired => "expired",
        }
    }

    /// The reason a feed's last item gives, if it is one.
    pub fn of(item: &FeedItem) -> Option<Self> {
        match item {
            FeedItem::Lagged => Some(Self::Lagged),
            FeedItem::ScopesStale => Some(Self::ScopesStale),
            _ => None,
        }
    }
}

static OPEN: LazyLock<UpDownCounter> = LazyLock::new(|| {
    framework::up_down_counter("jenny.streams.open", "{stream}")
        .description("Streams open now")
        .build()
});
static OPENED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.streams.opened", "{stream}")
        .description("Streams opened")
        .build()
});
static REFUSED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.streams.refused", "{stream}")
        .description("Streams refused before they opened, by reason")
        .build()
});
static EVENTS: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.streams.events", "{event}")
        .description("Events sent on streams")
        .build()
});
static MESSAGES: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.streams.messages", "{message}")
        .description("Messages received from clients on streams that take them")
        .build()
});
static DROPPED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.streams.dropped", "{stream}")
        .description("Streams the server ended, by reason")
        .build()
});

/// The stream metrics of one route or method (ADR-026): `jenny.streams.open`,
/// `opened`, `refused`, `events`, `messages` and `dropped`, each with
/// `jenny.stream.protocol` and `jenny.stream.route`, both from bounded sets (a protocol
/// name in code, a route template).
#[derive(Clone, Debug)]
pub struct StreamMetrics {
    protocol: &'static str,
    route: String,
}

/// Counts a stream as open until dropped: see [`StreamMetrics::opened`].
#[derive(Debug)]
pub struct OpenStream {
    metrics: StreamMetrics,
}

impl StreamMetrics {
    /// `protocol` such as `sse`; `route` the route template or the method's path, never
    /// a concrete path.
    pub fn new(protocol: &'static str, route: impl Into<String>) -> Self {
        Self {
            protocol,
            route: route.into(),
        }
    }

    fn attributes(&self) -> [(&'static str, String); 2] {
        [
            ("jenny.stream.protocol", self.protocol.to_string()),
            ("jenny.stream.route", self.route.clone()),
        ]
    }

    /// A stream opened: counted, and open until the guard is dropped.
    pub fn opened(&self) -> OpenStream {
        let attributes = self.attributes();
        OPENED.add(1, &attributes);
        OPEN.add(1, &attributes);
        OpenStream {
            metrics: self.clone(),
        }
    }

    pub fn refused(&self, reason: Refusal) {
        let [protocol, route] = self.attributes();
        REFUSED.add(
            1,
            &[protocol, route, ("reason", reason.as_str().to_string())],
        );
    }

    /// An event was sent.
    pub fn event(&self) {
        EVENTS.add(1, &self.attributes());
    }

    /// A message was received from the client: a WebSocket text frame. Pings, pongs,
    /// close frames and the binary frames that close a `jenny.json` socket are not
    /// counted.
    pub fn message(&self) {
        MESSAGES.add(1, &self.attributes());
    }

    pub fn dropped(&self, reason: Dropped) {
        let [protocol, route] = self.attributes();
        DROPPED.add(
            1,
            &[protocol, route, ("reason", reason.as_str().to_string())],
        );
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        OPEN.add(-1, &self.metrics.attributes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AuthorizationError, CredentialDescriptor, CredentialKind};
    use crate::port::outbound::Authorizer;

    fn user(id: &str) -> Principal {
        Principal::builder(id).build()
    }

    #[test]
    fn limits_count_per_instance_and_per_principal_and_free_on_drop() {
        let limits = StreamLimits::new(3, 2);
        let ada = user("ada");
        let first = limits.acquire(&ada).unwrap();
        let _second = limits.acquire(&ada).unwrap();
        assert_eq!(
            limits.acquire(&ada).unwrap_err(),
            LimitReached::Principal { limit: 2 }
        );
        let _grace = limits.acquire(&user("grace")).unwrap();
        assert_eq!(
            limits.acquire(&user("linus")).unwrap_err(),
            LimitReached::Instance { limit: 3 }
        );
        assert_eq!((limits.open(), limits.open_for(&ada)), (3, 2));

        drop(first);
        assert_eq!((limits.open(), limits.open_for(&ada)), (2, 1));
        let _again = limits.acquire(&ada).unwrap();
    }

    #[test]
    fn an_anonymous_slot_counts_against_the_instance_only() {
        let limits = StreamLimits::new(2, 1);
        let first = limits.acquire_anonymous().unwrap();
        let _second = limits.acquire_anonymous().unwrap();
        assert_eq!(
            limits.acquire_anonymous().unwrap_err(),
            LimitReached::Instance { limit: 2 }
        );
        assert_eq!(
            limits.acquire(&user("ada")).unwrap_err(),
            LimitReached::Instance { limit: 2 }
        );
        drop(first);
        let _ada = limits.acquire(&user("ada")).unwrap();
        assert_eq!((limits.open(), limits.open_for(&user("ada"))), (2, 1));
    }

    #[test]
    fn a_system_principal_has_slots_of_its_own() {
        let limits = StreamLimits::new(10, 1);
        let _user = limits.acquire(&user("System[svc/tasks]")).unwrap();
        let _system = limits.acquire(&Principal::system("svc", "tasks")).unwrap();
    }

    #[test]
    fn a_certificate_has_slots_apart_from_the_user_of_its_id() {
        let limits = StreamLimits::new(10, 1);
        let certificate = Principal::builder("admin")
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        let _certificate = limits.acquire(&certificate).unwrap();
        // The user admin still has its slot, and the certificate has used its own.
        let _user = limits.acquire(&user("admin")).unwrap();
        assert_eq!(
            limits.acquire(&certificate).unwrap_err(),
            LimitReached::Principal { limit: 1 }
        );
        assert_eq!(limits.open_for(&certificate), 1);
        assert_eq!(limits.open_for(&user("admin")), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_resolves_at_the_credentials_and_never_without_one() {
        let at = Utc::now() + chrono::Duration::seconds(30);
        let key = CredentialDescriptor::new(CredentialKind::SignedKey).with_expires_at(at);
        let cx = Context::new().with_principal(user("ada").with_credential(key));
        let started = tokio::time::Instant::now();
        until_expiry(&cx).await;
        assert!(started.elapsed() >= Duration::from_secs(29));

        let forever = until_expiry(&Context::new().with_principal(user("ada")));
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), forever)
                .await
                .is_err()
        );
    }

    struct Grants(Vec<(&'static str, &'static str)>);

    #[async_trait::async_trait]
    impl Authorizer for Grants {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            let resource = request.resource();
            let granted = self.0.iter().any(|(action, uid)| {
                *action == request.action()
                    && (format!("{}::{}", resource.kind(), resource.id()) == *uid
                        || resource
                            .parents()
                            .iter()
                            .any(|p| format!("{}::{}", p.kind(), p.id()) == *uid))
            });
            if granted {
                Ok(())
            } else {
                Err(AuthorizationError::denied("denied"))
            }
        }
    }

    fn cx(grants: Vec<(&'static str, &'static str)>) -> Context {
        Context::new()
            .with_principal(user("ada"))
            .with_authorizer(Arc::new(Grants(grants)))
    }

    #[tokio::test]
    async fn a_subscription_asks_subscribe_about_its_target() {
        let acme = ScopeId::new("acme").unwrap();
        let other = ScopeId::new("other").unwrap();
        let cx = cx(vec![
            ("subscribe", "Scope::acme"),
            ("subscribe", "Adapter::urn:my-notes"),
            ("GET", "Scope::other"),
        ]);
        authorize_subscription(&cx, SubscriptionTarget::Scope(acme.clone()))
            .await
            .unwrap();
        // A grant of another action is not one of `subscribe`.
        assert!(matches!(
            authorize_subscription(&cx, SubscriptionTarget::Scope(other)).await,
            Err(DomainError::Forbidden { .. })
        ));
        // The resource's parents decide.
        let note = Resource::new("Note", "n-1").within(Resource::new("Scope", "acme"));
        authorize_subscription(&cx, SubscriptionTarget::Resource(note))
            .await
            .unwrap();
        let elsewhere = Resource::new("Note", "n-2").within(Resource::new("Scope", "other"));
        assert!(
            authorize_subscription(&cx, SubscriptionTarget::Resource(elsewhere))
                .await
                .is_err()
        );
        let urn = Urn::root("my-notes").unwrap().child("notes").unwrap();
        authorize_subscription(&cx, SubscriptionTarget::Unscoped(urn))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn without_an_authorizer_or_a_principal_nothing_opens() {
        let target = || SubscriptionTarget::Scope(ScopeId::new("acme").unwrap());
        let anonymous = Context::new().with_authorizer(Arc::new(Grants(vec![])));
        assert!(matches!(
            authorize_subscription(&anonymous, target()).await,
            Err(DomainError::Unauthenticated { .. })
        ));
        let unchecked = Context::new().with_principal(user("ada"));
        assert!(matches!(
            authorize_subscription(&unchecked, target()).await,
            Err(DomainError::Forbidden { .. })
        ));
    }

    #[test]
    fn a_stream_is_validated_while_wiring() {
        let feed: Arc<dyn EventFeed> = Arc::new(crate::memory::MemoryFeed::new());
        let none: [&str; 0] = [];
        for (stream, expected) in [
            (
                EventStream::of(none).unscoped().feed(feed.clone()),
                "events it follows",
            ),
            (
                EventStream::of(["a.b", ""]).unscoped().feed(feed.clone()),
                "blank",
            ),
            (
                EventStream::of(["a.b"]).feed(feed.clone()),
                "needs a target",
            ),
            (
                EventStream::of(["a.b"])
                    .unscoped()
                    .within_scope()
                    .feed(feed.clone()),
                "exactly one",
            ),
            (EventStream::of(["a.b"]).within_scope(), "needs a feed"),
        ] {
            let err = stream.validate().unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
        EventStream::of(["a.b"])
            .within_scope()
            .feed(feed)
            .validate()
            .unwrap();
    }

    #[test]
    fn the_schema_fragment_lists_each_kind_once() {
        assert_eq!(
            subscribe_schema_fragment_for(["Note", "Adapter", " ", "Note"]),
            "action \"subscribe\"\n  appliesTo { principal: [User, System, Certificate], resource: \
             [Scope, Adapter, Note] };\n"
        );
    }

    #[test]
    fn the_stream_metrics_carry_the_protocol_the_route_and_a_reason() {
        let recording = crate::testing::metrics::recording();
        let route = "/api/test-stream-metrics/{id}/events";
        let metrics = StreamMetrics::new("sse", route);
        let open = metrics.opened();
        metrics.event();
        metrics.message();
        metrics.refused(Refusal::Limit);
        metrics.refused(Refusal::Forbidden);
        metrics.dropped(Dropped::Lagged);
        metrics.dropped(Dropped::ScopesStale);
        metrics.dropped(Dropped::Expired);
        drop(open);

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
            "jenny.streams.messages",
        ] {
            let points = mine(name);
            assert!(!points.is_empty(), "{name}");
            for point in points {
                assert_eq!(
                    point.keys(),
                    ["jenny.stream.protocol", "jenny.stream.route"]
                );
                assert_eq!(point.attribute("jenny.stream.protocol"), Some("sse"));
            }
        }
        // Opened and closed again.
        let open = mine("jenny.streams.open");
        assert_eq!(open.len(), 2);
        for (name, reasons) in [
            ("jenny.streams.refused", vec!["limit", "forbidden"]),
            (
                "jenny.streams.dropped",
                vec!["lagged", "scopes_stale", "expired"],
            ),
        ] {
            let points = mine(name);
            for point in &points {
                assert_eq!(
                    point.keys(),
                    ["jenny.stream.protocol", "jenny.stream.route", "reason"]
                );
            }
            let seen: Vec<_> = points
                .iter()
                .filter_map(|p| p.attribute("reason"))
                .collect();
            assert_eq!(seen, reasons, "{name}");
        }
    }

    #[tokio::test]
    async fn the_runtime_stops_its_streams() {
        let runtime = StreamRuntime::default();
        let stopped = runtime.stopped();
        assert!(!runtime.is_stopped());
        runtime.clone().stop();
        stopped.await;
        assert!(runtime.is_stopped());
        // A stop seen after the fact still resolves.
        runtime.stopped().await;
    }
}
