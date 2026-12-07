//! A small social graph: people follow people, and the service suggests whom to follow
//! next.
//!
//! What it shows, how to run it and how it is tested: `examples/follows/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::rest::RestAdapter;
use jenny::server::JennyServer;

use adapter::outbound::follows::GraphFollows;
use application::people::People;
use domain::model::Person;
use domain::port::{FollowGraph, PersonStore};

/// The AGE graph the follows live in.
const GRAPH: &str = "follows";

/// Wire the service together: driven adapters, use cases, driving adapters.
///
/// `main` serves the server it returns, with the follows in [`GRAPH`]; the end-to-end
/// test passes a graph of its own.
fn build(mut server: JennyServer, graph: &str) -> Result<JennyServer> {
    // --- driven adapters: both in the one database ------------------------------------
    let postgres = server.postgres()?.context(
        "this example keeps people and their follows in Postgres with Apache AGE: set \
         persistence.postgres.url, best as JENNY__PERSISTENCE__POSTGRES__URL",
    )?;
    // A table `person`, a document per person. The runtime creates it in `bind`.
    let people: Arc<PersonStore> = Arc::new(postgres.documents::<Person>());
    // Handed out by the pool, so `bind` creates the extension and the graph too, or
    // stops the service if it cannot.
    let follows: Arc<dyn FollowGraph> = Arc::new(GraphFollows::new(postgres.graph(graph)));

    // --- application ------------------------------------------------------------------
    let people = People::new(people, follows);

    // --- driving adapters: HTTP -------------------------------------------------------
    let rest = RestAdapter::new("follows")?
        .describe("People who follow people, in Postgres and an Apache AGE graph")
        .mount(adapter::inbound::rest::people(people))?;

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?, GRAPH)?
        .run()
        .await
}
