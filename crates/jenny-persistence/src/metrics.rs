//! Postgres client metrics, after OpenTelemetry's database conventions, recorded through
//! [`jenny_core::metrics`].

use std::borrow::Cow;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Instant;

use jenny_core::domain::DomainResult;
use jenny_core::metrics::{Gauge, Histogram, framework};
use sqlx::PgPool;
use tracing::Instrument as _;

static OPERATION: LazyLock<Histogram> = LazyLock::new(|| {
    framework::duration(
        "db.client.operation.duration",
        "How long a statement took, by statement name, table and outcome",
    )
});

static CONNECTIONS: LazyLock<Gauge> = LazyLock::new(|| {
    framework::gauge("db.client.connection.count", "{connection}")
        .description("Connections of the pool, by state (idle or used), sampled")
        .build()
});

/// Run one statement inside its span, and record `db.client.operation.duration`.
///
/// `name` is one of a fixed set, `documents.load` or `outbox.insert`, and names the
/// span as well; `collection` is the table, which code names. Neither the span nor the
/// measurement carries the statement's text or a bound value.
pub(crate) async fn statement<T>(
    name: &'static str,
    collection: &str,
    body: impl Future<Output = DomainResult<T>>,
) -> DomainResult<T> {
    let span = tracing::debug_span!(
        "db",
        otel.name = name,
        db.system.name = "postgresql",
        db.operation.name = name,
        db.collection.name = collection,
        outcome = tracing::field::Empty,
    );
    let started = Instant::now();
    let result = body.instrument(span.clone()).await;
    let outcome = framework::outcome(&result);
    span.record("outcome", outcome);
    if !framework::enabled() {
        return result;
    }
    OPERATION.record(
        started.elapsed().as_secs_f64(),
        &[
            ("db.operation.name", Cow::Borrowed(name)),
            ("db.collection.name", Cow::Owned(collection.to_string())),
            ("outcome", Cow::Borrowed(outcome)),
        ],
    );
    result
}

/// Record `db.client.connection.count` for `pool`, idle and used. The runtime calls
/// this on a timer; sqlx 0.9 does not say how many tasks wait for a connection, so
/// there is no pending count.
pub(crate) fn sample_pool(pool: &PgPool) {
    let size = pool.size() as usize;
    let idle = pool.num_idle().min(size);
    CONNECTIONS.record(idle as f64, &[("db.client.connection.state", "idle")]);
    CONNECTIONS.record(
        (size - idle) as f64,
        &[("db.client.connection.state", "used")],
    );
}
