//! [`MemoryFeed`]: the [`EventFeed`] port in memory, and the fan-out every feed in jenny
//! shares.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::task::{Context as TaskContext, Poll};

use async_trait::async_trait;
use futures::Stream;
use tokio::sync::mpsc;

use crate::domain::{DomainResult, ScopeId};
use crate::port::Context;
use crate::port::feed::{
    EventFeed, ExactScopes, Feed, FeedFilter, FeedItem, FeedRequest, ScopeTree,
};
use crate::port::outbound::{EventEnvelope, EventPublisher, PublishError};

/// How many items a subscriber's queue holds unless
/// [`with_capacity`](MemoryFeed::with_capacity) says otherwise: 64.
pub const DEFAULT_FEED_CAPACITY: usize = 64;

/// The [`EventFeed`] port in memory: what [`publish`](Self::publish) is given goes to
/// every subscriber whose request it matches (ADR-022).
///
/// It is the fan-out, without a source of its own: tests publish into it (it is an
/// [`EventPublisher`] too), and `jenny-messaging`'s `StreamHub` feeds it from the bus or from NATS.
///
/// - Subscribers are indexed by event name, then by resource, by scope or as
///   unfiltered, so an event costs nothing for subscribers of other kinds, other
///   resources or unrelated scopes. Scope subscribers are found by walking the event's
///   scopes' [ancestors](ScopeTree::ancestors), never by testing each subscriber.
/// - Each subscriber has a queue of [`capacity`](Self::with_capacity) items. One that
///   is full gets [`FeedItem::Lagged`] after what it holds, and is dropped: a publish
///   never waits, and never fails for the others.
/// - The [`ScopeTree`] defaults to [`ExactScopes`]. Staleness is found when an event
///   with scopes reaches a kind that has scope subscribers, and a scope-filtered feed
///   is opened: then every scope-filtered subscriber gets [`FeedItem::ScopesStale`] and
///   is dropped, and a new scope-filtered feed gets nothing else. Nothing is ever
///   delivered on stale ancestry.
/// - The payload is decoded as JSON once per event, and only when someone gets it.
///
/// Dropping a [`Feed`] removes its subscriber.
#[derive(Clone)]
pub struct MemoryFeed {
    hub: Arc<Hub>,
}

struct Hub {
    tree: Arc<dyn ScopeTree>,
    capacity: usize,
    state: Mutex<State>,
    next_id: AtomicU64,
}

#[derive(Default)]
struct State {
    kinds: HashMap<String, Kind>,
    subscribers: HashMap<u64, Subscriber>,
}

/// The subscribers of one event name, by filter.
#[derive(Default)]
struct Kind {
    unfiltered: HashSet<u64>,
    resources: HashMap<String, HashSet<u64>>,
    scopes: HashMap<ScopeId, HashSet<u64>>,
}

struct Subscriber {
    events: Vec<String>,
    filter: FeedFilter,
    queue: mpsc::Sender<FeedItem>,
    /// Why the hub dropped it, yielded after what the queue still holds.
    end: Arc<OnceLock<FeedItem>>,
}

impl Default for MemoryFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryFeed {
    /// With [`ExactScopes`] and queues of [`DEFAULT_FEED_CAPACITY`].
    pub fn new() -> Self {
        Self::build(Arc::new(ExactScopes), DEFAULT_FEED_CAPACITY)
    }

    /// The same, matching scopes through `tree`.
    pub fn with_scope_tree(self, tree: Arc<dyn ScopeTree>) -> Self {
        let mut hub = self.into_hub();
        hub.tree = tree;
        Self { hub: Arc::new(hub) }
    }

    /// The same, with queues of `capacity` items (at least one).
    pub fn with_capacity(self, capacity: usize) -> Self {
        let mut hub = self.into_hub();
        hub.capacity = capacity.max(1);
        Self { hub: Arc::new(hub) }
    }

    fn build(tree: Arc<dyn ScopeTree>, capacity: usize) -> Self {
        Self {
            hub: Arc::new(Hub {
                tree,
                capacity,
                state: Mutex::default(),
                next_id: AtomicU64::new(0),
            }),
        }
    }

    /// The hub, to change while configuring. A clone made earlier keeps the old one,
    /// with its subscribers.
    fn into_hub(self) -> Hub {
        Arc::try_unwrap(self.hub).unwrap_or_else(|shared| Hub {
            tree: shared.tree.clone(),
            capacity: shared.capacity,
            state: Mutex::default(),
            next_id: AtomicU64::new(0),
        })
    }

