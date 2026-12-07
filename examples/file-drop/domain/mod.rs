//! The hexagon. It imports jenny's domain and port types: no web or storage crate.
//!
//! Nothing in here knows the files are in S3: no bucket, no key prefix, no SDK. That is
//! decided in `main.rs`.

pub mod model;
pub mod port;
