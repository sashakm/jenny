//! Driven adapters: the application calling out.
//!
//! Products need nothing here: `Postgres::table` already is their store. Orders are
//! asked a question of the domain's own, so their store is written here.

pub mod orders;
