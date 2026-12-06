//! Outbound ports the domain owns.
//!
//! Products are found by id or listed, so jenny's [`Store`] is their whole port. Orders
//! are also asked something no generic store can answer: which unpaid ones are old. So
//! that question goes on a port of the domain's own, which extends `Store` (ADR-012),
//! and `adapter/outbound/orders.rs` answers it with a query of its own.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jenny::{DomainResult, Store};

use super::model::order::{Order, OrderId};
use super::model::product::Product;

/// Where products live.
pub type ProductStore = dyn Store<Product>;

/// Where orders live, and what the shop asks of them besides id and listing.
#[async_trait]
pub trait OrderRepository: Store<Order> {
    /// The orders still unpaid that were placed before `cutoff`, oldest first.
    async fn unpaid_placed_before(&self, cutoff: DateTime<Utc>) -> DomainResult<Vec<OrderId>>;
}
