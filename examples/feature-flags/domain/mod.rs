//! The hexagon. It imports jenny's domain and port types and serde: no web, database or
//! broker crate.
//!
//! Nothing in here knows the flags are kept in NATS: no bucket, no key, no revision.
//! That is decided in `main.rs`.

pub mod model;
pub mod port;
