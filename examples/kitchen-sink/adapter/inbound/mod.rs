//! Driving adapters — the outside world calling in.
//!
//! One module per protocol. Each owns its status mapping, and each converges on the
//! same commands from `application/command.rs`. With the `grpc` feature, `grpc` sits
//! beside `rest`, reusing its DTOs, which are protobuf messages too (ADR-021), and the
//! same use-case calls underneath.

#[cfg(feature = "messaging")]
pub mod events;
#[cfg(feature = "grpc")]
pub mod grpc;
#[cfg(feature = "security")]
pub mod profiles;
pub mod rest;
pub mod tasks;
