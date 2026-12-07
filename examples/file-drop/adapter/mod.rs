//! Adapters, by direction.
//!
//! Only inbound ones: the files' store is the `ObjectBlobs` the runtime gives `main.rs`,
//! which already is a `Blobs`, so there is nothing outbound to write.

pub mod inbound;
