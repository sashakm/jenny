//! The order use cases.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use jenny::{Context, Criteria, DomainError, DomainResult, Events, Loaded, StoreExt, use_cases};

use crate::domain::model::order::{Order, OrderId, Quantity};
use crate::domain::model::product::ProductId;
use crate::domain::port::{OrderRepository, ProductStore};

/// An order to place: which products, how many of each.
pub struct PlaceOrder {
    pub lines: Vec<(ProductId, Quantity)>,
}

/// Everything the shop does with orders.
#[derive(Clone)]
pub struct Orders {
    orders: Arc<dyn OrderRepository>,
    products: Arc<ProductStore>,
    events: Events,
}

#[use_cases]
impl Orders {
    pub fn new(
        orders: Arc<dyn OrderRepository>,
        products: Arc<ProductStore>,
        events: Events,
    ) -> Self {
        Self {
            orders,
            products,
            events,
        }
    }

    /// Price each line at its product and check the stock, then store the order with
    /// `order.placed`. With the outbox, the order and its event are one transaction:
    /// both are committed, or neither.
    pub async fn place(&self, cmd: PlaceOrder, cx: &Context) -> DomainResult<OrderId> {
        let mut lines = Vec::with_capacity(cmd.lines.len());
        for (id, quantity) in cmd.lines {
            let product = self
                .products
                .find(&id)
                .await?
                .ok_or_else(|| DomainError::invalid(format!("there is no product `{id}`")))?;
            lines.push(product.line(quantity)?);
        }
        let (order, placed) = Order::place(lines, Utc::now())?;
        let order = self
            .orders
            .add(order, placed)
            .raising(&self.events, cx)
            .await?;
        Ok(order.id())
    }

    pub async fn list(&self, criteria: &Criteria, _cx: &Context) -> DomainResult<Vec<Order>> {
        self.orders.list(criteria).await
    }

    pub async fn fetch(&self, id: OrderId, _cx: &Context) -> DomainResult<Loaded<Order>> {
        self.orders.load(&id).await
    }

    pub async fn pay(&self, id: OrderId, cx: &Context) -> DomainResult<()> {
        self.orders
            .change(&id, Order::pay)
            .raising(&self.events, cx)
            .await?;
        Ok(())
    }

    /// Cancel every order still unpaid that was placed before `placed_before`, each
    /// with its `order.cancelled`, and say how many.
    ///
    /// The order is read again for each change, and the domain checks again: one paid
    /// since the query is a conflict, left as it is. Running twice cancels nothing more.
    pub async fn cancel_unpaid(
        &self,
        placed_before: DateTime<Utc>,
        cx: &Context,
    ) -> DomainResult<usize> {
        let mut cancelled = 0;
        for id in self.orders.unpaid_placed_before(placed_before).await? {
            let change = self
                .orders
                .change(&id, |order| order.cancel_unpaid(placed_before))
                .raising(&self.events, cx)
                .await;
            match change {
                Ok(_) => cancelled += 1,
                Err(DomainError::Conflict { .. } | DomainError::NotFound) => {}
                Err(other) => return Err(other),
            }
        }
        Ok(cancelled)
    }
}
