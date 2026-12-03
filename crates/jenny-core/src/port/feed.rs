//! Following events as they happen: the [`EventFeed`] port, and the [`ScopeTree`] it
//! matches scopes with (ADR-022).
//!
//! A stream adapter (SSE, WebSocket, gRPC) does not subscribe to the bus itself: it asks
//! an [`EventFeed`] for the events of an explicit list of kinds, about one resource,
//! within one scope and the scopes below it, or, for a stream declared unscoped, all of
//! them. The adapters depend on this port only; `jenny-messaging`'s `StreamHub`
//! implements it over the in-process bus or, across replicas, NATS, and
//! [`MemoryFeed`](crate::memory::MemoryFeed) in memory.
//!
//! ```
//! use futures::StreamExt;
//! use jenny_core::domain::ScopeId;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::{Context, EventEnvelope, EventFeed, FeedFilter, FeedItem, FeedRequest};
//!
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> jenny_core::domain::DomainResult<()> {
//! let feed = MemoryFeed::new();
//! let acme = ScopeId::new("acme")?;
//! let request = FeedRequest::new(["note.updated"], FeedFilter::Scope(acme.clone()))?;
//! let mut notes = feed.subscribe(request, &Context::new()).await?;
//!
//! feed.publish(
//!     &EventEnvelope::new("note.updated", br#"{"id":"n-1"}"#.to_vec())
//!         .with_resource(Some("n-1".into()))
//!         .with_scopes([acme]),
//! );
//! let Some(FeedItem::Event { resource, .. }) = notes.next().await else { panic!() };
//! assert_eq!(resource.as_deref(), Some("n-1"));
//! # Ok(()) }
//! ```
//!
//! ### Authorization is not the feed's
//!
//! A feed hands out what it is asked for. Opening a stream is authorized by the stream
//! adapter: the gate on its route or method, then a Cedar `subscribe` check on the
//! resource, the `Scope` or the adapter the stream names (ADR-022, decision 6). Only
//! after that may an adapter call [`EventFeed::subscribe`].
//!
//! ### Scopes
//!
//! A [`FeedFilter::Scope`] delivers an event when one of its
//! [`scopes`](crate::domain::DomainEvent::scopes) is that scope or one below it, as the
//! [`ScopeTree`] says. An event without scopes never reaches a scope-filtered
//! subscriber: an event that forgets its scopes is missing, not leaked. When the tree is
//! past its staleness bound, every scope-filtered subscriber receives
//! [`FeedItem::ScopesStale`] and is dropped; the others are unaffected.

use std::fmt;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::Stream;
use thiserror::Error;
use uuid::Uuid;

use crate::domain::{DomainError, DomainResult, ScopeId};

use super::context::Context;

/// Hands a subscriber the events it asked for, as they are published. See the
/// [module documentation](self).
///
/// Object-safe: adapters hold an `Arc<dyn EventFeed>`.
#[async_trait]
pub trait EventFeed: Send + Sync + 'static {
    /// A [`Feed`] of the events `request` names, from now on. It does **not** authorize:
    /// the caller has already checked that `cx`'s principal may follow them.
    async fn subscribe(&self, request: FeedRequest, cx: &Context) -> DomainResult<Feed>;
}

/// What a subscriber follows: an explicit, non-empty list of event names, and a filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedRequest {
    events: Vec<String>,
    filter: FeedFilter,
}

impl FeedRequest {
    /// [`Invalid`](DomainError::Invalid) when `events` names nothing, or a blank name.
    /// Each name is kept once, in order.
    pub fn new(
        events: impl IntoIterator<Item = impl Into<String>>,
        filter: FeedFilter,
    ) -> DomainResult<Self> {
        let mut names: Vec<String> = Vec::new();
        for name in events {
            let name = name.into();
            if name.trim().is_empty() {
                return Err(DomainError::invalid("an event name must not be blank"));
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err(DomainError::invalid(
                "a feed must name the events it follows: there is no feed of everything",
            ));
        }
        Ok(Self {
            events: names,
            filter,
        })
    }

    /// The event names, such as `note.updated`.
    pub fn events(&self) -> &[String] {
        &self.events
    }

    pub fn filter(&self) -> &FeedFilter {
        &self.filter
    }
}

/// Which events of the named kinds a subscriber gets.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FeedFilter {
    /// Those about this resource: an event's
    /// [`resource`](crate::domain::DomainEvent::resource) equals it.
    Resource(String),
    /// Those in this scope or one below it: one of an event's
    /// [`scopes`](crate::domain::DomainEvent::scopes) is within it, per the
    /// [`ScopeTree`].
    Scope(ScopeId),
    /// All of them, in every tenant: only for a stream declared unscoped.
    Unfiltered,
}

