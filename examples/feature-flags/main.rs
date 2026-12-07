//! Feature flags that every replica of a service shares, kept in a NATS key-value bucket.
//!
//! What it shows, how to run it and how it is tested: `examples/feature-flags/README.md`.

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

use application::flags::Flags;
use domain::model::Flag;
use domain::port::FlagStore;

/// What a flag listing may sort and filter on.
const QUERYABLE: [(&str, ValueKind); 2] = [("name", ValueKind::Text), ("enabled", ValueKind::Bool)];

/// Wire the service together: driven adapters, use cases, driving adapters.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- driven adapters: the one bucket ------------------------------------------
    let nats = server.nats().context(
        "this example keeps its flags in NATS: set messaging.nats.url, or \
         JENNY__MESSAGING__NATS__URL",
    )?;
    // The bucket `<namespace>-flag`, created by the runtime in `bind` if it is missing,
    // and reported by readiness.
    let store: Arc<FlagStore> = Arc::new(nats.kv::<Flag>().queryable(QUERYABLE));

    // --- application --------------------------------------------------------------
    let flags = Flags::new(store);

    // --- driving adapters: HTTP ---------------------------------------------------
    let rest = RestAdapter::new("flags")?
        .describe("Feature flags in a NATS key-value bucket")
        .mount(adapter::inbound::rest::flags(flags.clone()))?
        .mount(adapter::inbound::rest::greeting_routes(flags))?;

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
