//! Driving adapters — the outside world calling in.
//!
//! One module per protocol. Each owns its DTOs and its status mapping, and each
//! converges on the same commands from `application/`.
//! A gRPC adapter (`cargo jenny new --features grpc`) would sit beside `rest` here,
//! reusing its DTOs and the same use-case calls underneath.

pub mod rest;
