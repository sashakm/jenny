//! The product use cases.

use std::sync::Arc;

use jenny::{Context, Criteria, DomainResult, Loaded, StoreExt, use_cases};

use crate::domain::model::product::{Product, ProductId, ProductName};
use crate::domain::port::ProductStore;

/// A product to add to the catalogue.
pub struct AddProduct {
    pub name: ProductName,
    pub price_cents: u32,
    pub stock: u32,
}

/// Everything the shop does with products.
#[derive(Clone)]
pub struct Products {
    store: Arc<ProductStore>,
}

#[use_cases]
impl Products {
    pub fn new(store: Arc<ProductStore>) -> Self {
        Self { store }
    }

    /// Adding a product raises nothing, so it is a plain insert.
    pub async fn add(&self, cmd: AddProduct, _cx: &Context) -> DomainResult<ProductId> {
        let product = Product::new(cmd.name, cmd.price_cents, cmd.stock);
        let id = product.id();
        self.store.insert(product).await?;
        Ok(id)
    }

    /// Filtering and sorting happen in the database, on the columns `main.rs` allows.
    pub async fn list(&self, criteria: &Criteria, _cx: &Context) -> DomainResult<Vec<Product>> {
        self.store.list(criteria).await
    }

    pub async fn fetch(&self, id: ProductId, _cx: &Context) -> DomainResult<Loaded<Product>> {
        self.store.load(&id).await
    }
}
