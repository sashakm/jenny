//! [`StreamHub`]: the [`EventFeed`] port over the in-process bus (ADR-022).

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use topmesys::{Delivery, EventConsumer, EventMessage, EventTopic, HandlerError, Subscriptions};

use jenny_core::domain::{DomainError, DomainResult};
use jenny_core::memory::MemoryFeed;
use jenny_core::port::headers::{EVENT_RESOURCE, EVENT_SCOPES, parse_scopes_header};
use jenny_core::port::outbound::EventEnvelope;
use jenny_core::port::{Context, EventFeed, Feed, FeedRequest, ScopeTree};

use crate::headers;

/// The [`EventFeed`] port on the in-process bus: what stream adapters follow events
/// through (ADR-022).
///
/// - One bus subscription per event name, `<namespace>.<name>`, made when a subscriber
///   first asks for that name and kept from then on.
/// - The fan-out is [`MemoryFeed`]'s: subscribers indexed by name, then by resource or
///   scope, so an event costs nothing for other resources or unrelated scopes, and scope
///   subscribers are found by walking the event's scopes' ancestry through the
///   [`ScopeTree`].
/// - Each subscriber has a bounded queue ([`with_capacity`](Self::with_capacity)); a
///   full one ends that feed with [`Lagged`](jenny_core::port::FeedItem::Lagged), and
///   never blocks the bus or the other subscribers.
///
/// It sees the events of this replica's bus only. The hub does not authorize: the stream
/// adapters check `subscribe` before they call it. `JennyServer::feed()` builds it, with
/// the server's authorizer as its [`ScopeTree`] when it has one.
///
/// ```no_run
/// use std::sync::Arc;
/// use jenny_messaging::stream::StreamHub;
/// use topmesys::EventBroker;
///
/// # fn wire() -> anyhow::Result<()> {
/// let broker = Arc::new(EventBroker::default().run()?);
/// let hub = StreamHub::on_bus("my-notes", move |listener| {
///     broker.add_topic_consumer(listener)?;
///     Ok(())
/// })
/// .with_capacity(32);
/// # Ok(()) }
/// ```
pub struct StreamHub {
    feed: MemoryFeed,
    source: Arc<dyn Source>,
    /// The names the source listens for.
    listening: Mutex<HashSet<String>>,
}

/// Where the hub's events come from. A seam: the in-process bus today, NATS beside it
/// later, with the fan-out unchanged.
trait Source: Send + Sync + 'static {
    /// Start delivering the events named `name` to `feed`, for good.
    fn listen(&self, name: &str, feed: &MemoryFeed) -> DomainResult<()>;
}

/// Registers a [`BusListener`] with the running broker.
type Register = dyn Fn(BusListener) -> anyhow::Result<()> + Send + Sync;

/// The in-process bus: a listener per name, registered through `register`.
struct Bus {
    namespace: String,
    register: Box<Register>,
}

impl Source for Bus {
    fn listen(&self, name: &str, feed: &MemoryFeed) -> DomainResult<()> {
        let topic = format!("{}.{name}", self.namespace);
        // A name with a wildcard would subscribe to a pattern, not to one kind.
        EventTopic::new(topic.as_str())
            .as_routing_key()
            .map_err(|e| DomainError::invalid(format!("`{name}` is not an event name: {e}")))?;
        (self.register)(BusListener {
            topic,
            name: name.to_string(),
            feed: feed.clone(),
        })
        .map_err(|e| DomainError::internal(format!("cannot follow `{name}` on the bus: {e}")))
    }
}