    /// How many items each subscriber's queue holds.
    pub fn capacity(&self) -> usize {
        self.hub.capacity
    }

    /// How many subscribers there are now.
    pub fn subscribers(&self) -> usize {
        self.hub.state().subscribers.len()
    }

    /// Hand `event` to every subscriber it matches. Never waits.
    pub fn publish(&self, event: &EventEnvelope) {
        self.hub.publish(event);
    }
}

impl Hub {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The lock is held only to read the indexes and to drop subscribers: the ancestry,
    /// the decoding and the sends happen outside it.
    fn publish(&self, event: &EventEnvelope) {
        // Who matches without the tree, and which scopes have subscribers.
        let (mut targets, watched) = {
            let state = self.state();
            let Some(kind) = state.kinds.get(event.name()) else {
                return;
            };
            let mut targets: HashSet<u64> = kind.unfiltered.clone();
            if let Some(resource) = event.resource()
                && let Some(ids) = kind.resources.get(resource)
            {
                targets.extend(ids);
            }
            (targets, !kind.scopes.is_empty())
        };

        // The ancestry, once per event scope.
        let mut ancestry: Vec<ScopeId> = Vec::new();
        let mut stale = false;
        if watched {
            for scope in event.scopes() {
                match self.tree.ancestors(scope) {
                    Ok(ancestors) => ancestry.extend(ancestors),
                    Err(e) => {
                        tracing::warn!(
                            event = event.name(),
                            "{e}; ending every scope-filtered feed"
                        );
                        stale = true;
                        break;
                    }
                }
            }
        }

        let senders: Vec<(u64, mpsc::Sender<FeedItem>)> = {
            let mut state = self.state();
            if stale {
                let scoped: Vec<u64> = state
                    .subscribers
                    .iter()
                    .filter(|(_, s)| matches!(s.filter, FeedFilter::Scope(_)))
                    .map(|(id, _)| *id)
                    .collect();
                for id in scoped {
                    targets.remove(&id);
                    state.end(id, FeedItem::ScopesStale);
                }
            } else if let Some(kind) = state.kinds.get(event.name()) {
                for ancestor in &ancestry {
                    if let Some(ids) = kind.scopes.get(ancestor) {
                        targets.extend(ids);
                    }
                }
            }
            targets
                .into_iter()
                .filter_map(|id| Some((id, state.subscribers.get(&id)?.queue.clone())))
                .collect()
        };
        if senders.is_empty() {
            return;
        }

        let payload = match serde_json::from_slice(event.payload()) {
            Ok(payload) => payload,
            Err(e) => {
                tracing::warn!(
                    event = event.name(),
                    event_id = %event.id(),
                    "not delivered to feeds: the payload is not JSON: {e}"
                );
                return;
            }
        };
        let item = FeedItem::Event {
            id: event.id(),
            name: event.name().to_string(),
            resource: event.resource().map(str::to_string),
            scopes: event.scopes().to_vec(),
            occurred_at: event.timestamp(),
            payload,
        };
        let mut lagged = Vec::new();
        let mut closed = Vec::new();
        for (id, queue) in senders {
            match queue.try_send(item.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => lagged.push(id),
                Err(mpsc::error::TrySendError::Closed(_)) => closed.push(id),
            }
        }
        if lagged.is_empty() && closed.is_empty() {
            return;
        }
        let mut state = self.state();
        for id in lagged {
            tracing::debug!(subscriber = id, "feed subscriber lagged; dropping it");
            state.end(id, FeedItem::Lagged);
        }
        for id in closed {
            state.remove(id);
        }
    }
}

impl State {
    /// Drop subscriber `id`, which yields `why` after what its queue still holds.
    fn end(&mut self, id: u64, why: FeedItem) {
        if let Some(subscriber) = self.remove(id) {
            let _ = subscriber.end.set(why);
        }
    }

    fn remove(&mut self, id: u64) -> Option<Subscriber> {
        let subscriber = self.subscribers.remove(&id)?;
        for name in &subscriber.events {
            let Some(kind) = self.kinds.get_mut(name) else {
                continue;
            };
            match &subscriber.filter {
                FeedFilter::Unfiltered => {
                    kind.unfiltered.remove(&id);
                }
                FeedFilter::Resource(resource) => {
                    remove_from(&mut kind.resources, resource, id);
                }
                FeedFilter::Scope(scope) => {
                    remove_from(&mut kind.scopes, scope, id);
                }
            }
            if kind.unfiltered.is_empty() && kind.resources.is_empty() && kind.scopes.is_empty() {
                self.kinds.remove(name);
            }
        }
        Some(subscriber)
    }
}

