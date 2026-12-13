//! End-to-end, against a real Postgres with Apache AGE: boots [`build`](crate::build),
//! the composition root `main` serves, and drives it over HTTP.
//!
//! The database comes from `JENNY__PERSISTENCE__POSTGRES__URL`, as `main` reads it, or
//! else `JENNY_TEST_AGE_URL`, which CI's test job and `just test-age` set for every
//! graph test. Either must have AGE. With neither it prints "skipping" and passes,
//! except under `CI`, where it fails. The test keeps its people in a schema of its own
//! (the pool's `search_path`) and their follows in a graph of its own, and removes both
//! at the end.

use jenny::server::{ConfigSource, JennyServer, ServerArgs, ServerHandle};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

/// The database to use, or `None` to skip.
fn database_url() -> Option<String> {
    for name in ["JENNY__PERSISTENCE__POSTGRES__URL", "JENNY_TEST_AGE_URL"] {
        if let Ok(url) = std::env::var(name) {
            return Some(url);
        }
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY__PERSISTENCE__POSTGRES__URL or JENNY_TEST_AGE_URL (a Postgres with Apache AGE) \
         must be set in CI"
    );
    eprintln!(
        "skipping: neither JENNY__PERSISTENCE__POSTGRES__URL nor JENNY_TEST_AGE_URL is set \
         (try `just test-age`)"
    );
    None
}

struct Api {
    client: Client,
    base: String,
}

impl Api {
    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send(Method::GET, path, None).await
    }

    async fn join(&self, handle: &str, display_name: &str) -> (StatusCode, Value) {
        let body = json!({ "handle": handle, "display_name": display_name });
        self.send(Method::POST, "/api/people", Some(body)).await
    }

    async fn follow(&self, who: &str, whom: &str) -> StatusCode {
        let path = format!("/api/people/{who}/follows/{whom}");
        self.send(Method::PUT, &path, None).await.0
    }

    async fn unfollow(&self, who: &str, whom: &str) -> StatusCode {
        let path = format!("/api/people/{who}/follows/{whom}");
        self.send(Method::DELETE, &path, None).await.0
    }

    /// The handles a `follows` or `followers` list returns.
    async fn handles(&self, who: &str, list: &str) -> Vec<String> {
        let (status, body) = self.get(&format!("/api/people/{who}/{list}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap().to_string())
            .collect()
    }

    /// The suggestions for `who`, as `(handle, via)`.
    async fn suggestions(&self, who: &str, query: &str) -> Vec<(String, u64)> {
        let (status, body) = self
            .get(&format!("/api/people/{who}/suggestions{query}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["handle"].as_str().unwrap().to_string(),
                    s["via"].as_u64().unwrap(),
                )
            })
            .collect()
    }
}

/// Stops the server when dropped, so a failed assertion stops it too, before the graph
/// and the schema it uses are removed.
struct StopOnDrop(ServerHandle);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn pairs(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
    expected
        .iter()
        .map(|(handle, via)| (handle.to_string(), *via))
        .collect()
}

