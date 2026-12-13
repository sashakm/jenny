//! [`StreamHub`]: the [`EventFeed`] port over the in-process bus or NATS (ADR-022).

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use topmesys::{
    Delivery, EventConsumer, EventMessage, EventTopic, HandlerError, Subscription, Subscriptions,
};

use jenny_core::domain::{DomainError, DomainResult};
use jenny_core::memory::MemoryFeed;
use jenny_core::port::headers::{EVENT_RESOURCE, EVENT_SCOPES, parse_scopes_header};
use jenny_core::port::outbound::EventEnvelope;
use jenny_core::port::{Context, EventFeed, Feed, FeedRequest, ScopeTree};

use crate::headers;
use crate::kv::Nats;

/// The [`EventFeed`] port: what stream adapters follow events through (ADR-022).
///
/// - One subscription per event name, made when a subscriber first asks for that name
///   and kept from then on, on one of two sources:
///   - [`on_bus`](Self::on_bus): the in-process bus, `<namespace>.<name>`. It sees the
///     events of this replica only: enough for one replica and for development. Each
///     name's events reach a subscriber in the order they reached the bus (one delivery
///     at a time per name); there is no order across names.
///   - [`on_nats`](Self::on_nats): a plain (core, non-durable, at-most-once) NATS
///     subscription on the subjects a [`NatsGateway`](crate::nats::NatsGateway)
///     publishes to, `<stream>.<namespace>.<name>`, and nothing from the bus. Every
///     replica's hub sees every event the gateway forwards, its own included, once per
///     publish (a gateway retry after a lost acknowledgement arrives again). A
///     kind the gateway does not forward is never streamed, and the gateway forwards
///     concurrently, so events may arrive in another order than they were raised. It
///     needs a NATS server that requires authentication (below).
/// - The fan-out is [`MemoryFeed`]'s: subscribers indexed by name, then by resource or
///   scope, so an event costs nothing for other resources or unrelated scopes, and scope
///   subscribers are found by walking the event's scopes' ancestry through the
///   [`ScopeTree`].
/// - Each subscriber has a bounded queue ([`with_capacity`](Self::with_capacity)); a
///   full one ends that feed with [`Lagged`](jenny_core::port::FeedItem::Lagged), and
///   never blocks the source or the other subscribers.
///
/// From NATS, a message becomes a feed item from its headers (`event-id`, `event-name`,
/// `event-occurred-at`, `event-resource`, `event-scopes`, the rest as headers) and its
/// payload; filtering never decodes the payload. A message without `event-id` (or with
/// one that is not a UUID) or without `event-name` is dropped and counted
/// (`jenny.feed.dropped`). `event-resource` and `event-scopes` decide which tenant sees
/// an event, so they are trusted as the inbound caller headers are (ADR-006): only when
/// the NATS server required authentication ([`Nats::is_authenticated`]). Without it the
/// subscribe that would have made the first NATS subscription fails, and the runtime
/// refuses to start. A lost connection does not end open feeds: the client subscribes
/// again when it reconnects, which is logged at `warn` (unless a `nats_options` hook
/// replaced the connect options, [`Nats::with_options`]), and what was published in
/// between is lost. [`close`](Self::close) drops the subscriptions, before the connection
/// closes.
///
/// The hub does not authorize: the stream adapters check `subscribe` before they call
/// it. `JennyServer::feed()` builds it from `server.streams.source`, with the server's
/// authorizer as its [`ScopeTree`] when it has one.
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
    /// The names the source listens for. Held across the source's `listen`, so two first
    /// subscribers of a name make one subscription.
    listening: tokio::sync::Mutex<HashSet<String>>,
}

/// Where the hub's events come from: the in-process bus or NATS, with the fan-out
/// unchanged.
#[async_trait]
trait Source: Send + Sync + 'static {
    /// Start delivering the events named `name` to `feed`, for good.
    async fn listen(&self, name: &str, feed: &MemoryFeed) -> DomainResult<()>;

    /// Stop delivering, and drop whatever the source subscribed.
    async fn close(&self) {}
}

/// Refuse a name that would subscribe to a pattern rather than to one kind.
fn check_name(name: &str, topic: &str) -> DomainResult<()> {
    EventTopic::new(topic)
        .as_routing_key()
        .map(drop)
        .map_err(|e| DomainError::invalid(format!("`{name}` is not an event name: {e}")))
}

