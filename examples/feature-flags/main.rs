//! Feature flags that every replica of a service shares, kept in a NATS key-value
//! bucket.
//!
//! ```text
//! domain/            a flag, its name and its rollout, and the port it is stored through
//! application/       the use cases: list, read, set, and the greeting a flag decides
//! adapter/
//!   inbound/rest     HTTP in
//! main.rs            the composition root
//! ```
//!
//! **Why NATS KV.** A flag is a small value read far more often than it is written, and
//! every replica must see the same one: flipped through one, it changes what all of
//! them answer. A JetStream key-value bucket is exactly that, a replicated map with a
//! compare-and-swap on each key, and a service that already talks to NATS gets it with
//! no database to run. [`NatsKv`](jenny::messaging::kv::NatsKv) is a `Store` like any
//! other: each flag is one key of the bucket `<namespace>-flag`, versioned on every
//! save, so `ETag` and `If-Match` work as they do over Postgres (ADR-017).
//!
//! **What it does not do (yet).** There is no time-to-live per key, so a flag stays
//! until it is changed. And there is no watching a bucket, so a replica does not hear
//! of a change: it reads the flag on each request instead, which for one small key is
//! cheap. Both are *Not built yet* in ADR-017. A listing reads every key and filters in
//! memory, which is right for a few hundred flags and wrong for millions.
//!
//! Nothing falls back to memory: without `messaging.nats.url` the service does not
//! start.
//!
//! Run it:
//!
//! ```sh
//! docker run -d --rm -p 4222:4222 nats -js
//! cargo run --example feature-flags --features server,messaging -- \
//!   --config-path examples/feature-flags/config.yaml
//! ```
//!
//! Then:
//!
//! ```sh
//! curl 'localhost:8000/api/greeting?name=ada'                  # Hello, ada.
//! curl -i -X PUT localhost:8000/api/flags/new-greeting -H 'content-type: application/json' \
//!   -d '{"enabled": true}'                                     # 201, ETag: "1"
//! curl 'localhost:8000/api/greeting?name=ada'                  # Hey ada, welcome back!
//! curl -X PUT localhost:8000/api/flags/new-greeting -H 'content-type: application/json' \
//!   -H 'if-match: "1"' -d '{"enabled": true, "rollout_percent": 10}'   # 200, ETag: "2"
//! curl -X PUT localhost:8000/api/flags/new-greeting -H 'content-type: application/json' \
//!   -H 'if-match: "1"' -d '{"enabled": false}'                 # 412: changed since "1"
//! curl 'localhost:8000/api/flags?filter=enabled:eq:true'
//! ```
//!
//! Start a second one on another port (`--address '[::]:8001'`) and flip the flag
//! through either: both answer the same.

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
