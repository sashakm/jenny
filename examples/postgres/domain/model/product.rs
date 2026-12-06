//! A product: a name, a price and how many are in stock.
//!
//! Its shape is fixed and other tools read it (a stock report, a price export), so it is
//! kept in a table with a column per field (`main.rs`). Nothing here says so: the
//! aggregate is the same plain serde type as one kept in a `jsonb` document.

use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::order::{Line, Quantity};

/// A product's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProductId(Uuid);

impl ProductId {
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

impl std::fmt::Display for ProductId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A product's name: not blank, at most [`MAX_LEN`](Self::MAX_LEN) characters. It
/// deserialises through [`new`](Self::new), so a stored blank name fails to load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProductName(String);

impl ProductName {
    pub const MAX_LEN: usize = 120;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::invalid("name must not be empty"));
        }
        if trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "name must be at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ProductName {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<ProductName> for String {
    fn from(name: ProductName) -> Self {
        name.0
    }
}

impl std::fmt::Display for ProductName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The aggregate. Each field is a column of the `products` table, named the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Product {
    id: ProductId,
    name: ProductName,
    price_cents: u32,
    stock: u32,
}

impl Product {
    pub fn new(name: ProductName, price_cents: u32, stock: u32) -> Self {
        Self {
            id: ProductId::generate(),
            name,
            price_cents,
            stock,
        }
    }

    pub fn id(&self) -> ProductId {
        self.id
    }

    pub fn name(&self) -> &ProductName {
        &self.name
    }

    pub fn price_cents(&self) -> u32 {
        self.price_cents
    }

    pub fn stock(&self) -> u32 {
        self.stock
    }

    /// An order line of `quantity` of this product, at its current price.
    ///
    /// More than are in stock is a conflict with the product's current state (409), not
    /// a malformed request: the same order may succeed once the stock is refilled. The
    /// stock is checked, not taken: taking it would be a write to a second aggregate,
    /// beside the order's own, and this example keeps to one write per request.
    pub fn line(&self, quantity: Quantity) -> DomainResult<Line> {
        if quantity.get() > self.stock {
            return Err(DomainError::conflict(format!(
                "only {} of `{}` in stock",
                self.stock, self.name
            )));
        }
        Ok(Line {
            product: self.id,
            quantity,
            unit_price_cents: self.price_cents,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn teapot(stock: u32) -> Product {
        Product::new(ProductName::new("Teapot").unwrap(), 2_500, stock)
    }

    #[test]
    fn a_name_is_trimmed_and_must_carry_something() {
        assert_eq!(ProductName::new("  Teapot ").unwrap().as_str(), "Teapot");
        assert!(ProductName::new("   ").is_err());
        assert!(ProductName::new("x".repeat(ProductName::MAX_LEN + 1)).is_err());
    }

    #[test]
    fn a_line_takes_the_current_price() {
        let product = teapot(3);
        let line = product.line(Quantity::new(3).unwrap()).unwrap();
        assert_eq!(line.product, product.id());
        assert_eq!(line.unit_price_cents, 2_500);
    }

    #[test]
    fn more_than_in_stock_is_a_conflict() {
        let err = teapot(3).line(Quantity::new(4).unwrap()).unwrap_err();
        assert!(matches!(err, DomainError::Conflict { .. }), "{err}");
        assert!(err.to_string().contains("only 3"), "{err}");
    }
}
