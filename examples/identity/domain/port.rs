//! Outbound ports the domain owns.
//!
//! Reports are read by id and listed by department, so jenny's [`Store`] is their whole
//! port. Accounts are not stored here at all: who a caller is comes from the identity
//! provider, and what they say about themselves from jenny's stored profiles.

use jenny::Store;

use super::model::Report;

/// Where reports live.
pub type ReportStore = dyn Store<Report>;
