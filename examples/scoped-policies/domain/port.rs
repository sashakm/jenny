//! Outbound ports the domain owns.
//!
//! Issues are read by id and listed by project, so jenny's [`Store`] is their whole
//! port. Where a project sits (its team, its tenant) is jenny's [`Scopes`] port, the
//! stored scopes Cedar sees too: the tracker keeps no org chart of its own.

use jenny::Store;

use super::model::Issue;

pub use jenny::port::Scopes;

/// Where issues live.
pub type IssueStore = dyn Store<Issue>;