/// What a [`Feed`] yields.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FeedItem {
    /// An event, as it was published.
    #[non_exhaustive]
    Event {
        /// The envelope's id, the bus's `event-id`.
        id: Uuid,
        /// Such as `note.updated`, without the bus's namespace.
        name: String,
        resource: Option<String>,
        scopes: Vec<ScopeId>,
        occurred_at: DateTime<Utc>,
        /// The event's JSON payload.
        payload: serde_json::Value,
    },
    /// The subscriber fell behind and its queue filled: it is disconnected, and this is
    /// its last item.
    Lagged,
    /// The scope ancestry is past its staleness bound, so scopes can no longer be
    /// matched: the last item, on scope-filtered feeds only.
    ScopesStale,
}

/// The events a subscriber receives: a [`Stream`] of [`FeedItem`]s. Dropping it ends the
/// subscription.
///
/// It ends by itself after [`FeedItem::Lagged`] or [`FeedItem::ScopesStale`], and when
/// the feed behind it is dropped. Ending feeds on shutdown is the stream adapters' job
/// (ADR-022, decision 10).
pub struct Feed {
    inner: Pin<Box<dyn Stream<Item = FeedItem> + Send>>,
}

impl Feed {
    /// What an [`EventFeed`] implementation returns: `items` ends the subscription when
    /// dropped.
    pub fn new(items: impl Stream<Item = FeedItem> + Send + 'static) -> Self {
        Self {
            inner: Box::pin(items),
        }
    }
}

impl Stream for Feed {
    type Item = FeedItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<FeedItem>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for Feed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Feed").finish_non_exhaustive()
    }
}

/// How scopes nest, read-only: what a feed matches [`FeedFilter::Scope`] with.
///
/// `jenny-security`'s `CedarAuthorizer` implements it from the scope snapshot it
/// authorizes with (ADR-025), so a feed and the authorizer judge from one snapshot.
/// Without stored scopes, [`ExactScopes`] matches a scope to itself only.
///
/// Object-safe.
pub trait ScopeTree: Send + Sync + 'static {
    /// `scope` and every scope above it, each once, `scope` first. A scope the tree does
    /// not know is its own only ancestor.
    fn ancestors(&self, scope: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale>;

    /// Whether `scope` is `ancestor` or below it.
    fn is_within(&self, scope: &ScopeId, ancestor: &ScopeId) -> Result<bool, ScopesStale> {
        if scope == ancestor {
            // Still stale when stale: the answer must not depend on the shape asked.
            self.ancestors(scope)?;
            return Ok(true);
        }
        Ok(self.ancestors(scope)?.contains(ancestor))
    }
}

/// The scope ancestry is past its staleness bound: it is not used, as authorization does
/// not use it then.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("the scope ancestry is stale: {reason}")]
pub struct ScopesStale {
    reason: String,
}

impl ScopesStale {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// A [`ScopeTree`] without a hierarchy: every scope is within itself only. For services
/// without stored scopes.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExactScopes;

impl ScopeTree for ExactScopes {
    fn ancestors(&self, scope: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
        Ok(vec![scope.clone()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    #[test]
    fn a_request_names_its_events_once_and_never_none() {
        let request = FeedRequest::new(["a.b", "c.d", "a.b"], FeedFilter::Unfiltered).unwrap();
        assert_eq!(request.events(), ["a.b", "c.d"]);
        assert_eq!(request.filter(), &FeedFilter::Unfiltered);

        let none: [&str; 0] = [];
        for refused in [
            FeedRequest::new(none, FeedFilter::Unfiltered),
            FeedRequest::new(["a.b", " "], FeedFilter::Unfiltered),
        ] {
            assert!(matches!(refused, Err(DomainError::Invalid { .. })));
        }
    }

    #[test]
    fn exact_scopes_know_no_hierarchy() {
        let tree: &dyn ScopeTree = &ExactScopes;
        assert_eq!(
            tree.ancestors(&scope("acme.eu")),
            Ok(vec![scope("acme.eu")])
        );
        assert_eq!(tree.is_within(&scope("acme"), &scope("acme")), Ok(true));
        assert_eq!(tree.is_within(&scope("acme.eu"), &scope("acme")), Ok(false));
    }

    struct Stale;

    impl ScopeTree for Stale {
        fn ancestors(&self, _: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
            Err(ScopesStale::new("last loaded 10 min ago"))
        }
    }

    #[test]
    fn a_stale_tree_answers_nothing_not_even_equality() {
        let err = Stale.is_within(&scope("acme"), &scope("acme")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the scope ancestry is stale: last loaded 10 min ago"
        );
        assert_eq!(err.reason(), "last loaded 10 min ago");
    }
}
