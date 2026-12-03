//! Event streams over Server-Sent Events (ADR-022), with the `streams` feature:
//! [`Routes::events`](crate::Routes::events) serves a
//! [`jenny_core::streams::EventStream`].
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::outbound::Resource;
//! use jenny_core::streams::EventStream;
//! use jenny_rest::{RestAdapter, Routes};
//!
//! let feed = Arc::new(MemoryFeed::new()); // in a service, `server.feed()?`
//! let notes: Routes = Routes::new("notes")
//!     .events(
//!         "/notes/{id}/events",
//!         EventStream::of(["note.updated", "note.archived"])
//!             .for_resource("id", |id: String, _cx| async move {
//!                 Ok(Resource::new("Note", id).within(Resource::new("Scope", "acme")))
//!             })
//!             .feed(feed.clone()),
//!     )
//!     .events(
//!         "/notes/events",
//!         EventStream::of(["note.updated"]).within_scope().feed(feed),
//!     );
//! let adapter = RestAdapter::new("my-notes")?.mount(notes)?;
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! ### What a request goes through
//!
//! An events route is a `GET` on its template, so the adapter's layers apply to it like
//! to any route: authentication, then the gate (ADR-011). Then, in the handler:
//!
//! 1. the target: the loader's resource for [`for_resource`](EventStream::for_resource)
//!    (its `NotFound` is `404`), `?scope=<id>` for
//!    [`within_scope`](EventStream::within_scope) (missing or invalid is `400`), or the
//!    adapter for [`unscoped`](EventStream::unscoped);
//! 2. [`authorize_subscription`] on it, `403` problem JSON when refused;
//! 3. the [`StreamLimits`](jenny_core::streams::StreamLimits), `429` problem JSON past
//!    either;
//! 4. [`EventFeed::subscribe`](jenny_core::port::EventFeed::subscribe) for the kinds the
//!    route declares. Nothing in the request (`?events=` or the like) names a kind.
//!
//! ### The stream
//!
//! Each event is an SSE event with `id` (the event id), `event` (its name) and `data`,
//! JSON: `{ "resource", "scopes", "occurred_at", "payload" }`. A request carrying
//! `Last-Event-ID` first gets `event: reset` with no payload (`data: {}`: a browser
//! dispatches no event without data), then new events only: there
//! is no replay, so the client re-reads. An idle stream sends a comment line every
//! `server.streams.heartbeat_seconds` (15 s by default) so proxies keep it.
//!
//! It ends, and the client reconnects, when the feed falls behind
//! ([`FeedItem::Lagged`]) or the scope ancestry goes stale ([`FeedItem::ScopesStale`]),
//! at the credential's expiry ([`until_expiry`]), and when the listeners close at
//! shutdown, after `server.shutdown_delay_seconds`: the drain does not wait for it.
//!
//! The limits, the heartbeat and the stop signal come from the
//! [`StreamRuntime`] `jenny-server` puts into every request's extensions from
//! `server.streams`; without one (a router of your own, a test), from
//! [`StreamRuntime::shared_default`]. jenny adds no request timeout; one added by a
//! service must exempt these routes.
//!
//! With `server.streams.source: bus` (the default), a stream sees only the events of
//! the replica its client is connected to.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::{FromRequestParts, MatchedPath, Query, RawPathParams, Request};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt};
use http::StatusCode;

use jenny_core::domain::{DomainError, ScopeId, Urn};
use jenny_core::port::{Context, Feed, FeedFilter, FeedItem};
use jenny_core::streams::{
    Dropped, EventStream, OpenStream, Refusal, StreamMetrics, StreamRuntime, StreamSlot,
    StreamTarget, SubscriptionTarget, authorize_subscription, until_expiry,
};

use crate::extract::{Ctx, ResourceUrn};
use crate::problem::Problem;

/// `jenny.stream.protocol`'s value for these streams.
const PROTOCOL: &str = "sse";

/// The header a reconnecting browser sends.
pub const LAST_EVENT_ID: &str = "last-event-id";

/// What one events route serves.
pub(crate) struct Served {
    stream: EventStream,
    /// The template as declared, for the metrics when no `MatchedPath` is there.
    path: String,
}

impl Served {
    pub(crate) fn new(stream: EventStream, path: String) -> Arc<Self> {
        Arc::new(Self { stream, path })
    }
}

