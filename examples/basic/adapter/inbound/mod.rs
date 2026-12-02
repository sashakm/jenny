//! Driving adapters — the outside world calling in.
//!
//! One module per protocol. Each owns its status mapping, and each converges on the
//! same commands from `application/command.rs`. A gRPC adapter would sit beside `rest`
//! here, reusing its DTOs, which are protobuf messages too with the `protobuf` feature
//! (ADR-021), and the same use-case calls underneath.

#[cfg(feature = "messaging")]
pub mod events;
#[cfg(feature = "security")]
pub mod profiles;
pub mod rest;
pub mod tasks;
