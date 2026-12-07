//! A multi-tenant project tracker, and a guide to scoped Cedar policies (ADR-025): how to
//! model tenants and nested scopes, put resources into them, grant through memberships and
//! delegated templates, hold API keys to a scope, change policies at runtime, and merge
//! scopes.
//!
//! What it shows, how to run it and how it is tested: `examples/scoped-policies/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::{Membership, PolicyLink, Scope, ValueKind};
use jenny::memory::Memory;
use jenny::port::{StorePolicyLinks, StoreScopes};
use jenny::rest::RestAdapter;
use jenny::rest::security::Authentication;
use jenny::security::AuthenticationConfig;
use jenny::server::JennyServer;
use jenny::{Authenticator, Authorizer};

use application::issues::Issues;
use domain::model::Issue;
use domain::port::IssueStore;

/// What an issue listing may sort and filter on.
const QUERYABLE: [(&str, ValueKind); 3] = [
    ("project", ValueKind::Text),
    ("title", ValueKind::Text),
    ("status", ValueKind::Text),
];

/// Wire the service together: driven adapters, use cases, driving adapters.
///
/// Shared by `main` and the end-to-end test, so the test exercises the real wiring.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- who is calling: signed keys from `security.signed_keys` ------------------------
    let keys = server.signed_keys().context(
        "this example authenticates with signed keys: set security.signed_keys, as \
         examples/scoped-policies/config.yaml does",
    )?;
    let authenticator: Arc<dyn Authenticator> =
        Arc::new(AuthenticationConfig::default().with_signed_keys_enabled(keys));
    // Also what guards the `scopes` endpoint group, which jenny serves once it is set.
    server.with_authenticator(authenticator.clone());

    // --- stored scopes and links, in memory ---------------------------------------------
    // Attached to the `security.policies` authorizer before `bind` loads its schema,
    // which must then declare `Scope` (section 2 above). The same `StoreScopes` is the
    // port the use cases read a project's place from: one tree for both.
    let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
    server.with_scopes(scopes.clone())?;
    server.with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))?;
    // From `security.policies`: reloaded every `reload.interval` until shutdown.
    let authorizer: Arc<dyn Authorizer> = server
        .policies()
        .context("stored scopes need security.policies: see config.yaml")?
        .clone();

    // --- application --------------------------------------------------------------------
    let store: Arc<IssueStore> = Arc::new(Memory::<Issue>::new().queryable(QUERYABLE));
    let issues = Issues::new(store, Arc::new(scopes));

    // --- driving adapter: HTTP, behind authentication; Cedar asked by the use cases -----
    let rest = RestAdapter::new("tracker")?
        .describe("Issues of the projects of tenants and teams, under scoped Cedar policies")
        .mount(adapter::inbound::rest::issues(issues, authorizer))?
        .layer(Authentication::required(authenticator));

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
