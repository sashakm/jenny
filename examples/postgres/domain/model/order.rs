//! An order: lines of a product and a quantity, placed, then paid or cancelled.
//!
//! Its shape grows with the code (a delivery address, a discount, a note to the
//! warehouse), and nothing outside the service reads it, so it is kept as one `jsonb`
//! document (`main.rs`): adding a field is a change here, never a migration.

use chrono::{DateTime, Utc};
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::product::ProductId;
use crate::domain::event::{OrderCancelled, OrderPaid, OrderPlaced};

/// An order's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderId(Uuid);

impl OrderId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for OrderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// How many of a product a line orders: from 1 to [`MAX`](Self::MAX).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Quantity(u32);

impl Quantity {
    pub const MAX: u32 = 100;

    pub fn new(quantity: u32) -> DomainResult<Self> {
        if !(1..=Self::MAX).contains(&quantity) {
            return Err(DomainError::invalid(format!(
                "quantity must be from 1 to {}",
                Self::MAX
            )));
        }
        Ok(Self(quantity))
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for Quantity {
    type Error = DomainError;

    fn try_from(quantity: u32) -> DomainResult<Self> {
        Self::new(quantity)
    }
}

impl From<Quantity> for u32 {
    fn from(quantity: Quantity) -> Self {
        quantity.0
    }
}

/// One line of an order, priced when it was placed. The use case makes each with
/// [`Product::line`](super::product::Product::line), which checks the stock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub product: ProductId,
    pub quantity: Quantity,
    pub unit_price_cents: u32,
}

/// Where an order is. Stored and listed as `placed`, `paid` or `cancelled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Placed,
    Paid,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Placed => "placed",
            Status::Paid => "paid",
            Status::Cancelled => "cancelled",
        }
    }
}

/// The aggregate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Order {
    id: OrderId,
    lines: Vec<Line>,
    status: Status,
    placed_at: DateTime<Utc>,
}

impl Order {
    /// Place an order at `now`, with the event that says so.
    ///
    /// It needs a line, and each product once: two lines of one product would each
    /// pass the stock check that their sum fails.
    pub fn place(lines: Vec<Line>, now: DateTime<Utc>) -> DomainResult<(Self, OrderPlaced)> {
        if lines.is_empty() {
            return Err(DomainError::invalid("an order needs at least one line"));
        }
        for (i, line) in lines.iter().enumerate() {
            if lines[..i].iter().any(|other| other.product == line.product) {
                return Err(DomainError::invalid(format!(
                    "product `{}` is on more than one line; order it once",
                    line.product
                )));
            }
        }
        let order = Self {
            id: OrderId::generate(),
            lines,
            status: Status::Placed,
            placed_at: now,
        };
        let placed = OrderPlaced {
            id: order.id,
            lines: order.lines.clone(),
            total_cents: order.total_cents(),
        };
        Ok((order, placed))
    }

    pub fn id(&self) -> OrderId {
        self.id
    }

    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn placed_at(&self) -> DateTime<Utc> {
        self.placed_at
    }

    pub fn total_cents(&self) -> u64 {
        self.lines
            .iter()
            .map(|line| u64::from(line.quantity.get()) * u64::from(line.unit_price_cents))
            .sum()
    }

    /// Pay. Only a placed order can be: paying twice, or paying a cancelled order, is a
    /// conflict.
    pub fn pay(&mut self) -> DomainResult<OrderPaid> {
        match self.status {
            Status::Placed => {
                self.status = Status::Paid;
                Ok(OrderPaid { id: self.id })
            }
            Status::Paid => Err(DomainError::conflict("the order is paid already")),
            Status::Cancelled => Err(DomainError::conflict("the order was cancelled")),
        }
    }

    /// Cancel, because it was placed before `placed_before` and is still unpaid.
    ///
    /// Checked here again, not only in the query that found the order: it may have been
    /// paid since, and then this is a conflict and the order stays as it is.
    pub fn cancel_unpaid(&mut self, placed_before: DateTime<Utc>) -> DomainResult<OrderCancelled> {
        if self.status != Status::Placed {
            return Err(DomainError::conflict(format!(
                "the order is {}, not unpaid",
                self.status.as_str()
            )));
        }
        if self.placed_at >= placed_before {
            return Err(DomainError::conflict(
                "the order is not old enough to cancel",
            ));
        }
        self.status = Status::Cancelled;
        Ok(OrderCancelled { id: self.id })
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn line(quantity: u32) -> Line {
        Line {
            product: ProductId::generate(),
            quantity: Quantity::new(quantity).unwrap(),
            unit_price_cents: 250,
        }
    }

    #[test]
    fn a_quantity_is_bounded() {
        assert!(Quantity::new(0).is_err());
        assert!(Quantity::new(Quantity::MAX).is_ok());
        assert!(Quantity::new(Quantity::MAX + 1).is_err());
    }

    #[test]
    fn placing_raises_what_was_ordered_and_its_total() {
        let (order, placed) = Order::place(vec![line(2), line(3)], Utc::now()).unwrap();
        assert_eq!(order.status(), Status::Placed);
        assert_eq!(placed.id, order.id());
        assert_eq!(placed.total_cents, 1_250);
    }

    #[test]
    fn an_order_needs_a_line_and_each_product_once() {
        assert!(Order::place(vec![], Utc::now()).is_err());
        let twice = line(1);
        let err = Order::place(vec![twice.clone(), twice], Utc::now()).unwrap_err();
        assert!(err.to_string().contains("more than one line"), "{err}");
    }

    #[test]
    fn an_order_is_paid_once() {
        let (mut order, _) = Order::place(vec![line(1)], Utc::now()).unwrap();
        order.pay().unwrap();
        assert_eq!(order.status(), Status::Paid);
        assert!(matches!(order.pay(), Err(DomainError::Conflict { .. })));
    }

    #[test]
    fn only_an_old_unpaid_order_is_cancelled() {
        let now = Utc::now();
        let (mut order, _) = Order::place(vec![line(1)], now).unwrap();
        assert!(
            order.cancel_unpaid(now).is_err(),
            "not older than the cutoff"
        );
        order.cancel_unpaid(now + Duration::minutes(1)).unwrap();
        assert_eq!(order.status(), Status::Cancelled);
        assert!(order.pay().is_err());

        let (mut paid, _) = Order::place(vec![line(1)], now).unwrap();
        paid.pay().unwrap();
        assert!(paid.cancel_unpaid(now + Duration::minutes(1)).is_err());
    }

    #[test]
    fn a_status_is_stored_in_lower_case() {
        let (order, _) = Order::place(vec![line(1)], Utc::now()).unwrap();
        let stored = serde_json::to_value(&order).unwrap();
        assert_eq!(stored["status"], "placed");
        let mut stored = stored;
        stored["lines"][0]["quantity"] = 0.into();
        assert!(serde_json::from_value::<Order>(stored).is_err());
    }
}
