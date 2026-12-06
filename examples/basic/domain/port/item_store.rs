//! The outbound port for Item storage — declared by the domain.
//!
//! This is the half of hexagonal architecture that inverts the dependency. The domain
//! says what it needs in its own vocabulary, and a driven adapter supplies it.
//!
//! Items are found by id or listed, so jenny's `Store` is the whole port:
//! load, save with a version check, remove, list. When the domain needs a query of its
//! own, declare it here on a trait extending it, and hold an `Arc<dyn …>` of that
//! instead:
//!
//! ```ignore
//! #[async_trait]
//! pub trait ItemRepository: Store<Item> {
//!     async fn archived_before(&self, cutoff: DateTime<Utc>) -> DomainResult<Vec<Item>>;
//! }
//! ```

use jenny::Store;

use crate::domain::model::item::Item;

/// Where items live.
pub type ItemStore = dyn Store<Item>;
