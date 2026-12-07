//! Adapters, by direction.
//!
//! Only inbound ones: the cards' store is the bucket `NatsKv` gives `main.rs`, and the
//! events leave through the gateway `main.rs` subscribes, so there is nothing outbound
//! to write.

pub mod inbound;
