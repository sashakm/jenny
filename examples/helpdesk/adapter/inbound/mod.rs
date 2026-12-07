//! Driving adapters: HTTP, JetStream and the clock. Each turns what arrives into a use
//! case call, and nothing more.

pub mod events;
pub mod rest;
pub mod tasks;
