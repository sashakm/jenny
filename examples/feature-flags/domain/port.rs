//! Outbound ports the domain owns.
//!
//! Flags are read by name and listed, nothing more, so jenny's [`Store`] is their whole
//! port: no query of the domain's own, and so no repository trait extending it.

use jenny::Store;

use super::model::Flag;

/// Where flags live.
pub type FlagStore = dyn Store<Flag>;
