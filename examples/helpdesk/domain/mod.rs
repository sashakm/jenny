//! The hexagon. It imports jenny's domain and port types, serde, and the value types
//! `uuid` and `chrono`: no web, database, broker or object-store crate.
//!
//! Nothing in here knows that tickets are `jsonb` documents, agents a table, attachments
//! S3 objects or events JetStream messages. `main.rs` decides that; the domain only
//! says what a ticket is, what may happen to it, and what it announces when it does.

pub mod event;
pub mod model;
pub mod port;
