//! Accounts and reports, for users of a real OIDC provider: their tokens, their stored
//! profiles, and the API keys they mint for scripts. The walkthrough is in
//! `examples/identity/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::{Profile, ValueKind};
use jenny::memory::Memory;
use jenny::port::StoreProfiles;
use jenny::rest::RestAdapter;
use jenny::rest::security::Authentication;
use jenny::security::AuthenticationConfig;
use jenny::security::authentication::jwt::OidcConfig;
use jenny::server::JennyServer;
use jenny::{Authenticator, Authorizer};

use application::accounts::Accounts;
use application::reports::Reports;
use domain::model::Report;
use domain::port::ReportStore;

/// What a report listing may sort and filter on.
const QUERYABLE: [(&str, ValueKind); 2] =
    [("department", ValueKind::Text), ("title", ValueKind::Text)];

/// Wire the service together: driven adapters, use cases, driving adapters.
///
/// Shared by `main` and the end-to-end test, so the test exercises the real wiring.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- who is calling ------------------------------------------------------------------
    // Keycloak's access tokens, verified against its JWKS under jenny's key-algorithm
    // policy (ADR-023). No default: a service that should check tokens must not start
    // without knowing how.
    let oidc: OidcConfig = server
        .context()
        .app_section("reports.authentication")
        .context(
            "set applications.reports.authentication, as examples/identity/config.yaml does",
        )?;
    let mut authentication =
        AuthenticationConfig::default().with_jwt_enabled(oidc.auth_context_config()?);
    // Bearer tokens that are not JWS, asked about at `security.identity.introspection`.
    if let Some(introspection) = server.introspection() {
        authentication = authentication.with_introspection_enabled(introspection);
    }
    // Signed API keys, minted at `POST /j/keys` and verified in memory.
    let keys = server
        .signed_keys()
        .context("set security.signed_keys, as examples/identity/config.yaml does")?;
    authentication = authentication.with_signed_keys_enabled(keys);

    // --- what a principal carries: the attribute schema, and stored profiles --------------
    // Profiles first: the resolving authenticator reads them.
    server.with_profiles(StoreProfiles::new(Memory::<Profile>::new()))?;
    // Resolved through `security.identity.attributes`: the declared attributes from
    // their sources, claimed values apart, `userinfo` asked for bearer tokens.
    let authenticator: Arc<dyn Authenticator> =
        server.identity_authenticator(Arc::new(authentication));
    // Also what guards `/j/keys` and `/j/me/profile`, which jenny serves once it is set.
    server.with_authenticator(authenticator.clone());
    // From `security.policies`, with `User` generated from the attribute schema.
    let authorizer: Arc<dyn Authorizer> = server
        .policies()
        .context("set security.policies, as examples/identity/config.yaml does")?
        .clone();

    // --- application ------------------------------------------------------------------------
    let store: Arc<ReportStore> = Arc::new(Memory::<Report>::new().queryable(QUERYABLE));
    let reports = Reports::new(store);

    // --- driving adapter: HTTP, behind authentication; Cedar asked by the use cases ------
    let rest = RestAdapter::new("reports")?
        .describe("Accounts and the reports of their departments")
        .mount(adapter::inbound::rest::routes(
            Accounts::new(),
            reports,
            authorizer,
        ))?
        .layer(Authentication::required(authenticator));

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