/// The handler of every events route.
pub(crate) async fn serve(served: Arc<Served>, request: Request) -> Response {
    let (mut parts, _) = request.into_parts();
    let route = parts
        .extensions
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| served.path.clone());
    let metrics = StreamMetrics::new(PROTOCOL, route);
    let runtime = parts
        .extensions
        .get::<StreamRuntime>()
        .cloned()
        .unwrap_or_else(StreamRuntime::shared_default);
    let cx = context(&mut parts).await;

    let Some(target) = served.stream.target() else {
        return Problem::internal("an events route without a target").into_response();
    };
    let (subscription, filter) = match target {
        StreamTarget::Resource { param, loader } => {
            let Some(id) = path_param(&mut parts, param).await else {
                return Problem::internal(format!(
                    "the events route has no path parameter `{param}`"
                ))
                .into_response();
            };
            // The same request id as the context that is authorized below.
            let loading = context(&mut parts).await.with_request_id(cx.request_id());
            let resource = match loader(id, loading).await {
                Ok(resource) => resource,
                Err(e) => return Problem::from(e).into_response(),
            };
            let filter = FeedFilter::Resource(resource.id().to_string());
            (SubscriptionTarget::Resource(resource), filter)
        }
        StreamTarget::Scope => {
            let query = Query::<HashMap<String, String>>::from_request_parts(&mut parts, &())
                .await
                .map(|Query(query)| query)
                .unwrap_or_default();
            let Some(scope) = query.get("scope") else {
                return Problem::invalid("`?scope=<id>` names the scope to stream").into_response();
            };
            let scope = match ScopeId::new(scope.as_str()) {
                Ok(scope) => scope,
                Err(e) => return Problem::from(e).into_response(),
            };
            (
                SubscriptionTarget::Scope(scope.clone()),
                FeedFilter::Scope(scope),
            )
        }
        StreamTarget::Unscoped => {
            let Some(ResourceUrn(urn)) = parts.extensions.get::<ResourceUrn>() else {
                return Problem::internal("an unscoped events route that is not mounted")
                    .into_response();
            };
            let adapter = match Urn::root(urn.name()) {
                Ok(adapter) => adapter,
                Err(e) => return Problem::internal(e.to_string()).into_response(),
            };
            (
                SubscriptionTarget::Unscoped(adapter),
                FeedFilter::Unfiltered,
            )
        }
        _ => return Problem::internal("an events route of an unknown kind").into_response(),
    };

    if let Err(e) = authorize_subscription(&cx, subscription).await {
        // A refusal by the policies; a request without a principal (401) is not one.
        if matches!(e, DomainError::Forbidden { .. }) {
            metrics.refused(Refusal::Forbidden);
        }
        return Problem::from(e).into_response();
    }
    let Some(principal) = cx.principal() else {
        // authorize_subscription has refused an anonymous request already.
        return Problem::unauthenticated("no authenticated principal").into_response();
    };
    let slot = match runtime.limits().acquire(principal) {
        Ok(slot) => slot,
        Err(e) => {
            metrics.refused(Refusal::Limit);
            return Problem::from_status(StatusCode::TOO_MANY_REQUESTS)
                .with_detail(e.to_string())
                .into_response();
        }
    };
    let feed = match served.stream.subscribe(filter, &cx).await {
        Ok(feed) => feed,
        Err(e) => return Problem::from(e).into_response(),
    };

    let open = metrics.opened();
    let reset = parts.headers.contains_key(LAST_EVENT_ID);
    let events = events(State {
        feed,
        reset,
        expiry: Box::pin(until_expiry(&cx)),
        stopped: Box::pin(runtime.stopped()),
        metrics,
        _open: open,
        _slot: slot,
    });
    Sse::new(events)
        .keep_alive(KeepAlive::new().interval(runtime.heartbeat()))
        .into_response()
}

/// The request's [`Context`], as a handler's [`Ctx`] would have it.
async fn context(parts: &mut http::request::Parts) -> Context {
    match Ctx::from_request_parts(parts, &()).await {
        Ok(cx) => cx.into_inner(),
        Err(never) => match never {},
    }
}

async fn path_param(parts: &mut http::request::Parts, name: &str) -> Option<String> {
    let params = RawPathParams::from_request_parts(parts, &()).await.ok()?;
    params
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

type Pending = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// An open stream, and everything that ends with it: the slot and the open count are
/// freed when the response body is dropped, whoever ends it.
struct State {
    feed: Feed,
    reset: bool,
    expiry: Pending,
    stopped: Pending,
    metrics: StreamMetrics,
    _open: OpenStream,
    _slot: StreamSlot,
}

/// What the client receives, the [`State`] moved in.
fn events(state: State) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    futures::stream::unfold(state, |mut state| async move {
        if state.reset {
            state.reset = false;
            // `{}` rather than no data: `EventSource` never dispatches an event without a
            // `data` line, and axum writes none for empty data.
            return Some((Ok(Event::default().event("reset").data("{}")), state));
        }
        loop {
            enum Next {
                Item(Option<FeedItem>),
                Expired,
                Stopped,
            }
            let next = tokio::select! {
                biased;
                () = &mut state.stopped => Next::Stopped,
                () = &mut state.expiry => Next::Expired,
                item = state.feed.next() => Next::Item(item),
            };
            match next {
                Next::Stopped | Next::Item(None) => return None,
                Next::Expired => {
                    state.metrics.dropped(Dropped::Expired);
                    return None;
                }
                Next::Item(Some(item)) => {
                    if let Some(reason) = Dropped::of(&item) {
                        state.metrics.dropped(reason);
                        return None;
                    }
                    // An item of a kind this adapter does not know is skipped.
                    if let Some(event) = event(item) {
                        state.metrics.event();
                        return Some((Ok(event), state));
                    }
                }
            }
        }
    })
}

fn event(item: FeedItem) -> Option<Event> {
    let FeedItem::Event {
        id,
        name,
        resource,
        scopes,
        occurred_at,
        payload,
        ..
    } = item
    else {
        return None;
    };
    let data = serde_json::json!({
        "resource": resource,
        "scopes": scopes,
        "occurred_at": occurred_at,
        "payload": payload,
    });
    Some(
        Event::default()
            .id(id.to_string())
            .event(name)
            .data(data.to_string()),
    )
}