#[tokio::test]
async fn people_follow_people_in_a_graph_beside_them() {
    let Some(url) = database_url() else { return };

    let id = Uuid::new_v4().simple().to_string();
    // Not the same name: AGE keeps each graph in a schema named after it.
    let schema = format!("follows_people_{}", &id[..12]);
    let graph = format!("follows_graph_{}", &id[..12]);
    let admin = PgPool::connect(&url).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .unwrap();
    // On a task of its own, so both are removed whether or not it panics.
    let outcome = tokio::spawn(follows(url, schema.clone(), graph.clone(), admin.clone())).await;
    let dropped_graph = sqlx::query(
        "SELECT ag_catalog.drop_graph(name, true) FROM ag_catalog.ag_graph WHERE name = $1",
    )
    .bind(&graph)
    .execute(&admin)
    .await;
    let dropped_schema = sqlx::query(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE")))
        .execute(&admin)
        .await;
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
    dropped_graph.unwrap();
    dropped_schema.unwrap();
}

async fn follows(url: String, schema: String, graph: String, admin: PgPool) {
    let separator = if url.contains('?') { '&' } else { '?' };

    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(format!(
            "{}/../../examples/follows/config.yaml",
            env!("CARGO_MANIFEST_DIR")
        )),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let mut config = source.server_config(&args).unwrap();
    config.persistence.postgres.url =
        Some(format!("{url}{separator}options=-csearch_path%3D{schema}"));
    let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
    let server = crate::build(server, &graph).unwrap();
    let parts = server.bind().await.unwrap();
    let api = Api {
        client: Client::new(),
        base: format!("http://{}", parts.local_addr().unwrap()),
    };
    let stop = StopOnDrop(parts.handle());
    let serving = tokio::spawn(parts.serve());

    // --- what `bind` made: the people's table, and the graph with its labels ---------
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1",
    )
    .bind(&schema)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(tables, ["person"]);
    let graphs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ag_catalog.ag_graph WHERE name = $1")
            .bind(&graph)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(graphs, 1);
    // Declared, so the first follows, however many at once, do not race to make them.
    let labels: Vec<String> = sqlx::query_scalar(
        "SELECT l.name::text FROM ag_catalog.ag_label l \
         JOIN ag_catalog.ag_graph g ON l.graph = g.graphid \
         WHERE g.name = $1 AND l.name IN ('Person', 'FOLLOWS') ORDER BY l.name",
    )
    .bind(&graph)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(labels, ["FOLLOWS", "Person"]);

    // --- creating people ----------------------------------------------------------------
    for who in ["ada", "bob", "cy", "dee", "eve", "fay"] {
        let display_name = format!("{} Example", who.to_uppercase());
        let (status, person) = api.join(who, &display_name).await;
        assert_eq!(status, StatusCode::CREATED, "{person}");
        assert_eq!(
            person,
            json!({ "handle": who, "display_name": display_name })
        );
    }
    let (status, ada) = api.get("/api/people/ada").await;
    assert_eq!(status, StatusCode::OK, "{ada}");
    assert_eq!(ada["display_name"], "ADA Example");
    let (status, problem) = api.join("ada", "Another Ada").await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a handle is taken once: {problem}"
    );
    let (status, problem) = api.join("Not A Handle", "Somebody").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    let stored: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM \"{schema}\".person"
    )))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(stored, 6, "a document per person");

    // --- following, and the lists ---------------------------------------------------------
    //   ada → bob, cy      bob → cy, dee, eve      cy → ada, dee      dee → fay
    for (who, whom) in [
        ("ada", "bob"),
        ("ada", "cy"),
        ("bob", "cy"),
        ("bob", "dee"),
        ("bob", "eve"),
        ("cy", "ada"),
        ("cy", "dee"),
        ("dee", "fay"),
    ] {
        assert_eq!(
            api.follow(who, whom).await,
            StatusCode::NO_CONTENT,
            "{who} → {whom}"
        );
    }
    // Following again changes nothing: one edge, still.
    assert_eq!(api.follow("ada", "bob").await, StatusCode::NO_CONTENT);
    let edges: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM \"{graph}\".\"FOLLOWS\""
    )))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(edges, 8, "the follows are edges in the test's own graph");

    assert_eq!(api.handles("ada", "follows").await, ["bob", "cy"]);
    assert_eq!(api.handles("bob", "follows").await, ["cy", "dee", "eve"]);
    assert_eq!(api.handles("dee", "followers").await, ["bob", "cy"]);
    assert_eq!(api.handles("ada", "followers").await, ["cy"]);
    assert!(api.handles("eve", "follows").await.is_empty());
    assert!(api.handles("fay", "follows").await.is_empty());

    // --- suggestions: two hops out, not followed yet, not yourself ------------------------
    // ada's follows lead to cy (followed already), dee (through bob and cy), eve (bob)
    // and ada herself (cy).
    assert_eq!(
        api.suggestions("ada", "").await,
        pairs(&[("dee", 2), ("eve", 1)])
    );
    assert_eq!(
        api.suggestions("ada", "?limit=1").await,
        pairs(&[("dee", 2)])
    );
    // bob's lead to ada (cy), dee (followed), fay (dee); ties by handle.
    assert_eq!(
        api.suggestions("bob", "").await,
        pairs(&[("ada", 1), ("fay", 1)])
    );
    assert!(api.suggestions("fay", "").await.is_empty());
    for bad in ["?limit=0", "?limit=51"] {
        let (status, problem) = api.get(&format!("/api/people/ada/suggestions{bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {problem}");
    }
    // A limit that is not a number never reaches the handler: jenny's `Query` answers it
    // as problem JSON, as every other client error.
    let response = api
        .client
        .get(format!("{}/api/people/ada/suggestions?limit=abc", api.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let problem: Value = response.json().await.unwrap();
    assert_eq!(problem["type"], "urn:jenny:problem:invalid", "{problem}");
    assert!(
        problem["detail"].as_str().unwrap().contains("limit"),
        "{problem}"
    );

    // --- unfollowing ------------------------------------------------------------------------
    assert_eq!(api.unfollow("ada", "bob").await, StatusCode::NO_CONTENT);
    assert_eq!(
        api.unfollow("ada", "bob").await,
        StatusCode::NO_CONTENT,
        "done already"
    );
    assert_eq!(api.handles("ada", "follows").await, ["cy"]);
    assert_eq!(api.handles("bob", "followers").await, Vec::<String>::new());
    assert_eq!(api.suggestions("ada", "").await, pairs(&[("dee", 1)]));

    // --- following yourself: 422, as problem JSON --------------------------------------------
    let response = api
        .client
        .put(format!("{}/api/people/ada/follows/ada", api.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let problem: Value = response.json().await.unwrap();
    assert_eq!(problem["status"], 422, "{problem}");
    assert_eq!(
        problem["type"], "urn:jenny:problem:unprocessable",
        "{problem}"
    );
    assert_eq!(
        api.unfollow("ada", "ada").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // --- an unknown person: 404 ----------------------------------------------------------------
    assert_eq!(api.follow("ada", "zed").await, StatusCode::NOT_FOUND);
    assert_eq!(api.follow("zed", "ada").await, StatusCode::NOT_FOUND);
    assert_eq!(api.unfollow("ada", "zed").await, StatusCode::NOT_FOUND);
    for path in [
        "/api/people/zed",
        "/api/people/zed/follows",
        "/api/people/zed/followers",
        "/api/people/zed/suggestions",
    ] {
        let (status, problem) = api.get(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {problem}");
    }
    assert_eq!(
        api.handles("ada", "follows").await,
        ["cy"],
        "nothing written"
    );

    drop(stop);
    serving.await.unwrap().unwrap();
}
