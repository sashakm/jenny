//! A small social graph: people follow people, and the service suggests whom to follow
//! next.
//!
//! ```text
//! domain/            people, the rule that nobody follows themselves, the follow port
//! application/       the use cases: join, follow, unfollow, the lists, suggestions
//! adapter/
//!   inbound/rest     HTTP in
//!   outbound/follows the follow port, as openCypher on an Apache AGE graph
//! main.rs            the composition root
//! ```
//!
//! **Why a graph.** "Whom do the people I follow follow, that I don't yet?" is a question
//! about paths two hops long. In SQL it is a self-join of a follows table, another
//! anti-join for "that I don't yet", and one more join per hop if the question grows.
//! In Cypher it is the shape of the path:
//!
//! ```text
//! MATCH (:Person {handle: $me})-[:FOLLOWS]->(f:Person)-[:FOLLOWS]->(s:Person)
//! WHERE s.handle <> $me AND NOT exists((:Person {handle: $me})-[:FOLLOWS]->(:Person {handle: s.handle}))
//! WITH s.handle AS handle, count(DISTINCT f.handle) AS via
//! ORDER BY via DESC, handle LIMIT $limit
//! RETURN {handle: handle, via: via}
//! ```
//!
//! Apache AGE runs it inside the same Postgres that keeps the people: each person is a
//! `jsonb` document (`postgres.documents::<Person>()`), and whom they follow is a graph
//! named `follows`, behind a port of the domain's own, `FollowGraph` (ADR-019). There is
//! one backend and nothing falls back to memory: without a database URL the service
//! does not start, and **neither does it on a database without AGE**: the runtime
//! creates the extension and the graph before serving, and stops at startup when it
//! cannot.
//!
//! **Not one transaction.** Following reads both people from their store, then writes
//! the edge to the graph. A graph write cannot yet commit together with a store's save
//! or its outbox events (*Not built yet* in ADR-019), so this example keeps them apart:
//! nothing that follows or unfollows writes to the store, and both graph writes are
//! idempotent (`MERGE`, and a `DELETE` of whatever matches), so a request that failed
//! can be sent again.
//!
//! Run it:
//!
//! ```sh
//! docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=follows apache/age:release_PG18_1.8.0
//! JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:follows@localhost/postgres \
//!   cargo run --example follows --features server,graph -- \
//!   --config-path examples/follows/config.yaml
//! ```
//!
//! Then:
//!
//! ```sh
//! for who in ada bob cy dee; do
//!   curl -X POST localhost:8000/api/people -H 'content-type: application/json' \
//!     -d "{\"handle\": \"$who\", \"display_name\": \"${who^}\"}"
//! done
//! curl -X PUT localhost:8000/api/people/ada/follows/bob                # 204
//! curl -X PUT localhost:8000/api/people/ada/follows/cy
//! curl -X PUT localhost:8000/api/people/bob/follows/dee
//! curl -X PUT localhost:8000/api/people/cy/follows/dee
//! curl localhost:8000/api/people/ada/suggestions?limit=5                # dee, via 2
//! curl localhost:8000/api/people/dee/followers                          # bob, cy
//! curl -X PUT localhost:8000/api/people/ada/follows/ada                 # 422
//! curl -X PUT localhost:8000/api/people/ada/follows/zed                 # 404
//! curl -X DELETE localhost:8000/api/people/ada/follows/bob              # 204
//! ```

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
