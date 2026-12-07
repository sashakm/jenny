//! Driven adapters: the application calling out.
//!
//! People need nothing here: `Postgres::documents` already is their store. Who follows
//! whom is a port of the domain's own, answered here with a graph.

pub mod follows;