impl StreamHub {
    /// A hub on the bus whose topics are `<namespace>.<event name>`, which hands each
    /// [`BusListener`] it needs to `register`: usually the running broker's
    /// `add_topic_consumer`. A failure there fails the subscribe that asked for the name.
    ///
    /// Scopes match exactly until [`with_scope_tree`](Self::with_scope_tree); queues hold
    /// [`DEFAULT_FEED_CAPACITY`](jenny_core::memory::DEFAULT_FEED_CAPACITY) items until
    /// [`with_capacity`](Self::with_capacity).
    pub fn on_bus(
        namespace: impl Into<String>,
        register: impl Fn(BusListener) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            feed: MemoryFeed::new(),
            source: Arc::new(Bus {
                namespace: namespace.into(),
                register: Box::new(register),
            }),
            listening: Mutex::default(),
        }
    }

    /// Match scopes through `tree`: the authorizer's, with stored scopes (ADR-025).
    pub fn with_scope_tree(mut self, tree: Arc<dyn ScopeTree>) -> Self {
        self.feed = self.feed.with_scope_tree(tree);
        self
    }

    /// Give each subscriber a queue of `capacity` items (at least one).
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.feed = self.feed.with_capacity(capacity);
        self
    }

    /// How many items each subscriber's queue holds.
    pub fn capacity(&self) -> usize {
        self.feed.capacity()
    }

    /// How many subscribers there are now.
    pub fn subscribers(&self) -> usize {
        self.feed.subscribers()
    }

    fn listen(&self, names: &[String]) -> DomainResult<()> {
        let mut listening = self.listening.lock().unwrap_or_else(|e| e.into_inner());
        for name in names {
            if !listening.contains(name) {
                self.source.listen(name, &self.feed)?;
                listening.insert(name.clone());
                tracing::debug!(event = name, "stream hub listening");
            }
        }
        Ok(())
    }
}

#[async_trait]
impl EventFeed for StreamHub {
    async fn subscribe(&self, request: FeedRequest, cx: &Context) -> DomainResult<Feed> {
        self.listen(request.events())?;
        self.feed.subscribe(request, cx).await
    }
}

impl fmt::Debug for StreamHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamHub")
            .field("feed", &self.feed)
            .finish_non_exhaustive()
    }
}

/// What a [`StreamHub`] subscribes on the bus for one event name. Hand it to the broker's
/// `add_topic_consumer`; it never fails a delivery and never waits.
pub struct BusListener {
    topic: String,
    /// The event name its topic was made from: what the event is filed under, whatever
    /// the message's `event-name` says.
    name: String,
    feed: MemoryFeed,
}

impl BusListener {
    /// The topic it subscribes to, `<namespace>.<event name>`.
    pub fn topic(&self) -> &str {
        &self.topic
    }
}

impl fmt::Debug for BusListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BusListener")
            .field("topic", &self.topic)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl EventConsumer for BusListener {
    type Topic = ();

    fn subscriptions(&self) -> Subscriptions<()> {
        self.topic.as_str().into()
    }

    async fn handle_event(&self, _: &(), delivery: &Delivery) -> Result<(), HandlerError> {
        self.feed.publish(&envelope(delivery.message(), &self.name));
        Ok(())
    }
}

