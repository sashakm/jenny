//! A bookmarks service whose one set of use cases is served as HTTP with JSON, HTTP with
//! binary protobuf, and gRPC, at the same time and on one port (ADR-021).
//!
//! What it shows, how to run it and call it, and how it is tested:
//! `examples/multi-protocol/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::ValueKind;
use jenny::grpc::GrpcAdapter;
use jenny::memory::Memory;
use jenny::rest::RestAdapter;
use jenny::security::AuthenticationConfig;
use jenny::server::JennyServer;
use jenny::{Authenticator, Authorizer};

use application::bookmarks::Bookmarks;
use domain::model::Bookmark;
use domain::port::BookmarkStore;

/// What a listing may filter and sort on, over either protocol: the security boundary
/// for client-supplied criteria.
const QUERYABLE: [(&str, ValueKind); 3] = [
    ("url", ValueKind::Text),
    ("title", ValueKind::Text),
    ("created", ValueKind::Timestamp),
];

// ANCHOR: build
/// Wire the service together: driven adapters, use cases, driving adapters. Shared by
/// `main` and the end-to-end test, so the test exercises the real wiring.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- who is calling, and what they may do: signed keys and Cedar -------------------
    let keys = server
        .signed_keys()
        .context("this example wants signed keys: see `security.signed_keys` in config.yaml")?;
    let authenticator: Arc<dyn Authenticator> =
        Arc::new(AuthenticationConfig::default().with_signed_keys_enabled(keys));
    let authorizer: Arc<dyn Authorizer> = server
        .policies()
        .context("this example wants `security.policies`: see config.yaml")?
        .clone();
    server.with_authenticator(authenticator.clone());

    // --- driven adapter, and the use cases over it ---------------------------------------
    let store: Arc<BookmarkStore> = Arc::new(Memory::<Bookmark>::new().queryable(QUERYABLE));
    let bookmarks = Bookmarks::new(store);

    // --- driving adapters: the same use cases, twice -------------------------------------
    // One adapter name and one resource name for both: to Cedar, a route and a gRPC
    // method are both in `Resource::"urn:bookmarks:bookmarks"`, so one policy covers both.
    let rest = RestAdapter::new("bookmarks")?
        .describe("Bookmarks, as JSON or protobuf")
        .mount(adapter::inbound::rest::routes(bookmarks.clone()))?
        // After mounting, and authorization first, so it runs inside authentication.
        .layer(jenny::rest::security::Authorization::new(
            authorizer.clone(),
        ))
        .layer(jenny::rest::security::Authentication::required(
            authenticator.clone(),
        ));
    // On the API's port, routed by `content-type: application/grpc` (h2c, or h2 over
    // TLS), unless `server.grpc.address` gives it a listener of its own.
    let grpc = GrpcAdapter::new("bookmarks")?
        .contract(adapter::inbound::grpc::contract())
        .mount("bookmarks", adapter::inbound::grpc::service(bookmarks))?
        .authenticate(jenny::grpc::security::Authentication::required(
            authenticator,
        ))
        .authorize(jenny::grpc::security::Authorization::new(authorizer));

    server.register_grpc(grpc)?.register(rest)
}
// ANCHOR_END: build

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
