//! Events in, from JetStream: a ticket escalated anywhere becomes a notification.
//!
//! Every event this service raises is committed with its write in the outbox, relayed
//! to the in-process bus, and forwarded by the gateway (`main.rs`) to the stream
//! `applications.helpdesk.events_stream`, as `<stream>.<namespace>.<event name>`. This
//! adapter is a durable pull consumer on that stream, `helpdesk-notifier`, filtered to
//! `ticket.escalated`: whichever replica escalated a ticket, one replica handles it, as
//! `System[helpdesk/events]`.
//!
//! What becomes of a failure is `messaging.inbound`'s to say (`config.yaml`, ADR-006):
//! an internal error (a ticket that no longer loads, a database that is down) is
//! redelivered after `backoff` until `max_deliver`, then terminated, and a copy goes to
//! `dead_letter` with why. An event that cannot be decoded, or whose ticket is gone, is
//! terminated at once, and dead-lettered too.

use jenny::messaging::{MessagingAdapter, SubjectBinding};
use jenny::port::InboundEvent;
use jenny::{Context, DomainError, DomainResult};
use serde::Deserialize;
use uuid::Uuid;

use crate::application::notifications::Notifications;
use crate::domain::event::EscalationReason;
use crate::domain::model::ticket::TicketId;

/// What a `ticket.escalated` event says, as this adapter reads it: its own DTO, not the
/// domain's event, so the two can change apart.
#[derive(Debug, Deserialize)]
pub struct TicketEscalated {
    id: Uuid,
    reason: EscalationReason,
}

// ANCHOR: handler
/// The handler: the event's id, from its envelope, is what makes notifying idempotent.
async fn notify(
    notifications: Notifications,
    event: TicketEscalated,
    cx: Context,
) -> DomainResult<()> {
    let id = cx
        .get::<InboundEvent>()
        .and_then(|inbound| inbound.id)
        .ok_or_else(|| DomainError::invalid("a ticket.escalated event without an event-id"))?;
    notifications
        .escalated(id, TicketId::from_uuid(event.id), event.reason, &cx)
        .await
}
// ANCHOR_END: handler

// ANCHOR: consumer
/// The consumer of `<stream>.<namespace>.ticket.escalated` on `stream`.
pub fn escalations(
    notifications: Notifications,
    stream: &str,
    namespace: &str,
) -> anyhow::Result<MessagingAdapter> {
    Ok(
        MessagingAdapter::new("notifier", format!("{stream}.{namespace}.ticket"))?
            .describe("tells a team when one of its tickets is escalated")
            .stream(stream)
            .on(
                SubjectBinding::new("escalated").with_description("notify the team's agents"),
                move |event: TicketEscalated, cx: Context| notify(notifications.clone(), event, cx),
            ),
    )
}
// ANCHOR_END: consumer
