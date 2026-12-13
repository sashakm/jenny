//! Who follows whom, as an Apache AGE graph in the same Postgres as the people.
//!
//! Each person who follows or is followed is a `Person` vertex holding their handle
//! only: the person lives in their store, and the graph keeps what it needs to traverse.
//! Each follow is a `FOLLOWS` edge. Every question is one Cypher query.
//!
//! Every query is a `&'static str`: values go in through `bind`, and the label and the
//! relationship type through `identifier`, from the allowlist the graph is given here
//! (ADR-019). They are constants in this file, so nothing a client sends could reach
//! them; going through `identifier` all the same keeps one rule for every query, the
//! one a query naming a relationship type the client chose would need.
//!
//! AGE has no uniqueness constraints, so two concurrent `MERGE`s can both create the
//! same vertex or edge. Reading by handle with `DISTINCT`, counting distinct handles,
//! and deleting every matching edge make a duplicate harmless.

use async_trait::async_trait;
use jenny::DomainResult;
use jenny::persistence::{Cypher, Graph};
use serde::Deserialize;

use crate::domain::model::{Follow, Handle, Suggestion, SuggestionLimit};
use crate::domain::port::FollowGraph;

/// The vertex label, filled into `{{person}}`.
const PERSON: &str = "Person";
/// The relationship type, filled into `{{follows}}`.
const FOLLOWS: &str = "FOLLOWS";

const FOLLOW: &str = "MERGE (a:{{person}} {handle: $who}) \
                      MERGE (b:{{person}} {handle: $whom}) \
                      MERGE (a)-[:{{follows}}]->(b)";

const UNFOLLOW: &str = "MATCH (:{{person}} {handle: $who})-[r:{{follows}}]->\
                        (:{{person}} {handle: $whom}) \
                        DELETE r";

const FOLLOWING: &str = "MATCH (:{{person}} {handle: $handle})-[:{{follows}}]->(p:{{person}}) \
                         RETURN DISTINCT p.handle ORDER BY p.handle";

const FOLLOWERS: &str = "MATCH (p:{{person}})-[:{{follows}}]->(:{{person}} {handle: $handle}) \
                         RETURN DISTINCT p.handle ORDER BY p.handle";

/// Two hops out, minus whom `$handle` follows already and `$handle` themselves, ranked
/// by how many of `$handle`'s follows lead there. The "already follows" test matches
/// by handle, not by vertex, so a duplicate vertex cannot slip through it.
const SUGGESTIONS: &str = "MATCH (:{{person}} {handle: $handle})-[:{{follows}}]->(f:{{person}})\
                                 -[:{{follows}}]->(s:{{person}}) \
                           WHERE s.handle <> $handle \
                             AND NOT exists((:{{person}} {handle: $handle})-[:{{follows}}]->\
                                            (:{{person}} {handle: s.handle})) \
                           WITH s.handle AS handle, count(DISTINCT f.handle) AS via \
                           ORDER BY via DESC, handle \
                           LIMIT $limit \
                           RETURN {handle: handle, via: via}";

/// The follow graph over AGE.
#[derive(Debug, Clone)]
pub struct GraphFollows {
    graph: Graph,
}

/// A row of [`SUGGESTIONS`].
#[derive(Deserialize)]
struct Row {
    handle: Handle,
    via: u32,
}

impl GraphFollows {
    /// Over `graph`, which `Postgres::graph` handed out, so the runtime creates it
    /// before serving, with the label and relationship type declared here: a burst of
    /// first follows on a new graph would otherwise race to make them.
    pub fn new(graph: Graph) -> Self {
        Self {
            graph: graph
                .identifiers([PERSON, FOLLOWS])
                .vertex_labels([PERSON])
                .edge_labels([FOLLOWS]),
        }
    }

    /// `query` with its label and relationship type filled in.
    fn cypher(&self, query: &'static str) -> Cypher<'_> {
        self.graph
            .cypher(query)
            .identifier("person", PERSON)
            .identifier("follows", FOLLOWS)
    }

    async fn handles(&self, query: &'static str, handle: &Handle) -> DomainResult<Vec<Handle>> {
        self.cypher(query).bind("handle", handle).fetch_all().await
    }
}

#[async_trait]
impl FollowGraph for GraphFollows {
    async fn follow(&self, follow: &Follow) -> DomainResult<()> {
        self.cypher(FOLLOW)
            .bind("who", follow.who())
            .bind("whom", follow.whom())
            .execute()
            .await
    }

    async fn unfollow(&self, follow: &Follow) -> DomainResult<()> {
        self.cypher(UNFOLLOW)
            .bind("who", follow.who())
            .bind("whom", follow.whom())
            .execute()
            .await
    }

    async fn follows(&self, who: &Handle) -> DomainResult<Vec<Handle>> {
        self.handles(FOLLOWING, who).await
    }

    async fn followers(&self, whom: &Handle) -> DomainResult<Vec<Handle>> {
        self.handles(FOLLOWERS, whom).await
    }

    async fn suggestions(
        &self,
        who: &Handle,
        limit: SuggestionLimit,
    ) -> DomainResult<Vec<Suggestion>> {
        let rows: Vec<Row> = self
            .cypher(SUGGESTIONS)
            .bind("handle", who)
            .bind("limit", limit.get())
            .fetch_all()
            .await?;
        Ok(rows
            .into_iter()
            .map(|Row { handle, via }| Suggestion { handle, via })
            .collect())
    }
}
