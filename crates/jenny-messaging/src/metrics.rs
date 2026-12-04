//! Event metrics: what was published and delivered, and which handlers failed.
//!
//! Labelled `jenny.event.name` and `jenny.events.source` (`bus` or `jetstream`). An
//! event's name is a constant of the code that raised it; on JetStream, where another
//! service's publisher wrote the headers, a delivery is labelled with the subject the
//! handler was bound to instead, which configuration fixes.
//!
//! A bus handler counts an event it gives up on while unavailable (`jenny.events.dropped`,
//! with a fixed `reason`: `retries_exhausted`, `retries_full` or `shutdown`).
//!
//! The stream hub's NATS source counts what it drops (`jenny.feed.dropped`), labelled
//! with the name it subscribed under and a fixed `reason`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::LazyLock;

use jenny_core::metrics::{Counter, framework};
use tracing::Instrument as _;

use crate::inbound::Outcome;

pub(crate) const BUS: &str = "bus";
pub(crate) const JETSTREAM: &str = "jetstream";

static PUBLISHED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.events.published", "{event}")
        .description("Events published, by name and where to")
        .build()
});
static DELIVERED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.events.delivered", "{event}")
        .description("Events handed to a handler, retries included, by name and source")
        .build()
});
static FAILURES: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.events.handler_failures", "{event}")
        .description("Deliveries whose handler failed or could not decode the event")
        .build()
});

static DROPPED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.events.dropped", "{event}")
        .description(
            "Bus events given up on while their handler was unavailable, by name and reason",
        )
        .build()
});

/// Why a bus handler gave up on an event: still unavailable after `max_deliver` calls.
pub(crate) const RETRIES_EXHAUSTED: &str = "retries_exhausted";
/// Why a bus handler gave up on an event: still unavailable when the drain deadline passed.
pub(crate) const SHUTDOWN: &str = "shutdown";
/// Why a bus handler gave up on an event: too many others already wait for a retry.
pub(crate) const RETRIES_FULL: &str = "retries_full";

/// Count an event a handler gave up on, labelled like a delivery plus a fixed `reason`.
pub(crate) fn dropped(source: &'static str, event: &str, reason: &'static str) {
    let [name, source] = labels(source, event);
    DROPPED.add(1, &[name, source, ("reason", Cow::Borrowed(reason))]);
}

static FEED_DROPPED: LazyLock<Counter> = LazyLock::new(|| {
    framework::counter("jenny.feed.dropped", "{message}")
        .description("NATS messages the stream hub dropped, by event name and reason")
        .build()
});

/// Why the stream hub's NATS source dropped a message: no usable `event-id`.
pub(crate) const NO_EVENT_ID: &str = "no_event_id";
/// Why the stream hub's NATS source dropped a message: no `event-name`.
pub(crate) const NO_EVENT_NAME: &str = "no_event_name";

/// Count a message the stream hub's NATS source dropped. `event` is the name it was
/// subscribed under, from the code that asked for the feed, never the message's header.
pub(crate) fn feed_dropped(event: &str, reason: &'static str) {
    FEED_DROPPED.add(
        1,
        &[
            ("jenny.event.name", Cow::Owned(event.to_string())),
            ("reason", Cow::Borrowed(reason)),
        ],
    );
}

fn labels(source: &'static str, event: &str) -> [(&'static str, Cow<'static, str>); 2] {
    [
        ("jenny.event.name", Cow::Owned(event.to_string())),
        ("jenny.events.source", Cow::Borrowed(source)),
    ]
}

pub(crate) fn published(source: &'static str, event: &str) {
    PUBLISHED.add(1, &labels(source, event));
}

