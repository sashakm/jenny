//! Driving adapters: REST, Server-Sent Events, WebSocket and gRPC, side by side.
//!
//! `streams` declares what a board's stream and a live card are, once; the other three
//! serve those declarations, each in its own protocol. None of them changes a use case.

pub mod grpc;
pub mod rest;
pub mod socket;
pub mod streams;
