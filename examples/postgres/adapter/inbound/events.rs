//! Events in, from the in-process bus.
//!
//! The outbox relay forwards each committed `order.placed` to the bus a moment after
//! the request, and this handler receives it as `System[shop/events]`. Delivery is at
//! least once (ADR-016): after a crash between publishing and deleting its row, an
//! event comes again, with the same envelope id. What this handler does is safe to
//! repeat: a log line, and a count that is a rate rather than a ledger.

use std::sync::LazyLock;

use jenny::{Context, DomainResult, metrics};
use serde::Deserialize;
use uuid::Uuid;

/// Orders placed, as the bus delivered them. Under the service's meter, so it is
/// `shop.orders.placed` on the metrics endpoint with a telemetry backend.
static PLACED: LazyLock<metrics::Counter> = LazyLock::new(|| {
    metrics::counter("shop.orders.placed", "{order}")
        .description("Orders placed, counted as their events arrive on the bus")
        .build()
});

/// What an `order.placed` event says, as this adapter reads it.
#[derive(Debug, Deserialize)]
pub struct OrderPlaced {
    id: Uuid,
    total_cents: u64,
}

/// On the bus: count the order and log it.
pub async fn count_placed(event: OrderPlaced, cx: Context) -> DomainResult<()> {
    tracing::info!(
        order = %event.id,
        total_cents = event.total_cents,
        handled_by = %cx.require_principal()?,
        request_id = %cx.request_id(),
        "order placed"
    );
    PLACED.add::<&'static str>(1, &[]);
    Ok(())
}
