//! A small shop that keeps every piece of state it has in one Postgres.
//!
//! What it shows, how to run it and how it is tested: `examples/postgres/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::ValueKind;
use jenny::rest::RestAdapter;
use jenny::server::JennyServer;
use jenny::task::ScheduledTask;
use serde::Deserialize;

use adapter::inbound::tasks::CancelUnpaid;
use adapter::outbound::orders::PgOrders;
use application::orders::Orders;
use application::products::Products;
use domain::model::product::Product;
use domain::port::{OrderRepository, ProductStore};

/// What a product listing may sort and filter on: each a column of `products`.
const PRODUCT_QUERYABLE: [(&str, ValueKind); 3] = [
    ("name", ValueKind::Text),
    ("price_cents", ValueKind::Integer),
    ("stock", ValueKind::Integer),
];

/// When the cancellation task runs: at the start of every minute (seven-field cron,
/// seconds first).
const CANCEL_UNPAID_SCHEDULE: &str = "0 * * * * * *";

/// This service's own configuration, from `applications.shop`.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct ShopConfig {
    /// How long an order may stay unpaid before the task cancels it.
    cancel_unpaid_after_minutes: u32,
}

impl Default for ShopConfig {
    fn default() -> Self {
        Self {
            cancel_unpaid_after_minutes: 30,
        }
    }
}

/// Wire the service together: driven adapters, use cases, driving adapters.
///
/// `main` serves the server it returns. The cancellation task comes back too, so the
/// end-to-end test can run a slot itself instead of waiting for the clock.
fn build(mut server: JennyServer) -> Result<(JennyServer, CancelUnpaid)> {
    let config: ShopConfig = server.context().app_section("shop")?;

    // --- driven adapters: all of them in the one database ---------------------------
    let postgres = server.postgres()?.context(
        "this example keeps everything in Postgres: set persistence.postgres.url, \
         best as JENNY__PERSISTENCE__POSTGRES__URL",
    )?;
    // The shop's own schema, embedded in the binary. The runtime runs it in `bind`,
    // before it creates jenny's tables and before it serves, so a migration that fails
    // stops the service at startup. Paths are relative to `crates/jenny`, where cargo
    // builds this example; a service of its own writes `sqlx::migrate!()`.
    postgres.migrate(sqlx::migrate!("../../examples/postgres/migrations"));
    let product_store: Arc<ProductStore> = Arc::new(
        postgres
            .table::<Product>("products")
            .queryable(PRODUCT_QUERYABLE),
    );
    let order_store: Arc<dyn OrderRepository> = Arc::new(PgOrders::new(&postgres));
    // The bus's publisher. With `persistence.postgres.outbox`, a store keeps what is
    // raised with a write in the outbox, and the relay hands it to the bus.
    let events = server.events()?;

    // --- application ----------------------------------------------------------------
    let products = Products::new(product_store.clone());
    let orders = Orders::new(order_store, product_store, events);

    // --- driving adapters: the bus, the clock, HTTP ---------------------------------
    let namespace = server.namespace();
    server.handle(
        &format!("{namespace}.order.placed"),
        adapter::inbound::events::count_placed,
    )?;
    let cancel_unpaid = CancelUnpaid::new(
        orders.clone(),
        chrono::Duration::minutes(config.cancel_unpaid_after_minutes.into()),
    );
    let server = server.schedule(ScheduledTask::new(
        "cancel-unpaid",
        cancel_unpaid.clone(),
        CANCEL_UNPAID_SCHEDULE,
    )?);
    let rest = RestAdapter::new("shop")?
        .describe("A small shop, kept in Postgres")
        .mount(adapter::inbound::rest::products(products))?
        .mount(adapter::inbound::rest::orders(orders))?;

    Ok((server.register(rest)?, cancel_unpaid))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (server, _) = build(JennyServer::from_args(jenny::service!())?)?;
    server.run().await
}
