//! The hexagon. It imports jenny's domain and port types, serde, chrono and uuid: no web,
//! database, protobuf or gRPC crate.
//!
//! Nothing in here knows that bookmarks travel as JSON, as protobuf or over gRPC. The
//! wire types are the adapters' (`adapter/inbound/contract.rs`), and they convert into
//! these.

pub mod model;
pub mod port;
