//! Driving adapters: REST and gRPC, side by side, over one contract.
//!
//! `contract` holds the wire types both speak and their conversions into the use cases'
//! commands; `rest` and `grpc` each translate their protocol into those and call the same
//! use case. Neither knows the other exists.

pub mod contract;
pub mod grpc;
pub mod rest;
