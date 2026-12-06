//! Adapters, by direction.
//!
//! Only inbound ones: the flags' store is the bucket `NatsKv` gives `main.rs`, which
//! already is a `Store`, so there is nothing outbound to write.

pub mod inbound;
