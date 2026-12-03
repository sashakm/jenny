//! `StreamHub::on_nats` (ADR-022): the feed contract over what a `NatsGateway` forwards,
//! every replica's hub seeing every event once, a reconnect resubscribing, and a NATS
//! that does not require authentication refused.
//!
//! Needs `JENNY_TEST_NATS_TLS_URL` and `JENNY_TEST_NATS_TLS_DIR` (the authenticated
//! NATS `just test-nats` starts), and `JENNY_TEST_NATS_URL` for the refusal. Without them
//! the tests say so and pass, except under `CI`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream;
use async_trait::async_trait;
use futures::StreamExt;
use jenny_core::domain::{DomainError, DomainResult, ScopeId};
use jenny_core::port::outbound::{EventEnvelope, EventPublisher, PublishError};
use jenny_core::port::{Context, EventFeed, Feed, FeedFilter, FeedItem, FeedRequest};
use jenny_core::testing::feed::{UnderTest, conformance};
use jenny_messaging::connection::NatsTlsConfig;
use jenny_messaging::kv::Nats;
use jenny_messaging::nats::NatsGateway;
use jenny_messaging::{EventBus, NatsConnectionConfig, StreamHub};
use tokio::sync::{Mutex, mpsc};
use topmesys::EventMessage;

/// The authenticated server's URL and the certificates' directory, or `None` to skip.
fn tls_server() -> Option<(String, PathBuf)> {
    match (
        std::env::var("JENNY_TEST_NATS_TLS_URL"),
        std::env::var("JENNY_TEST_NATS_TLS_DIR"),
    ) {
        (Ok(url), Ok(dir)) => Some((url, PathBuf::from(dir))),
        _ if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_NATS_TLS_URL and JENNY_TEST_NATS_TLS_DIR must be set in CI")
        }
        _ => {
            eprintln!("skipping: JENNY_TEST_NATS_TLS_URL / JENNY_TEST_NATS_TLS_DIR are not set");
            None
        }
    }
}

fn plain_server() -> Option<String> {
    match std::env::var("JENNY_TEST_NATS_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_NATS_URL must be set in CI")
        }
        Err(_) => {
            eprintln!("skipping: JENNY_TEST_NATS_URL is not set");
            None
        }
    }
}

/// A connection to the authenticated server, as the user its client certificate maps to.
fn authenticated(url: &str, dir: &std::path::Path, prefix: &str) -> Nats {
    let mut config = NatsConnectionConfig::new(url);
    config.tls = Some(NatsTlsConfig {
        ca: Some(dir.join("ca.crt")),
        cert: Some(dir.join("client-a.crt")),
        key: Some(dir.join("client-a.key")),
        ..NatsTlsConfig::default()
    });
    Nats::new(config, prefix)
}

fn unique(tag: &str) -> String {
    format!("{tag}{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

/// A JetStream stream named `stream` capturing `<stream>.>`, what a gateway to it needs.
async fn create_stream(nats: &Nats, stream: &str) -> jetstream::Context {
    let jetstream = jetstream::new(nats.client().await.unwrap());
    jetstream
        .create_stream(jetstream::stream::Config {
            name: stream.to_string(),
            subjects: vec![format!("{stream}.>")],
            ..Default::default()
        })
        .await
        .unwrap();
    jetstream
}

/// Publishes as the service does with a gateway: onto a bus named `namespace`, whose
/// message the gateway forwards to JetStream, one at a time and in order.
struct Forwarding {
    bus: EventBus,
    messages: Mutex<mpsc::Receiver<EventMessage>>,
    gateway: NatsGateway,
}

impl Forwarding {
    fn new(nats: &Nats, stream: &str, namespace: &str) -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            bus: EventBus::new(tx, namespace),
            messages: Mutex::new(rx),
            gateway: nats.gateway(stream, format!("{namespace}.*").as_str()),
        }
    }
}

