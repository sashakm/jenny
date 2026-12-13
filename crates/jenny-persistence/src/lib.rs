//! Postgres for jenny services: a store that needs no mapping code, and the building
//! blocks for ports of your own.
//!
//! ### A store from configuration
//!
//! [`Postgres`] is a lazily connecting pool built from the `persistence.postgres`
//! section ([`PostgresConfig`]). [`Postgres::documents`] hands out a [`PgDocuments`], a
//! [`Store<A>`](jenny_core::port::Store) that keeps each aggregate as one `jsonb` row
//! and needs nothing but the aggregate's serde derives; [`Postgres::table`] hands out a
//! [`PgTable`] over a table of your own with a column per field. The runtime builds the
//! pool, creates the tables, runs your migrations and registers a readiness check. With
//! [`Postgres::with_outbox`] — `persistence.postgres.outbox: true` — events raised with a
//! change are committed in the same transaction, and an [`OutboxRelay`] forwards them:
//!
//! ```ignore
//! // in `build`, the composition root
//! let notes: Arc<NoteStore> = match server.postgres()? {
//!     Some(postgres) => Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)),
//!     None => Arc::new(Memory::<Note>::new().queryable(QUERYABLE)),
//! };
//! ```
//!
//! [`Postgres::lease`] hands out a [`PgLease`], the `Lease` port over a `jenny_leases`
//! table, which the runtime uses for `tasks.lease.backend: postgres` (ADR-029).
//!
//! ### Ports of your own
//!
//! Queries phrased in your domain's language go on a port that extends `Store<A>`
//! (ADR-012), implemented by hand against the pool. What this crate offers that
//! implementation: client criteria turned into SQL safely ([`SqlCriteria`] with a
//! [`Columns`] allowlist), column lists for composite rows ([`QueryFormat`]), and
//! [`RepositoryError`], which converts into a `DomainError` so a database failure
//! arrives in the application layer already phrased as a domain failure.
//!
//! ```text
//! domain/port/         NoteRepository: Store<Note>   (trait — yours)
//!      ▲
//! adapter/outbound/persistence/                      (impl — uses this crate)
//!      └─ PgNoteRepository: sqlx, SqlCriteria, RepositoryError -> DomainError
//! ```
//!
//! ### Graphs
//!
//! With the `graph` feature, `Postgres::graph` hands out an Apache AGE graph in the
//! same database, for a port whose questions are traversals: openCypher with bound
//! parameters and an allowlist of labels, rows decoded with serde, the graph created
//! before serving. See the `graph` module.

#![forbid(unsafe_code)]
pub mod criteria;
mod documents;
mod error;
/// Fuzz targets: one function per parser, asserting its invariants by panicking
/// (ADR-036). Compiled only for this crate's tests and under `cargo-fuzz`'s
/// `--cfg fuzzing`, never into a normal build.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
#[cfg(feature = "graph")]
pub mod graph;
pub mod health;
mod lease;
mod metrics;
mod outbox;
mod postgres;
mod query_format;
mod table;

#[doc(inline)]
pub use criteria::{Columns, SqlCriteria};
#[doc(inline)]
pub use documents::PgDocuments;
#[doc(inline)]
pub use error::*;
#[cfg(feature = "graph")]
#[doc(inline)]
pub use graph::{Cypher, Graph};
/// What a column holds — the core's [`ValueKind`], the same
/// one an in-memory store's allowlist uses.
pub use jenny_core::domain::ValueKind;
pub use jenny_macros::QueryFormat;
#[doc(inline)]
pub use lease::PgLease;
#[doc(inline)]
pub use outbox::OutboxRelay;
#[doc(inline)]
pub use postgres::{Postgres, PostgresConfig};
#[doc(inline)]
pub use query_format::{QueryFormat, QueryFormatExt};
/// The driver underneath, for a port implemented by hand against [`Postgres::pool`].
#[doc(no_inline)]
pub use sqlx;
#[doc(inline)]
pub use table::PgTable;
