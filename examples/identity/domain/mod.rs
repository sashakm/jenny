//! The hexagon: reports, and the port they are kept behind. It imports jenny's domain
//! and port types and serde: no web, token or policy crate.
//!
//! A report knows its department and its author, and nothing about how anyone logged
//! in: who may read it is Cedar's to decide, from the attributes jenny resolved for the
//! caller (ADR-024).

pub mod model;
pub mod port;
