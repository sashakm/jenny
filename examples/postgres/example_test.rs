//! End-to-end, against a real Postgres: boots [`build`](crate::build), the composition
//! root `main` serves, and drives it over HTTP, the bus and the task.
//!
//! The database comes from `JENNY__PERSISTENCE__POSTGRES__URL`, as `main` reads it, or
//! else `JENNY_TEST_POSTGRES_URL`, which CI's test job and `just test-postgres` set for
//! every database test. With neither it prints "skipping" and passes, except under
//! `CI`, where it fails. It works in a schema of its own (the pool's `search_path`), so
//! its tables, outbox and leases are its own, and drops the schema at the end.

use std::time::Duration;

use chrono::Utc;
use jenny::persistence::PgDocuments;
use jenny::server::{ConfigSource, JennyServer, ServerArgs};
use jenny::task::Task;
use jenny::{Context, testing};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::adapter::outbound::orders::PgOrders;
use crate::domain::model::order::Order;

/// The database to use, or `None` to skip.
fn database_url() -> Option<String> {
    for name in [
        "JENNY__PERSISTENCE__POSTGRES__URL",
        "JENNY_TEST_POSTGRES_URL",
    ] {
        if let Ok(url) = std::env::var(name) {
            return Some(url);
        }
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY__PERSISTENCE__POSTGRES__URL or JENNY_TEST_POSTGRES_URL must be set in CI"
    );
    eprintln!(
        "skipping: neither JENNY__PERSISTENCE__POSTGRES__URL nor JENNY_TEST_POSTGRES_URL is set"
    );
    None
}

struct Api {
    client: Client,
    base: String,
}

