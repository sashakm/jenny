//! A live resource over Server-Sent Events (ADR-022, decision 11), with the `streams`
//! feature: [`Routes::changes`](crate::Routes::changes) serves a
//! [`jenny_core::streams::LiveResource`], one resource's `<kind>.updated` patches from
//! the version a client read on.
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::domain::Aggregate;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::Version;
//! use jenny_core::port::outbound::Resource;
//! use jenny_core::streams::LiveResource;
//! use jenny_rest::{RestAdapter, Routes};
//! # #[derive(serde::Serialize, serde::Deserialize)]
//! # struct Note { id: String }
//! # impl Aggregate for Note {
//! #     type Id = String;
//! #     const KIND: &'static str = "note";
//! #     fn id(&self) -> String { self.id.clone() }
//! # }
//!
//! let feed = Arc::new(MemoryFeed::new()); // in a service, `server.feed()?`
//! let notes: Routes = Routes::new("notes").changes(
//!     "/notes/{id}/changes",
//!     // Usually the use case's read, which authorizes it: the version it was read at,
//!     // and the note as Cedar sees it, in its scope.
//!     LiveResource::<Note>::of("id", |id, _cx| async move {
//!         Ok((Version::new(3), Resource::new("Note", id).within(Resource::new("Scope", "acme"))))
//!     })
//!     .feed(feed),
//! );
//! let adapter = RestAdapter::new("my-notes")?.mount(notes)?;
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! ### Opening
//!
//! A `GET` of the route, so the gate authorizes it first, like any route. Then:
//!
//! 1. the client's version: `Last-Event-ID: <version>`, else `?since=<version>` (the
//!    number inside the `ETag` it read; `"3"` is accepted as well as `3`). A `since`
//!    that is no version is `400`; a `Last-Event-ID` that is none counts as no version;
//! 2. the read, for the resource (`404` problem JSON for a missing one);
//! 3. [`authorize_subscription`](jenny_core::streams::authorize_subscription) on it
//!    (`403`, or `503` with `Retry-After` while the authorizer cannot decide);
//! 4. the [`StreamLimits`](jenny_core::streams::StreamLimits) (`429`);
//! 5. the feed, for `<kind>.updated` about this resource only;
//! 6. the read again, for the version the stream starts from. Subscribing first means
//!    no change made meanwhile is lost: what the feed holds at or below that version is
//!    already in it, and dropped.
//!
//! ### The stream
//!
//! - `event: patch`: `id` is the version the patch produces, `data` the RFC 6902
//!   operations, a JSON array. Apply them in order; each is the next version.
//! - `event: reset`, `data: { "version": <n> }`, no `id`: the client's copy cannot be
//!   patched. It comes first when the client's version is not the current one (or it
//!   gave none), and later whenever a patch is missing (the feed lost or reordered one).
//!   The client re-reads the resource.
//!
//! After a `reset`, the simplest client closes the stream, re-reads, and opens a new one
//! with `?since=<the version it read>`: a browser's `EventSource` reconnecting by itself
//! sends the last patch's id, which is older, and gets another `reset`. A client that
//! keeps the stream open instead must skip every patch whose `id` is not above the
//! version its re-read returned, which may be newer than the reset's.
//!
//! Heartbeats, the limits, the end on `Lagged`, at the credential's expiry and at
//! shutdown, and the metrics (`jenny.stream.protocol` = `sse`, the route template) are
//! those of the [event streams](crate::events). A removed resource ends nothing: its
//! stream stays open, quiet, until one of those ends it. Versions are per id, so a
//! resource created again under a removed one's id starts over at 1, and such a stream
//! cannot tell its patches from the old ones: use ids that are never reused.
//!
//! The patches are what changed in the aggregate's stored form (ADR-012), so they apply
//! to a representation that mirrors it, as one that accepts JSON Patch does.

use std::sync::Arc;

use axum::extract::Request;
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response};

use jenny_core::domain::Aggregate;
use jenny_core::port::Version;
use jenny_core::streams::{
    LiveResource, LiveUpdate, LiveVersions, StreamMetrics, SubscriptionTarget,
};

use crate::events::{
    LAST_EVENT_ID, State, context, hold, path_param, query, respond, route, runtime,
};
use crate::problem::Problem;

/// `jenny.stream.protocol`'s value for these streams.
const PROTOCOL: &str = "sse";

