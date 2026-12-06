//! The driven side of event publishing.
//!
//! The simplest thing that satisfies the [`EventPublisher`] port. Enabling the
//! `messaging` feature swaps this for the runtime's in-process bus, where one publish
//! fans out to many independent listeners — and the application layer cannot tell the
//! difference, because it only ever sees the port.

use async_trait::async_trait;
use jenny::{EventEnvelope, EventPublisher, PublishError};

#[derive(Debug, Default)]
pub struct EventLog;

#[async_trait]
impl EventPublisher for EventLog {
    async fn publish(&self, event: EventEnvelope) -> Result<(), PublishError> {
        tracing::info!(
            event = event.name(),
            at = %event.timestamp(),
            payload = %String::from_utf8_lossy(event.payload()),
            "domain event"
        );
        Ok(())
    }
}
