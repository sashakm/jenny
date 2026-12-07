//! Outbound ports the domain owns.
//!
//! Cards are read by id and listed by board, nothing more, so jenny's [`Store`] is their
//! whole port.

use jenny::Store;

use super::model::Card;

/// Where cards live: a NATS key-value bucket, `<namespace>-card` (see `main.rs`).
pub type CardStore = dyn Store<Card>;
