//! A live board of cards that streams its changes over Server-Sent Events, WebSocket and
//! gRPC, to clients of any replica.
//!
//! What it shows, how to run it and how it is tested: `examples/streaming/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::ValueKind;
use jenny::grpc::GrpcAdapter;
use jenny::rest::RestAdapter;
use jenny::security::AuthenticationConfig;
use jenny::server::{JennyServer, StreamSource};

use application::cards::Cards;
use domain::model::Card;
use domain::port::CardStore;

/// What a board's listing filters and sorts on. Nothing a client sends names these: the
/// use case builds its own criteria.
const QUERYABLE: [(&str, ValueKind); 3] = [
    ("board", ValueKind::Text),
    ("column", ValueKind::Text),
    ("position", ValueKind::Integer),
];

/// Wire the service together: driven adapters, use cases, driving adapters.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- driven adapters: the bucket, and the events out ---------------------------
    let nats = server.nats().context(
        "this example keeps its cards in NATS: set messaging.nats.url, or \
         JENNY__MESSAGING__NATS__URL",
    )?;
    // The bucket `<namespace>-card`, created in `bind` if it is missing.
    let store: Arc<CardStore> = Arc::new(nats.kv::<Card>().queryable(QUERYABLE));
    // With `server.streams.source: { nats: { stream } }`, every event of the service
    // leaves the process for that JetStream stream, as `<stream>.<namespace>.<name>`, and
    // every replica's streams follow those subjects: a client sees every replica's
    // changes. With `bus`, they would see their own replica's only.
    if let StreamSource::Nats { stream } = &server.config().server.streams.source {
        let namespace = server.namespace();
        let gateway = nats.gateway(stream.clone(), format!("{namespace}.*").as_str());
        server.subscribe(gateway)?;
    }
    let events = server.events()?;
    let feed = server.feed()?;

    // --- security: signed keys, and Cedar from `security.policies` -----------------
    // A stream opens only when a policy grants `subscribe`, so a streaming service needs
    // an authorizer; each client principal is also what the per-principal limit counts.
    let keys = server
        .signed_keys()
        .context("this example wants signed keys: see `security.signed_keys` in config.yaml")?;
    let authenticator: Arc<dyn jenny::Authenticator> =
        Arc::new(AuthenticationConfig::default().with_signed_keys_enabled(keys));
    let policies = server
        .policies()
        .context("this example wants `security.policies`: see config.yaml")?;
    let authorizer: Arc<dyn jenny::Authorizer> = policies.clone();
    server.with_authenticator(authenticator.clone());
    // What its streams' loaders name, for Cedar's `subscribe` once policies have a schema.
    let server = server.stream_resource_kinds(["Board", "Card"]);

    // --- application ----------------------------------------------------------------
    let cards = Cards::new(store, events);

    // --- driving adapters: REST with SSE and WebSocket, and gRPC beside it -----------
    let rest = RestAdapter::new("board")?
        .describe("A live board of cards")
        .mount(adapter::inbound::rest::routes(cards.clone(), feed.clone()))?
        // After mounting, and authorization first, so it runs inside authentication.
        .layer(jenny::rest::security::Authorization::new(
            authorizer.clone(),
        ))
        .layer(jenny::rest::security::Authentication::required(
            authenticator.clone(),
        ));
    // The same adapter name, so one `Adapter::"urn:board"` in the policies for both
    // protocols. Served on the API's port, routed by `content-type: application/grpc`.
    let grpc = GrpcAdapter::new("board")?
        .contract(adapter::inbound::grpc::contract())
        .mount("boards", adapter::inbound::grpc::service(cards, feed))?
        .authenticate(jenny::grpc::security::Authentication::required(
            authenticator,
        ))
        .authorize(jenny::grpc::security::Authorization::new(authorizer));
    let server = server.register_grpc(grpc)?;

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
