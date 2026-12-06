//! Outbound ports the domain owns.
//!
//! Files are bytes, not aggregates, so they go through jenny's other storage port,
//! [`Blobs`], not `Store`: put (unconditionally, only if absent, or only if unchanged),
//! get, list under a path, delete. Which store answers is decided in `main.rs`.

use jenny::port::Blobs;

/// Where the folder's files live.
pub type FileStore = dyn Blobs;