/// The envelope a bus message carries, read back from the headers [`EventBus`] wrote:
/// its id, name, timestamp, correlation id, resource and scopes, and the rest as
/// headers. It is named `name`, the name it was subscribed under, whatever its
/// `event-name` header says.
///
/// [`EventBus`]: crate::EventBus
pub(crate) fn envelope(message: &EventMessage, name: &str) -> EventEnvelope {
    let mut envelope = EventEnvelope::new(name, message.content().to_vec());
    for (header, value) in message.headers() {
        envelope = match header.as_str() {
            headers::EVENT_ID => match uuid::Uuid::parse_str(value) {
                Ok(id) => envelope.with_id(id),
                Err(_) => envelope,
            },
            headers::OCCURRED_AT => match chrono::DateTime::parse_from_rfc3339(value) {
                Ok(at) => envelope.occurred_at(at.with_timezone(&chrono::Utc)),
                Err(_) => envelope,
            },
            headers::CORRELATION_ID => match uuid::Uuid::parse_str(value) {
                Ok(id) => envelope.with_correlation_id(id),
                Err(_) => envelope,
            },
            headers::EVENT_NAME => envelope,
            EVENT_RESOURCE => envelope.with_resource(Some(value.clone())),
            EVENT_SCOPES => envelope.with_scopes(parse_scopes_header(value)),
            _ => envelope.with_header(header.clone(), value.clone()),
        };
    }
    envelope
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventBus;
    use jenny_core::port::outbound::EventPublisher;
    use jenny_core::testing::feed::{UnderTest, conformance};
    use topmesys::EventBroker;
    use topmesys::type_states::Running;

    fn hub(broker: &Arc<EventBroker<Running>>, namespace: &str) -> StreamHub {
        let broker = broker.clone();
        StreamHub::on_bus(namespace, move |listener| {
            broker.add_topic_consumer(listener)?;
            Ok(())
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_hub_keeps_the_feed_contract_on_the_bus() {
        let broker = Arc::new(EventBroker::new(64).run().unwrap());
        let n = std::sync::atomic::AtomicUsize::new(0);
        conformance(4, |tree| {
            // A namespace each, so one run's listeners never see another's events.
            let namespace = format!("hub{}", n.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
            let bus = EventBus::new(broker.get_sender(), namespace.as_str());
            let hub = Arc::new(
                hub(&broker, &namespace)
                    .with_scope_tree(tree)
                    .with_capacity(4),
            );
            async move {
                let counted = hub.clone();
                UnderTest::new(Shared(hub), bus, move || counted.subscribers())
            }
        })
        .await;
    }

    /// The hub behind an `Arc`, as the conformance suite takes the port by value.
    struct Shared(Arc<StreamHub>);

    #[async_trait]
    impl EventFeed for Shared {
        async fn subscribe(&self, request: FeedRequest, cx: &Context) -> DomainResult<Feed> {
            self.0.subscribe(request, cx).await
        }
    }

    #[tokio::test]
    async fn one_bus_subscription_per_name_made_on_first_use_and_kept() {
        let broker = Arc::new(EventBroker::new(16).run().unwrap());
        let hub = hub(&broker, "once");
        let cx = Context::new();
        let request = |names: &[&str]| {
            FeedRequest::new(
                names.iter().copied(),
                jenny_core::port::FeedFilter::Unfiltered,
            )
            .unwrap()
        };
        assert!(
            broker.subscriptions().is_empty(),
            "nothing before a subscriber"
        );

        let first = hub
            .subscribe(request(&["note.updated"]), &cx)
            .await
            .unwrap();
        drop(first);
        let _second = hub
            .subscribe(request(&["note.updated", "task.done"]), &cx)
            .await
            .unwrap();
        let mut topics: Vec<String> = broker
            .subscriptions()
            .iter()
            .map(|s| s.pattern().text().to_string())
            .collect();
        topics.sort();
        assert_eq!(topics, ["once.note.updated", "once.task.done"]);
    }

    #[tokio::test]
    async fn a_name_that_is_a_pattern_is_refused() {
        let broker = Arc::new(EventBroker::new(16).run().unwrap());
        let hub = hub(&broker, "refuse");
        for name in ["note.*", "note.>", "a b"] {
            let request =
                FeedRequest::new([name], jenny_core::port::FeedFilter::Unfiltered).unwrap();
            let err = hub.subscribe(request, &Context::new()).await.unwrap_err();
            assert!(matches!(err, DomainError::Invalid { .. }), "{name}: {err}");
        }
        assert!(broker.subscriptions().is_empty());
    }

    #[test]
    fn a_bus_message_reads_back_into_the_envelope_it_came_from() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let bus = EventBus::new(tx, "my-notes");
        let cx = Context::new();
        let sent = EventEnvelope::new("note.moved", br#"{"id":1}"#.to_vec())
            .correlated_with(&cx)
            .with_header("tenant", "acme")
            .with_resource(Some("n-1".into()))
            .with_scopes([
                jenny_core::domain::ScopeId::new("acme").unwrap(),
                jenny_core::domain::ScopeId::new("acme.eu").unwrap(),
            ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(bus.publish(sent.clone())).unwrap();
        let message = rx.try_recv().unwrap();

        let read = envelope(&message, "note.moved");
        assert_eq!(read.id(), sent.id());
        assert_eq!(read.name(), "note.moved");
        assert_eq!(
            read.timestamp().timestamp_micros(),
            sent.timestamp().timestamp_micros()
        );
        assert_eq!(read.correlation_id(), Some(cx.request_id()));
        assert_eq!(read.resource(), Some("n-1"));
        assert_eq!(read.scopes(), sent.scopes());
        assert_eq!(read.headers().len(), 1, "{:?}", read.headers());
        assert_eq!(read.headers()["tenant"], "acme");
        assert_eq!(read.payload(), sent.payload());
    }
}