/// Run one delivery inside its span, and count it and, if it failed, its failure.
///
/// The span continues the trace in the message's `traceparent`, when it has one
/// (ADR-026), so the handler's spans join the trace of the request that raised it.
pub(crate) async fn delivery(
    source: &'static str,
    event: &str,
    headers: &BTreeMap<String, String>,
    handling: impl Future<Output = Outcome>,
) -> Outcome {
    let span = tracing::debug_span!(
        "event.delivery",
        otel.name = %format_args!("process {event}"),
        jenny.event.name = event,
        jenny.events.source = source,
        outcome = tracing::field::Empty,
    );
    jenny_core::trace::continue_from(&span, |name| headers.get(name).map(String::as_str));
    let outcome = handling.instrument(span.clone()).await;
    let labels = labels(source, event);
    DELIVERED.add(1, &labels);
    span.record(
        "outcome",
        match &outcome {
            Outcome::Handled => "ok",
            Outcome::Undecodable(_) => "undecodable",
            Outcome::Failed(error) => error.kind(),
        },
    );
    if !matches!(outcome, Outcome::Handled) {
        FAILURES.add(1, &labels);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::domain::DomainError;
    use jenny_core::port::outbound::{EventEnvelope, EventPublisher};
    use jenny_core::testing::metrics::recording;

    #[tokio::test]
    async fn the_bus_counts_what_it_published_by_name() {
        let recording = recording();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let bus = crate::EventBus::new(tx, "metrics-test");
        bus.publish(EventEnvelope::new("metrics.one", b"{}".to_vec()))
            .await
            .unwrap();
        bus.publish_all(vec![
            EventEnvelope::new("metrics.two", b"{}".to_vec()),
            EventEnvelope::new("metrics.two", b"{}".to_vec()),
        ])
        .await
        .unwrap();
        let points: Vec<_> = recording
            .points("jenny.events.published")
            .into_iter()
            .filter(|p| {
                p.attribute("jenny.event.name")
                    .is_some_and(|n| n.starts_with("metrics."))
            })
            .collect();
        assert_eq!(points.len(), 3);
        for point in &points {
            assert_eq!(point.keys(), ["jenny.event.name", "jenny.events.source"]);
            assert_eq!(point.attribute("jenny.events.source"), Some("bus"));
        }
    }

    #[test]
    fn a_dropped_feed_message_counts_by_name_and_reason() {
        let recording = recording();
        feed_dropped("metrics.dropped", NO_EVENT_ID);
        feed_dropped("metrics.dropped", NO_EVENT_NAME);
        let points: Vec<_> = recording
            .points("jenny.feed.dropped")
            .into_iter()
            .filter(|p| p.attribute("jenny.event.name") == Some("metrics.dropped"))
            .collect();
        assert_eq!(points.len(), 2);
        for point in &points {
            assert_eq!(point.keys(), ["jenny.event.name", "reason"]);
        }
        let mut reasons: Vec<_> = points
            .iter()
            .filter_map(|p| p.attribute("reason"))
            .collect();
        reasons.sort_unstable();
        assert_eq!(reasons, ["no_event_id", "no_event_name"]);
    }

    #[tokio::test]
    async fn a_delivery_counts_and_so_does_its_failure() {
        let recording = recording();
        delivery(BUS, "metrics.delivered", &BTreeMap::new(), async {
            Outcome::Handled
        })
        .await;
        delivery(BUS, "metrics.delivered", &BTreeMap::new(), async {
            Outcome::Failed(DomainError::internal("no"))
        })
        .await;
        delivery(BUS, "metrics.delivered", &BTreeMap::new(), async {
            Outcome::Undecodable("garbage".into())
        })
        .await;
        let ours = |name: &str| {
            recording
                .points(name)
                .into_iter()
                .filter(|p| p.attribute("jenny.event.name") == Some("metrics.delivered"))
                .inspect(|p| assert_eq!(p.keys(), ["jenny.event.name", "jenny.events.source"]))
                .count()
        };
        assert_eq!(ours("jenny.events.delivered"), 3);
        assert_eq!(ours("jenny.events.handler_failures"), 2);
    }
}