/// What one changes route serves.
pub(crate) struct Served<A> {
    live: LiveResource<A>,
    /// The template as declared, for the metrics when no `MatchedPath` is there.
    path: String,
}

impl<A> Served<A> {
    pub(crate) fn new(live: LiveResource<A>, path: String) -> Arc<Self> {
        Arc::new(Self { live, path })
    }
}

/// The handler of every changes route.
pub(crate) async fn serve<A: Aggregate>(served: Arc<Served<A>>, request: Request) -> Response {
    let (mut parts, _) = request.into_parts();
    let metrics = StreamMetrics::new(PROTOCOL, route(&parts, &served.path));
    let runtime = runtime(&parts);
    let cx = context(&mut parts).await;
    let live = &served.live;

    let client = match client_version(&mut parts).await {
        Ok(client) => client,
        Err(refused) => return refused,
    };
    let Some(id) = path_param(&mut parts, live.param()).await else {
        return Problem::internal(format!(
            "the changes route has no path parameter `{}`",
            live.param()
        ))
        .into_response();
    };
    // The same request id as the context that is authorized afterwards.
    let reading = context(&mut parts).await.with_request_id(cx.request_id());
    let resource = match live.read(&id, reading).await {
        Ok((_, resource)) => resource,
        Err(e) => return Problem::from(e).into_response(),
    };
    let slot = match hold(
        Some(SubscriptionTarget::Resource(resource.clone())),
        &cx,
        &runtime,
        &metrics,
    )
    .await
    {
        Ok(slot) => slot,
        Err(refused) => return refused,
    };
    let feed = match live.subscribe(&resource, &cx).await {
        Ok(feed) => feed,
        Err(e) => return Problem::from(e).into_response(),
    };
    // Subscribed: whatever changes from here on is in the feed, at or above this version.
    let reading = context(&mut parts).await.with_request_id(cx.request_id());
    let current = match live.read(&id, reading).await {
        Ok((current, _)) => current,
        Err(e) => return Problem::from(e).into_response(),
    };

    let (mut versions, first) = LiveVersions::start(client, current);
    respond(
        State::open(feed, first.map(event), &cx, &runtime, metrics, slot),
        move |item| versions.next(&item).map(event),
    )
}

/// The version the client has: `Last-Event-ID`, else `?since=`.
// The refusal is the response itself.
#[allow(clippy::result_large_err)]
async fn client_version(parts: &mut http::request::Parts) -> Result<Option<Version>, Response> {
    if let Some(last) = parts.headers.get(LAST_EVENT_ID) {
        // A browser resends whatever id it saw last: one that is no version is a client
        // that has none, and is told to re-read.
        return Ok(last.to_str().ok().and_then(version));
    }
    match query(parts).await.remove("since") {
        None => Ok(None),
        Some(since) => match version(&since) {
            Some(version) => Ok(Some(version)),
            None => Err(Problem::invalid(
                "`?since=<version>` is the number inside the ETag the resource was read with",
            )
            .into_response()),
        },
    }
}

/// `3`, `"3"` or `W/"3"`.
fn version(raw: &str) -> Option<Version> {
    let raw = raw.trim();
    let raw = raw.strip_prefix("W/").unwrap_or(raw);
    let raw = raw
        .strip_prefix('"')
        .and_then(|raw| raw.strip_suffix('"'))
        .unwrap_or(raw);
    raw.parse::<u64>().ok().map(Version::new)
}

fn event(update: LiveUpdate) -> Event {
    match update {
        LiveUpdate::Patch { version, changes } => Event::default()
            .id(version.to_string())
            .event("patch")
            .data(changes.to_string()),
        // No id: a reconnect must not claim the version the client is yet to re-read.
        LiveUpdate::Reset { version } => Event::default()
            .event("reset")
            .data(serde_json::json!({ "version": version }).to_string()),
        // A kind of update this adapter does not know yet: the client re-reads.
        _ => Event::default().event("reset").data("{}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_a_number_bare_or_as_an_etag() {
        for raw in ["3", " 3 ", "\"3\"", "W/\"3\""] {
            assert_eq!(version(raw), Some(Version::new(3)), "{raw}");
        }
        for raw in [
            "",
            "three",
            "\"3",
            "-1",
            "8f14e45f-ea1a-4a2c-9a1e-2d4c1f0b3a77",
        ] {
            assert_eq!(version(raw), None, "{raw}");
        }
    }
}