/// Registers a [`BusListener`] with the running broker.
type Register = dyn Fn(BusListener) -> anyhow::Result<()> + Send + Sync;

/// The in-process bus: a listener per name, registered through `register`.
struct Bus {
    namespace: String,
    register: Box<Register>,
}

#[async_trait]
impl Source for Bus {
    async fn listen(&self, name: &str, feed: &MemoryFeed) -> DomainResult<()> {
        let topic = format!("{}.{name}", self.namespace);
        check_name(name, &topic)?;
        (self.register)(BusListener {
            topic,
            name: name.to_string(),
            feed: feed.clone(),
        })
        .map_err(|e| DomainError::internal(format!("cannot follow `{name}` on the bus: {e}")))
    }
}

/// NATS: a core subscription per name on `<prefix>.<name>`, each read by a task of its
/// own until [`close`](Source::close).
struct NatsSource {
    nats: Nats,
    /// `<stream>.<namespace>`, what the gateway puts before an event's name.
    prefix: String,
    /// Tells the tasks to unsubscribe; dropped with the hub, which stops them too.
    stop: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Why the NATS source refuses an unauthenticated server.
const UNAUTHENTICATED: &str = "the NATS server does not require authentication, so anyone \
     could publish the `event-resource` and `event-scopes` headers that decide which \
     tenant sees an event; configure NATS users (or a client certificate mapped to one)";

#[async_trait]
impl Source for NatsSource {
    async fn listen(&self, name: &str, feed: &MemoryFeed) -> DomainResult<()> {
        let subject = format!("{}.{name}", self.prefix);
        check_name(name, &subject)?;
        if *self.stop.borrow() {
            return Err(DomainError::internal(format!(
                "cannot follow `{name}` on NATS: the stream hub is closed"
            )));
        }
        let client =
            self.nats.client().await.map_err(|e| {
                DomainError::internal(format!("cannot follow `{name}` on NATS: {e:#}"))
            })?;
        if !client.server_info().auth_required {
            return Err(DomainError::internal(format!(
                "cannot follow `{name}` on NATS: {UNAUTHENTICATED}"
            )));
        }
        // Taken before subscribing, so a reconnect from here on is seen.
        let reconnects = self.nats.inner.reconnects();
        let subscriber = client.subscribe(subject.clone()).await.map_err(|e| {
            DomainError::internal(format!("cannot follow `{name}` on NATS `{subject}`: {e}"))
        })?;
        let task = tokio::spawn(follow(
            subscriber,
            subject,
            name.to_string(),
            feed.clone(),
            reconnects,
            self.stop.subscribe(),
        ));
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(task);
        Ok(())
    }

    async fn close(&self) {
        let _ = self.stop.send(true);
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// Once `stop` says so, or its sender is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Hand what `subscriber` receives to `feed`, filed under `name`, until `stop`.
async fn follow(
    mut subscriber: async_nats::Subscriber,
    subject: String,
    name: String,
    feed: MemoryFeed,
    mut reconnects: watch::Receiver<u64>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            message = subscriber.next() => match message {
                Some(message) => match nats_envelope(&message, &name) {
                    Ok(envelope) => feed.publish(&envelope),
                    Err(reason) => {
                        crate::metrics::feed_dropped(&name, reason);
                        tracing::debug!(subject, reason, "stream hub dropped a NATS message");
                    }
                },
                None => {
                    tracing::debug!(subject, "the NATS connection closed; the stream hub stops following");
                    return;
                }
            },
            Ok(()) = reconnects.changed() => {
                tracing::warn!(
                    subject,
                    "NATS reconnected and the stream hub subscribed again; \
                     events published while it was disconnected were not streamed"
                );
            }
            // Dropping the subscriber unsubscribes without waiting on the connection,
            // which may be reconnecting while the service shuts down.
            () = stopped(&mut stop) => return,
        }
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
            listening: tokio::sync::Mutex::default(),
        }
    }