fn remove_from<K: std::hash::Hash + Eq>(index: &mut HashMap<K, HashSet<u64>>, key: &K, id: u64) {
    if let Some(ids) = index.get_mut(key) {
        ids.remove(&id);
        if ids.is_empty() {
            index.remove(key);
        }
    }
}

#[async_trait]
impl EventFeed for MemoryFeed {
    async fn subscribe(&self, request: FeedRequest, _: &Context) -> DomainResult<Feed> {
        if let FeedFilter::Scope(scope) = request.filter()
            && let Err(e) = self.hub.tree.ancestors(scope)
        {
            tracing::warn!(
                scope = scope.as_str(),
                "{e}; refusing a scope-filtered feed"
            );
            return Ok(Feed::new(futures::stream::iter([FeedItem::ScopesStale])));
        }
        let (queue, items) = mpsc::channel(self.hub.capacity);
        let end = Arc::new(OnceLock::new());
        let id = self.hub.next_id.fetch_add(1, Ordering::Relaxed);
        let mut state = self.hub.state();
        for name in request.events() {
            let kind = state.kinds.entry(name.clone()).or_default();
            match request.filter() {
                FeedFilter::Unfiltered => {
                    kind.unfiltered.insert(id);
                }
                FeedFilter::Resource(resource) => {
                    kind.resources
                        .entry(resource.clone())
                        .or_default()
                        .insert(id);
                }
                FeedFilter::Scope(scope) => {
                    kind.scopes.entry(scope.clone()).or_default().insert(id);
                }
            }
        }
        state.subscribers.insert(
            id,
            Subscriber {
                events: request.events().to_vec(),
                filter: request.filter().clone(),
                queue,
                end: end.clone(),
            },
        );
        Ok(Feed::new(Subscription {
            items,
            end,
            ended: false,
            hub: Arc::downgrade(&self.hub),
            id,
        }))
    }
}

/// A [`MemoryFeed`] is also where events are published to, as an [`EventPublisher`].
#[async_trait]
impl EventPublisher for MemoryFeed {
    async fn publish(&self, event: EventEnvelope) -> Result<(), PublishError> {
        self.hub.publish(&event);
        Ok(())
    }
}

/// One subscriber's side: its queue, then why it ended.
struct Subscription {
    items: mpsc::Receiver<FeedItem>,
    end: Arc<OnceLock<FeedItem>>,
    ended: bool,
    hub: Weak<Hub>,
    id: u64,
}

impl Stream for Subscription {
    type Item = FeedItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<FeedItem>> {
        if self.ended {
            return Poll::Ready(None);
        }
        match self.items.poll_recv(cx) {
            Poll::Ready(Some(item)) => Poll::Ready(Some(item)),
            Poll::Ready(None) => {
                self.ended = true;
                Poll::Ready(self.end.get().cloned())
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.state().remove(self.id);
        }
    }
}

impl fmt::Debug for MemoryFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryFeed")
            .field("capacity", &self.hub.capacity)
            .field("subscribers", &self.subscribers())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_feed_keeps_the_contract() {
        crate::testing::feed::conformance(4, |tree| async move {
            let feed = MemoryFeed::new().with_scope_tree(tree).with_capacity(4);
            crate::testing::feed::UnderTest::new(feed.clone(), feed.clone(), move || {
                feed.subscribers()
            })
        })
        .await;
    }

    #[tokio::test]
    async fn an_event_that_is_not_json_reaches_nobody() {
        use futures::StreamExt;
        let feed = MemoryFeed::new();
        let mut all = feed
            .subscribe(
                FeedRequest::new(["a.b"], FeedFilter::Unfiltered).unwrap(),
                &Context::new(),
            )
            .await
            .unwrap();
        feed.publish(&EventEnvelope::new("a.b", b"\xff".to_vec()));
        feed.publish(&EventEnvelope::new("a.b", b"1".to_vec()));
        let Some(FeedItem::Event { payload, .. }) = all.next().await else {
            panic!("an event")
        };
        assert_eq!(payload, serde_json::json!(1));
    }
}