#[async_trait]
impl EventPublisher for Forwarding {
    async fn publish(&self, event: EventEnvelope) -> Result<(), PublishError> {
        let mut messages = self.messages.lock().await;
        self.bus.publish(event).await?;
        let message = messages.recv().await.expect("the bus's message");
        self.gateway
            .publish_to_stream(&message)
            .await
            .map_err(|e| PublishError::transport(e.to_string()))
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

#[tokio::test(flavor = "multi_thread")]
async fn the_hub_keeps_the_feed_contract_on_what_the_gateway_forwards() {
    let Some((url, dir)) = tls_server() else {
        return;
    };
    let stream = unique("FEED");
    let nats = authenticated(&url, &dir, "feed");
    let jetstream = create_stream(&nats, &stream).await;
    let n = std::sync::atomic::AtomicUsize::new(0);
    conformance(4, |tree| {
        // A namespace each, so one run's subscriptions never see another's events.
        let namespace = format!("hub{}", n.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        let publisher = Forwarding::new(&nats, &stream, &namespace);
        let hub = Arc::new(
            StreamHub::on_nats(&nats, &stream, &namespace)
                .with_scope_tree(tree)
                .with_capacity(4),
        );
        async move {
            let counted = hub.clone();
            UnderTest::new(Shared(hub), publisher, move || counted.subscribers())
        }
    })
    .await;
    jetstream.delete_stream(&stream).await.unwrap();
    nats.close().await;
}

fn scope(id: &str) -> ScopeId {
    ScopeId::new(id).unwrap()
}

async fn follow(hub: &StreamHub, filter: FeedFilter) -> Feed {
    hub.subscribe(
        FeedRequest::new(["note.moved"], filter).unwrap(),
        &Context::new(),
    )
    .await
    .unwrap()
}

/// The next item: an event numbered `n`, about `n-<n>`, in the scope it was raised in.
async fn gets(feed: &mut Feed, n: u64, in_scope: &str) {
    match tokio::time::timeout(Duration::from_secs(10), feed.next()).await {
        Ok(Some(FeedItem::Event {
            payload,
            resource,
            scopes,
            ..
        })) => {
            assert_eq!(payload["n"], n, "{payload}");
            assert_eq!(resource, Some(format!("n-{n}")));
            assert_eq!(scopes, [scope(in_scope)]);
        }
        other => panic!("expected event {n}, got {other:?}"),
    }
}

/// Nothing more arrives for a while.
async fn nothing_more(feed: &mut Feed) {
    let next = tokio::time::timeout(Duration::from_millis(500), feed.next()).await;
    assert!(next.is_err(), "nothing more, got {next:?}");
}

fn moved(n: u64, in_scope: &str) -> EventEnvelope {
    EventEnvelope::json("note.moved", &serde_json::json!({ "n": n }))
        .unwrap()
        .with_resource(Some(format!("n-{n}")))
        .with_scopes([scope(in_scope)])
}

#[tokio::test(flavor = "multi_thread")]
async fn every_replica_sees_each_forwarded_event_once_and_again_after_a_reconnect() {
    let Some((url, dir)) = tls_server() else {
        return;
    };
    let stream = unique("REPLICAS");
    let namespace = "replicas";
    // Two replicas: a connection, a gateway and a hub each.
    let (nats_a, nats_b) = (
        authenticated(&url, &dir, namespace),
        authenticated(&url, &dir, namespace),
    );
    let jetstream = create_stream(&nats_a, &stream).await;
    let on_a = Forwarding::new(&nats_a, &stream, namespace);
    let hub_a = StreamHub::on_nats(&nats_a, &stream, namespace);
    let hub_b = StreamHub::on_nats(&nats_b, &stream, namespace);
    let mut all_a = follow(&hub_a, FeedFilter::Unfiltered).await;
    let mut all_b = follow(&hub_b, FeedFilter::Unfiltered).await;
    let mut acme_b = follow(&hub_b, FeedFilter::Scope(scope("acme"))).await;

    on_a.publish(moved(1, "globex")).await.unwrap();
    on_a.publish(moved(2, "acme")).await.unwrap();
    for feed in [&mut all_a, &mut all_b] {
        gets(feed, 1, "globex").await;
        gets(feed, 2, "acme").await;
        nothing_more(feed).await;
    }
    gets(&mut acme_b, 2, "acme").await;
    nothing_more(&mut acme_b).await;

    // B loses its connection; its open feeds stay open and receive again once the
    // client has subscribed anew. What is published in between is lost (at most once),
    // so publish until B sees one.
    let client_b = nats_b.client().await.unwrap();
    let connects = |client: &async_nats::Client| {
        client
            .statistics()
            .connects
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    let before = connects(&client_b);
    client_b.force_reconnect().await.unwrap();
    // `force_reconnect` only asks: wait until B has connected again, then flush, which
    // goes out after the subscriptions the client renewed on that connect.
    let reconnected = tokio::time::Instant::now() + Duration::from_secs(15);
    while connects(&client_b) == before {
        assert!(tokio::time::Instant::now() < reconnected, "B reconnects");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    client_b.flush().await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut n = 2;
    let seen = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "B never received again"
        );
        n += 1;
        on_a.publish(moved(n, "acme")).await.unwrap();
        gets(&mut all_a, n, "acme").await;
        if let Ok(item) = tokio::time::timeout(Duration::from_millis(300), all_b.next()).await {
            break item;
        }
    };
    let Some(FeedItem::Event { payload, .. }) = seen else {
        panic!("expected an event, got {seen:?}");
    };
    // Late, it may be an earlier one; then the rest follow in order.
    let first = payload["n"].as_u64().unwrap();
    for k in first + 1..=n {
        gets(&mut all_b, k, "acme").await;
    }
    nothing_more(&mut all_b).await;
    // The scope-filtered feed on B saw the same ones.
    for k in first..=n {
        gets(&mut acme_b, k, "acme").await;
    }

    // Closed, B's hub gets nothing more, and A's is not affected.
    hub_b.close().await;
    on_a.publish(moved(n + 1, "acme")).await.unwrap();
    gets(&mut all_a, n + 1, "acme").await;
    nothing_more(&mut all_b).await;
    let err = hub_b
        .subscribe(
            FeedRequest::new(["note.created"], FeedFilter::Unfiltered).unwrap(),
            &Context::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("closed"), "{err}");

    jetstream.delete_stream(&stream).await.unwrap();
    nats_a.close().await;
    nats_b.close().await;
}

#[tokio::test]
async fn a_nats_that_does_not_require_authentication_is_refused() {
    let Some(url) = plain_server() else {
        return;
    };
    let nats = Nats::new(NatsConnectionConfig::new(url), "open");
    let hub = StreamHub::on_nats(&nats, "OPEN", "open");
    let err = hub
        .subscribe(
            FeedRequest::new(["note.moved"], FeedFilter::Unfiltered).unwrap(),
            &Context::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Internal { .. }), "{err}");
    assert!(
        err.to_string().contains("does not require authentication"),
        "{err}"
    );
    assert_eq!(hub.subscribers(), 0);
    nats.close().await;
}
