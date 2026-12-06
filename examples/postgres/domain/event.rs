//! What happened to an order. Definitions only: nothing here knows about a bus or an
//! outbox.

use jenny::DomainEvent;
use serde::Serialize;

use super::model::order::{Line, OrderId};

/// An order was placed. Published as `order.placed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "order.placed")]
pub struct OrderPlaced {
    pub id: OrderId,
    pub lines: Vec<Line>,
    pub total_cents: u64,
}

/// An order was paid. Published as `order.paid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "order.paid")]
pub struct OrderPaid {
    pub id: OrderId,
}

/// An unpaid order was cancelled for being old. Published as `order.cancelled`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "order.cancelled")]
pub struct OrderCancelled {
    pub id: OrderId,
}
