//! The smallest complete jenny service, and exactly what `cargo jenny new` generates with
//! default features: one resource, its value-object rule, a `Memory` store, REST CRUD and a listing.
//!
//! `domain/`, `application/` and `adapter/` are the generated files, unchanged (a test in
//! `cargo-jenny` keeps them so); this file is the generated `lib.rs` and `main.rs` in one.
//! `examples/kitchen-sink` exercises every backend and most of the framework, and the
//! examples that follow show one backend each.
//!
//! ```sh
//! cargo run --example basic --features server -- --config-path examples/basic/config.yaml
//! ```

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::Result;
use jenny::Events;
use jenny::domain::ValueKind;
use jenny::memory::Memory;
use jenny::rest::RestAdapter;
use jenny::server::JennyServer;
use serde::Deserialize;

use adapter::outbound::events::EventLog;
use application::item::Items;
use domain::model::item::Item;

/// What an item listing may sort and filter on, and what each attribute holds.
///
/// The security boundary for client-supplied criteria: a listing that names anything
/// else is refused before it reaches the data, so `filter=…` cannot become a question
/// about a field the API never shows. Every store takes the same list.
const ITEM_QUERYABLE: [(&str, ValueKind); 2] =
    [("name", ValueKind::Text), ("archived", ValueKind::Bool)];

/// This service's own configuration, from `applications.basic`. The
/// framework imposes no schema on it — the shape below is entirely ours.
#[derive(Debug, Deserialize)]
struct Config {
    greeting: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            greeting: "hello from the built-in default".to_string(),
        }
    }
}

/// Wire the service together. Shared by `main` and the end-to-end test, so the test
/// exercises the real composition root.
fn build(server: JennyServer) -> Result<JennyServer> {
    let config: Config = server.context().app_section("basic").unwrap_or_default();
    tracing::info!("basic says: {}", config.greeting);

    // --- driven adapters: the outside world, as the domain's ports see it ----------
    let items_store = Arc::new(Memory::<Item>::new().queryable(ITEM_QUERYABLE));
    let events = Events::new(Arc::new(EventLog));

    // --- application: use cases over those ports -----------------------------------
    let items = Items::new(items_store, events);

    // --- driving adapter: HTTP in --------------------------------------------------
    // No path given, so it takes `server.api_path` from configuration. It accepts JSON
    // Patch, so every route with a GET and a PUT also answers PATCH, derived from those
    // two; drop that line and PATCH is 405.
    let rest = RestAdapter::new("basic")?
        .describe("basic")
        .accept_json_patch()?
        .mount(adapter::inbound::rest::item::routes(items))?;

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