    /// A hub on NATS, over the service's connection: a core subscription on
    /// `<stream>.<namespace>.<event name>` for each name, the subject a
    /// [`NatsGateway`](crate::nats::NatsGateway) publishing to `stream` from a bus named
    /// `namespace` uses. Wiring is synchronous, so this does not connect: the first
    /// subscribe does, and fails when NATS is unreachable or does not require
    /// authentication ([`Nats::is_authenticated`]).
    ///
    /// Scopes and capacity as [`on_bus`](Self::on_bus).
    ///
    /// ```no_run
    /// # use jenny_messaging::{connection::NatsConnectionConfig, kv::Nats, stream::StreamHub};
    /// let nats = Nats::new(NatsConnectionConfig::new("tls://nats:4222"), "my-notes");
    /// let gateway = nats.gateway("NOTES", "my-notes.*"); // publishes NOTES.my-notes.<name>
    /// let hub = StreamHub::on_nats(&nats, "NOTES", "my-notes");
    /// ```
    pub fn on_nats(nats: &Nats, stream: impl AsRef<str>, namespace: impl AsRef<str>) -> Self {
        Self {
            feed: MemoryFeed::new(),
            source: Arc::new(NatsSource {
                nats: nats.clone(),
                prefix: format!("{}.{}", stream.as_ref(), namespace.as_ref()),
                stop: watch::Sender::new(false),
                tasks: Mutex::default(),
            }),
            listening: tokio::sync::Mutex::default(),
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

    /// Drop the source's subscriptions: on NATS, stop the tasks reading them, whose
    /// subscribers unsubscribe as they are dropped, which the runtime does before the
    /// connection closes. Open feeds get nothing more, and a name not followed yet is
    /// refused from then on. The bus's listeners stop with the broker.
    pub async fn close(&self) {
        self.source.close().await;
    }

    async fn listen(&self, names: &[String]) -> DomainResult<()> {
        let mut listening = self.listening.lock().await;
        for name in names {
            if !listening.contains(name) {
                self.source.listen(name, &self.feed).await?;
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
        self.listen(request.events()).await?;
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
        // One delivery at a time, so one name's events reach the feed in the order they
        // were published: by default topmesys handles as many at once as the inbox
        // holds, and two of them could reach `MemoryFeed::publish` swapped (#243).
        // `handle_event` never waits, so serial handling costs little.
        Subscription::new(self.topic.as_str())
            .with_concurrency(1)
            .into()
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
    read_envelope(
        message
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
        message.content().to_vec(),
        name,
    )
}

/// The envelope a message the gateway forwarded carries, as [`envelope`] reads a bus
/// message, NATS's own headers (`Nats-Msg-Id`, …) left out. Refused, with the reason it is
/// counted under, without an `event-id` that is a UUID or without an `event-name`.
fn nats_envelope(message: &async_nats::Message, name: &str) -> Result<EventEnvelope, &'static str> {
    let Some(headers) = &message.headers else {
        return Err(crate::metrics::NO_EVENT_ID);
    };
    let has_id = headers
        .get(headers::EVENT_ID)
        .is_some_and(|id| uuid::Uuid::parse_str(id.as_str()).is_ok());
    if !has_id {
        return Err(crate::metrics::NO_EVENT_ID);
    }
    if headers.get(headers::EVENT_NAME).is_none() {
        return Err(crate::metrics::NO_EVENT_NAME);
    }
    let pairs = headers.iter().flat_map(|(header, values)| {
        let header: &str = header.as_ref();
        values.iter().map(move |value| (header, value.as_str()))
    });
    Ok(read_envelope(
        pairs.filter(|(header, _)| !header.to_ascii_lowercase().starts_with("nats-")),
        message.payload.to_vec(),
        name,
    ))
}

/// An envelope named `name` with `payload`, from the headers the bus writes.
fn read_envelope<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    payload: Vec<u8>,
    name: &str,
) -> EventEnvelope {
    let mut envelope = EventEnvelope::new(name, payload);
    for (header, value) in headers {
        envelope = match header {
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
            EVENT_RESOURCE => envelope.with_resource(Some(value.to_string())),
            EVENT_SCOPES => envelope.with_scopes(parse_scopes_header(value)),
            _ => envelope.with_header(header, value),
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

    /// #243: one name's events, published back to back from one task with no other
    /// wait between them, reach a subscriber in the order they were published. With the broker's
    /// default concurrency, several deliveries of one topic ran at once and swapped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_names_events_arrive_in_publish_order_on_the_bus() {
        const EVENTS: u32 = 1_000;
        let broker = Arc::new(EventBroker::new(EVENTS as usize).run().unwrap());
        let bus = EventBus::new(broker.get_sender(), "ordered");
        let hub = hub(&broker, "ordered").with_capacity(EVENTS as usize);
        let request =
            FeedRequest::new(["note.updated"], jenny_core::port::FeedFilter::Unfiltered).unwrap();
        let mut feed = hub.subscribe(request, &Context::new()).await.unwrap();

        for n in 0..EVENTS {
            bus.publish(
                EventEnvelope::json("note.updated", &serde_json::json!({ "n": n })).unwrap(),
            )
            .await
            .unwrap();
        }

        let mut received = Vec::with_capacity(EVENTS as usize);
        while received.len() < EVENTS as usize {
            match tokio::time::timeout(std::time::Duration::from_secs(10), feed.next()).await {
                Ok(Some(jenny_core::port::FeedItem::Event { payload, .. })) => {
                    received.push(payload["n"].as_u64().unwrap() as u32);
                }
                other => panic!("expected event #{}, got {other:?}", received.len()),
            }
        }
        if let Some(at) = received.windows(2).position(|pair| pair[0] > pair[1]) {
            let around = &received[at.saturating_sub(4)..(at + 6).min(received.len())];
            panic!("out of order after index {at}: …{around:?}…");
        }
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

    /// A NATS message as the gateway forwards `message`, or with `headers` replaced.
    fn forwarded(message: &EventMessage) -> async_nats::Message {
        async_nats::Message {
            subject: "NOTES.my-notes.note.moved".into(),
            reply: None,
            payload: message.content().clone(),
            headers: Some(crate::nats::nats_headers(message)),
            status: None,
            description: None,
            length: 0,
        }
    }

    fn sent() -> (EventEnvelope, EventMessage) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let bus = EventBus::new(tx, "my-notes");
        let sent = EventEnvelope::new("note.moved", br#"{"id":1}"#.to_vec())
            .correlated_with(&Context::new())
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
        (sent, rx.try_recv().unwrap())
    }

    #[test]
    fn a_forwarded_nats_message_reads_back_into_the_envelope_without_nats_headers() {
        let (sent, message) = sent();
        let read = nats_envelope(&forwarded(&message), "note.moved").unwrap();
        assert_eq!(read.id(), sent.id());
        assert_eq!(read.name(), "note.moved");
        assert_eq!(
            read.timestamp().timestamp_micros(),
            sent.timestamp().timestamp_micros()
        );
        assert_eq!(read.correlation_id(), sent.correlation_id());
        assert_eq!(read.resource(), Some("n-1"));
        assert_eq!(read.scopes(), sent.scopes());
        assert_eq!(
            read.headers().keys().collect::<Vec<_>>(),
            ["tenant"],
            "Nats-Msg-Id is NATS's, not the event's"
        );
        assert_eq!(read.payload(), sent.payload());
    }

    #[test]
    fn a_nats_message_without_an_event_id_or_name_is_refused_with_its_reason() {
        let (_, message) = sent();
        let without = |header: &str| {
            let mut nats = forwarded(&message);
            let mut headers = async_nats::HeaderMap::new();
            for (name, values) in nats.headers.as_ref().unwrap().iter() {
                let name: &str = name.as_ref();
                if name != header {
                    for value in values {
                        headers.append(name, value.as_str());
                    }
                }
            }
            nats.headers = Some(headers);
            nats
        };
        let reason = |message: &async_nats::Message| nats_envelope(message, "note.moved").err();

        assert_eq!(
            reason(&without(headers::EVENT_ID)),
            Some(crate::metrics::NO_EVENT_ID)
        );
        assert_eq!(
            reason(&without(headers::EVENT_NAME)),
            Some(crate::metrics::NO_EVENT_NAME)
        );
        let mut bad_id = without(headers::EVENT_ID);
        bad_id
            .headers
            .as_mut()
            .unwrap()
            .insert(headers::EVENT_ID, "not-a-uuid");
        assert_eq!(reason(&bad_id), Some(crate::metrics::NO_EVENT_ID));
        let mut bare = forwarded(&message);
        bare.headers = None;
        assert_eq!(reason(&bare), Some(crate::metrics::NO_EVENT_ID));
        assert_eq!(
            reason(&without("tenant")),
            None,
            "other headers are optional"
        );
    }
}
