//! A small shop that keeps every piece of state it has in one Postgres.
//!
//! ```text
//! domain/            products and orders, their rules and events, the ports they need
//! application/       the use cases
//! adapter/
//!   inbound/rest     HTTP in
//!   inbound/events   `order.placed` from the bus, as the outbox relay delivers it
//!   inbound/tasks    the clock in: cancel orders left unpaid
//!   outbound/orders  the orders' store, with the one query the domain asks of it
//! migrations/        the shop's own schema, run before serving
//! main.rs            the composition root
//! ```
//!
//! Everything is in the database: products, orders, the events raised with them (in
//! the outbox, until the relay forwards them), the task's leases and the schema's
//! migrations. There is no NATS: the `messaging` feature is here only for the
//! in-process bus the outbox relays to, and nothing falls back to memory: without a
//! database URL the service does not start.
//!
//! Placing an order checks the stock and leaves it as it is: taking from it would be a
//! write to every product ordered, beside the order's own, and this example keeps to one
//! write per request.
//!
//! **A table or documents?** Products are a [`PgTable`](jenny::persistence::PgTable),
//! a column per field: their shape is fixed, they are queried by column, and other
//! tools (a stock report, a BI tool, a join of your own) read them. Orders are
//! [`PgDocuments`](jenny::persistence::PgDocuments), one `jsonb` document each: an
//! aggregate whose shape evolves with the code, where a new field is a change to a
//! struct, not a migration. Both are a `Store`, versioned on every save, and listings
//! filter and sort in the database through the same allowlist.
//!
//! Run it:
//!
//! ```sh
//! docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=shop postgres:18
//! JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:shop@localhost/postgres \
//!   cargo run --example postgres --features server,persistence,messaging -- \
//!   --config-path examples/postgres/config.yaml
//! ```
//!
//! Then:
//!
//! ```sh
//! TEAPOT=$(curl -sX POST localhost:8000/api/products -H 'content-type: application/json' \
//!   -d '{"name": "Teapot", "price_cents": 2500, "stock": 3}' | jq -r .id)
//! curl 'localhost:8000/api/products?filter=name:contains:tea&sort=-price_cents'
//! ORDER=$(curl -sX POST localhost:8000/api/orders -H 'content-type: application/json' \
//!   -d "{\"lines\": [{\"product\": \"$TEAPOT\", \"quantity\": 2}]}" | jq -r .id)
//! curl -X POST localhost:8000/api/orders -H 'content-type: application/json' \
//!   -d "{\"lines\": [{\"product\": \"$TEAPOT\", \"quantity\": 4}]}"   # 409: only 3 in stock
//! curl -X POST localhost:8000/api/orders/$ORDER/pay                     # 204, then 409
//! curl 'localhost:8000/api/orders?filter=status:eq:paid'
//! ```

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
