//! The hexagon: issues, and the port they are kept behind. It imports jenny's domain
//! and port types and serde: no web or policy crate.
//!
//! An issue knows the project it was filed in, as a [`ScopeId`](jenny::domain::ScopeId),
//! and nothing else about scopes: who may see it is Cedar's to decide, from the scope
//! tree jenny stores (ADR-025). That project is all the application needs to place the
//! issue in that tree for Cedar.

pub mod model;
pub mod port;
