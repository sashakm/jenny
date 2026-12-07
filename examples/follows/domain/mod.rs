//! The hexagon. It imports jenny's domain and port types, serde, and `async_trait` for
//! its port: no web, database or graph crate.
//!
//! Nothing in here knows people are documents in Postgres, nor that whom they follow is
//! a graph in the same database: no `sqlx`, no table, no Cypher. That is decided in
//! `main.rs`, and answered in `adapter/outbound`.

pub mod model;
pub mod port;
