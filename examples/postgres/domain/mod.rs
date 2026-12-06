//! The hexagon. It imports jenny's domain and port types, serde, `async_trait` for its
//! port, and the value types `uuid` and `chrono`: no web, database or broker crate.
//!
//! Nothing in here knows the shop keeps its state in Postgres: no `sqlx`, no table, no
//! column. That is decided in `main.rs`, and answered in `adapter/outbound`.

pub mod event;
pub mod model;
pub mod port;