impl Api {
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.read(self.client.get(format!("{}{path}", self.base)))
            .await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.read(self.client.post(format!("{}{path}", self.base)).json(&body))
            .await
    }

    async fn read(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn add_product(&self, name: &str, price_cents: u32, stock: u32) -> String {
        let (status, created) = self
            .post(
                "/api/products",
                json!({ "name": name, "price_cents": price_cents, "stock": stock }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created["id"].as_str().unwrap().to_string()
    }

    async fn place(&self, product: &str, quantity: u32) -> (StatusCode, Value) {
        self.post(
            "/api/orders",
            json!({ "lines": [{ "product": product, "quantity": quantity }] }),
        )
        .await
    }

    async fn status_of(&self, order: &str) -> String {
        let (status, body) = self.get(&format!("/api/orders/{order}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["status"].as_str().unwrap().to_string()
    }
}

/// How many `order.placed` events the bus handler has counted.
fn placed_counted() -> usize {
    testing::metrics::recording()
        .points("shop.orders.placed")
        .len()
}

#[tokio::test]
async fn the_shop_keeps_everything_in_postgres() {
    let Some(url) = database_url() else { return };
    // Before the server starts, so the handler's counter records into it.
    testing::metrics::recording();

    let schema = format!("shop_{}", Uuid::new_v4().simple());
    let admin = PgPool::connect(&url).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .unwrap();
    // On a task of its own, so the schema is dropped whether or not it panics.
    let outcome = tokio::spawn(the_shop(url, schema.clone(), admin.clone())).await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
}

async fn the_shop(url: String, schema: String, admin: PgPool) {
    let separator = if url.contains('?') { '&' } else { '?' };

    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(format!(
            "{}/../../examples/postgres/config.yaml",
            env!("CARGO_MANIFEST_DIR")
        )),
        ..Default::default()
    };
    // `from_config` rather than `from_parsed_args`: no telemetry, which would install a
    // metrics recorder of its own.
    let source = ConfigSource::load(&args).unwrap();
    let mut config = source.server_config(&args).unwrap();
    config.persistence.postgres.url =
        Some(format!("{url}{separator}options=-csearch_path%3D{schema}"));
    let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
    let (server, cancel_unpaid) = crate::build(server).unwrap();
    let parts = server.bind().await.unwrap();
    let api = Api {
        client: Client::new(),
        base: format!("http://{}", parts.local_addr().unwrap()),
    };
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let in_schema = |sql: &str| sql.replace("{schema}", &format!("\"{schema}\""));

    // --- what `bind` made: the migration, jenny's tables, the lease table --------------
    let (status, ready) = api.get("/j/health/ready").await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    assert!(
        ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "postgres" && check["status"] == "up"),
        "{ready}"
    );
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = $1 ORDER BY 1",
    )
    .bind(&schema)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(
        tables,
        [
            "_sqlx_migrations",
            "jenny_leases",
            "jenny_outbox",
            "orders",
            "products"
        ]
    );

    // The migration made `orders` before jenny could, so it must be the shape jenny's
    // `PgDocuments` would have made.
    let columns_of = |schema: String| {
        let admin = admin.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT column_name::text || ' ' || data_type FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = 'orders' ORDER BY ordinal_position",
            )
            .bind(schema)
            .fetch_all(&admin)
            .await
            .unwrap()
        }
    };
    let reference = format!("{schema}_reference");
    let mut connection = admin.acquire().await.unwrap();
    for statement in [
        format!("CREATE SCHEMA \"{reference}\""),
        format!("SET search_path TO \"{reference}\""),
        PgDocuments::<Order>::new(admin.clone(), PgOrders::TABLE).schema(),
        "RESET search_path".to_string(),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&mut *connection)
            .await
            .unwrap();
    }
    drop(connection);
    let expected = columns_of(reference.clone()).await;
    sqlx::query(AssertSqlSafe(format!(
        "DROP SCHEMA \"{reference}\" CASCADE"
    )))
    .execute(&admin)
    .await
    .unwrap();
    assert_eq!(columns_of(schema.clone()).await, expected);
    assert_eq!(expected.len(), 5, "{expected:?}");

    // --- products: a row each, a column per field, listed by column ------------------
    let teapot = api.add_product("Teapot", 2_500, 3).await;
    let kettle = api.add_product("Kettle", 4_000, 10).await;
    let cups = api.add_product("Cups", 800, 50).await;

    let (status, product) = api.get(&format!("/api/products/{teapot}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(product["name"], "Teapot");
    assert_eq!(product["stock"], 3);
    let (name, price, stock): (String, i64, i64) = sqlx::query_as(AssertSqlSafe(in_schema(
        "SELECT name, price_cents, stock FROM {schema}.products WHERE id = $1::uuid",
    )))
    .bind(&teapot)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!((name.as_str(), price, stock), ("Teapot", 2_500, 3));

    let names = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    };
    let (status, body) = api.get("/api/products?sort=-price_cents").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(names(&body), ["Kettle", "Teapot", "Cups"]);
    let (_, body) = api
        .get("/api/products?filter=name:contains:t&sort=name")
        .await;
    assert_eq!(names(&body), ["Kettle", "Teapot"]);
    let (_, body) = api
        .get("/api/products?filter=price_cents:lt:3000&sort=price_cents")
        .await;
    assert_eq!(names(&body), ["Cups", "Teapot"]);
    let (status, body) = api.get("/api/products?sort=created_at").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "only the allowlist: {body}"
    );

    // --- placing an order: stored as a document, its event through the relay ----------
    let counted = placed_counted();
    let (status, placed) = api.place(&teapot, 2).await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    let unpaid_old = placed["id"].as_str().unwrap().to_string();

    let (status, order) = api.get(&format!("/api/orders/{unpaid_old}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(order["status"], "placed");
    assert_eq!(order["lines"][0]["product"], teapot.as_str());
    assert_eq!(order["lines"][0]["unit_price_cents"], 2_500);
    let document: Value = sqlx::query_scalar(AssertSqlSafe(in_schema(
        "SELECT document FROM {schema}.orders WHERE id = $1",
    )))
    .bind(&unpaid_old)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(document["status"], "placed");
    assert_eq!(document["lines"][0]["quantity"], 2);

    // The handler counts it once the relay has forwarded it to the bus, and the relay
    // deletes the row it forwarded: the event went through the outbox.
    let mut arrived = false;
    for _ in 0..100 {
        if placed_counted() > counted {
            arrived = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(arrived, "order.placed reached the bus handler");
    let point = testing::metrics::recording()
        .points("shop.orders.placed")
        .pop()
        .unwrap();
    assert!(point.keys().is_empty(), "no attributes: {point:?}");
    // The relay deletes the rows it forwarded when it commits, a moment after the bus
    // has them.
    let mut pending: i64 = -1;
    for _ in 0..100 {
        pending = sqlx::query_scalar(AssertSqlSafe(in_schema(
            "SELECT count(*) FROM {schema}.jenny_outbox",
        )))
        .fetch_one(&admin)
        .await
        .unwrap();
        if pending == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(pending, 0, "the relay deleted what it forwarded");

    // --- a domain rule becomes its status ---------------------------------------------
    let response = api
        .client
        .post(format!("{}/api/orders", api.base))
        .json(&json!({ "lines": [{ "product": teapot, "quantity": 4 }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let problem: Value = response.json().await.unwrap();
    assert_eq!(problem["status"], 409);
    assert!(
        problem["detail"].as_str().unwrap().contains("only 3"),
        "{problem}"
    );
    let (status, problem) = api.place(&Uuid::new_v4().to_string(), 1).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    let (status, problem) = api.post("/api/orders", json!({ "lines": [] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");

    // --- paying -----------------------------------------------------------------------
    let (_, placed) = api.place(&kettle, 1).await;
    let paid_old = placed["id"].as_str().unwrap().to_string();
    let (status, _) = api
        .post(&format!("/api/orders/{paid_old}/pay"), json!(null))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, problem) = api
        .post(&format!("/api/orders/{paid_old}/pay"), json!(null))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "paid already: {problem}");

    let (_, placed) = api.place(&cups, 6).await;
    let unpaid_new = placed["id"].as_str().unwrap().to_string();

    // --- the cancellation task, one slot run by hand ----------------------------------
    // Two orders placed an hour ago, one of them paid; the third placed just now.
    let an_hour_ago = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    for order in [&unpaid_old, &paid_old] {
        sqlx::query(AssertSqlSafe(in_schema(
            "UPDATE {schema}.orders \
             SET document = jsonb_set(document, '{placed_at}', to_jsonb($2::text)) \
             WHERE id = $1",
        )))
        .bind(order)
        .bind(&an_hour_ago)
        .execute(&admin)
        .await
        .unwrap();
    }
    cancel_unpaid.execute(&Context::new()).await.unwrap();
    assert_eq!(api.status_of(&unpaid_old).await, "cancelled");
    assert_eq!(api.status_of(&paid_old).await, "paid");
    assert_eq!(api.status_of(&unpaid_new).await, "placed");
    // Running again finds nothing more to do.
    cancel_unpaid.execute(&Context::new()).await.unwrap();
    assert_eq!(api.status_of(&unpaid_new).await, "placed");

    let (status, body) = api.get("/api/orders?filter=status:eq:cancelled").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [unpaid_old.as_str()]);
    let (status, body) = api.get("/api/orders?sort=-placed_at").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["id"], unpaid_new.as_str());

    handle.shutdown();
    serving.await.unwrap().unwrap();
}
