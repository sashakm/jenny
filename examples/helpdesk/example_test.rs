//! End-to-end, against a real Postgres, NATS with JetStream and S3: boots
//! [`build`](crate::build), the composition root `main` serves, twice, as two replicas,
//! and drives them over HTTP, JetStream and the clock.
//!
//! The backends come from `JENNY__PERSISTENCE__POSTGRES__URL`,
//! `JENNY__MESSAGING__NATS__URL` and `JENNY__OBJECTS__URL` (with the standard `AWS_*`
//! variables), as `main` reads them, or else from `JENNY_TEST_POSTGRES_URL`,
//! `JENNY_TEST_NATS_URL` and `JENNY_TEST_S3_URL`, which CI's test job and `just
//! test-helpdesk` set. Without all three it prints "skipping" and passes, except under
//! `CI`, where it fails.
//!
//! The configuration is the example's own `config.yaml`, with what one run needs of its
//! own written over it: a Postgres schema (the pool's `search_path`), so its tables,
//! outbox, leases and revoked keys are its own; a JetStream stream and a namespace; a key
//! prefix in the bucket; and the identity provider, which is this test: it signs its
//! people's tokens with a throwaway key and serves the JWKS itself, so nothing is
//! fetched from the network. All of it is removed at the end, whether or not the test
//! passed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jenny::domain::ScopeId;
use jenny::messaging::async_nats;
use jenny::objects::ObjectBlobs;
use jenny::port::Blobs;
use jenny::server::keys::{Command, KeysCommand, MintArgs};
use jenny::server::{ConfigSource, JennyServer, ServerArgs, ServerHandle};
use jenny::{AccessRequest, Authorizer, Context, DomainError, testing};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::application::access::{self, Placement, TICKET, action};

/// Where the three backends are.
struct Backends {
    postgres: String,
    nats: String,
    objects: String,
}

// ANCHOR: backends
/// The backends to use, or `None` to skip.
fn backends() -> Option<Backends> {
    let first = |names: [&str; 2]| names.into_iter().find_map(|name| std::env::var(name).ok());
    let postgres = first([
        "JENNY__PERSISTENCE__POSTGRES__URL",
        "JENNY_TEST_POSTGRES_URL",
    ]);
    let nats = first(["JENNY__MESSAGING__NATS__URL", "JENNY_TEST_NATS_URL"]);
    let objects = first(["JENNY__OBJECTS__URL", "JENNY_TEST_S3_URL"]);
    if let (Some(postgres), Some(nats), Some(objects)) = (postgres, nats, objects) {
        return Some(Backends {
            postgres,
            nats,
            objects,
        });
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "the helpdesk example needs Postgres, NATS and S3 in CI: set \
         JENNY__PERSISTENCE__POSTGRES__URL (or JENNY_TEST_POSTGRES_URL), \
         JENNY__MESSAGING__NATS__URL (or JENNY_TEST_NATS_URL) and JENNY__OBJECTS__URL \
         (or JENNY_TEST_S3_URL, with the AWS_* variables)"
    );
    eprintln!(
        "skipping: the helpdesk example needs Postgres, NATS and S3; set \
         JENNY__PERSISTENCE__POSTGRES__URL, JENNY__MESSAGING__NATS__URL and \
         JENNY__OBJECTS__URL (or their JENNY_TEST_* counterparts), or run \
         `just test-helpdesk`"
    );
    None
}
// ANCHOR_END: backends

/// The test's throwaway signing key for people's tokens: P-256, ES256.
const PEOPLE_KEY: &[u8] = include_bytes!("../../docs/data/test-keys/p256.pem");
const PEOPLE_KID: &str = "helpdesk-test";

/// The identity provider: signs tokens, and serves the JWKS their signatures verify
/// against.
struct Provider {
    key: EncodingKey,
    issuer: String,
}

impl Provider {
    async fn start() -> Self {
        let key = EncodingKey::from_ec_pem(PEOPLE_KEY).unwrap();
        let mut jwk =
            serde_json::to_value(Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap()).unwrap();
        jwk["kid"] = json!(PEOPLE_KID);
        let jwks = json!({ "keys": [jwk] });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}/realms/helpdesk", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/realms/helpdesk/certs",
            axum::routing::get(move || {
                let jwks = jwks.clone();
                async move { axum::Json(jwks) }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { key, issuer }
    }

    /// `Bearer <token>` for `sub` holding `roles`, for the audience `helpdesk`.
    fn person(&self, sub: &str, roles: &[&str]) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = json!({
            "sub": sub, "iss": self.issuer, "aud": "helpdesk",
            "iat": now, "exp": now + 3600, "roles": roles,
        });
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(PEOPLE_KID.to_string());
        format!(
            "Bearer {}",
            jsonwebtoken::encode(&header, &claims, &self.key).unwrap()
        )
    }
}

/// One run's names, so that nothing it makes meets another run's.
struct Names {
    schema: String,
    stream: String,
    namespace: String,
    objects: String,
}

impl Names {
    fn new(backends: &Backends) -> Self {
        let suffix = Uuid::new_v4().simple().to_string()[..12].to_string();
        Self {
            schema: format!("helpdesk_{suffix}"),
            stream: format!("HELPDESK{}", suffix.to_uppercase()),
            namespace: format!("helpdesk{suffix}"),
            objects: format!(
                "{}/helpdesk-{suffix}",
                backends.objects.trim_end_matches('/')
            ),
        }
    }
}

/// Replace the one occurrence of `from` in `text`; fails when it is not there exactly
/// that often, so the example's `config.yaml` cannot drift from what this test edits.
fn edit(text: String, from: &str, to: &str, times: usize) -> String {
    assert_eq!(
        text.matches(from).count(),
        times,
        "config.yaml should hold `{from}` {times} time(s)"
    );
    text.replace(from, to)
}

/// The example's `config.yaml`, with this run's backends, names, paths and provider.
fn config(backends: &Backends, names: &Names, provider: &Provider) -> String {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let separator = if backends.postgres.contains('?') {
        '&'
    } else {
        '?'
    };
    let postgres = format!(
        "{}{separator}options=-csearch_path%3D{}",
        backends.postgres, names.schema
    );
    let mut text =
        std::fs::read_to_string(format!("{root}/examples/helpdesk/config.yaml")).unwrap();
    for (from, to, times) in [
        (
            "# url: from JENNY__PERSISTENCE__POSTGRES__URL".to_string(),
            format!("url: \"{postgres}\""),
            1,
        ),
        (
            "# url: from JENNY__MESSAGING__NATS__URL".to_string(),
            format!("url: \"{}\"", backends.nats),
            1,
        ),
        (
            "# url: from JENNY__OBJECTS__URL".to_string(),
            format!("url: \"{}\"", names.objects),
            1,
        ),
        // The stream, the dead letters' subject in it, and a comment naming it.
        ("HELPDESK".to_string(), names.stream.clone(), 3),
        (
            "namespace: helpdesk".to_string(),
            format!("namespace: {}", names.namespace),
            1,
        ),
        (
            "examples/helpdesk/policies".to_string(),
            format!("{root}/examples/helpdesk/policies"),
            2,
        ),
        (
            "path: docs/data/test-keys".to_string(),
            format!("path: {root}/docs/data/test-keys"),
            1,
        ),
        (
            "address: \"[::]:8081\"".to_string(),
            "address: \"127.0.0.1:0\"".to_string(),
            1,
        ),
        // Every second, so the test need not wait for a minute.
        (
            "sla_schedule: \"0 * * * * * *\"".to_string(),
            "sla_schedule: \"* * * * * * *\"".to_string(),
            1,
        ),
        (
            "http://localhost:8180/realms/helpdesk/protocol/openid-connect/certs".to_string(),
            format!("{}/certs", provider.issuer),
            1,
        ),
        (
            "issuer: [http://localhost:8180/realms/helpdesk]".to_string(),
            format!("issuer: [{}]", provider.issuer),
            1,
        ),
        // Another replica's scope writes within a second.
        (
            "refresh_interval: 10s    # other".to_string(),
            "refresh_interval: 1s    # other".to_string(),
            1,
        ),
        (
            "address: \"[::]:8000\"".to_string(),
            "address: \"[::]:8000\"\n  shutdown_delay_seconds: 0".to_string(),
            1,
        ),
    ] {
        text = edit(text, &from, &to, times);
    }
    text
}

/// The run's configuration file, and servers built from it.
struct Run {
    args: ServerArgs,
}

impl Run {
    /// A server from the run's configuration. `from_config` rather than
    /// `from_parsed_args`: no telemetry, which would install a metrics recorder of its
    /// own, and which a process installs once while two replicas would both try.
    fn server(&self) -> JennyServer {
        let source = ConfigSource::load(&self.args).unwrap();
        let config = source.server_config(&self.args).unwrap();
        JennyServer::from_config(config, source, jenny::service!()).unwrap()
    }

    /// An integration's signed key, as `helpdesk keys mint --owner <owner> --scope …
    /// --action … --attr 'roles=["Integration"]'` mints it, offline.
    fn key(&self, owner: &str, scopes: &[&str], actions: &[&str]) -> String {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.to_string(),
            scopes: scopes.iter().map(ToString::to_string).collect(),
            actions: actions.iter().map(ToString::to_string).collect(),
            expires: Duration::from_secs(3600),
            attributes: vec![("roles".to_string(), json!(["Integration"]))],
        }));
        let key = jenny::server::keys::run(&mint, &self.args, &jenny::service!()).unwrap();
        format!("ApiKey {}", key.trim())
    }
}

/// A replica, serving.
struct Replica {
    api: String,
    management: String,
    handle: ServerHandle,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Replica {
    async fn start(server: JennyServer) -> Self {
        let (server, _sla) = crate::build(server).unwrap();
        let parts = server.bind().await.unwrap();
        let api = format!("http://{}", parts.local_addr().unwrap());
        let management = format!("http://{}", parts.management_addr().unwrap().unwrap());
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        Self {
            api,
            management,
            handle,
            serving,
        }
    }

    async fn stop(self) {
        self.handle.shutdown();
        self.serving.await.unwrap().unwrap();
    }
}

/// HTTP against a replica, as whoever `authorization` says.
struct Http {
    client: Client,
    base: String,
}

impl Http {
    async fn send(
        &self,
        authorization: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("authorization", authorization);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, who: &str, path: &str) -> (StatusCode, Value) {
        self.send(who, Method::GET, path, None).await
    }

    async fn post(&self, who: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(who, Method::POST, path, Some(body)).await
    }

    async fn put(&self, who: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(who, Method::PUT, path, Some(body)).await
    }

    /// Open a ticket in `team`: the status, and the ticket when it was opened.
    async fn open(
        &self,
        who: &str,
        team: &str,
        subject: &str,
        priority: &str,
    ) -> (StatusCode, Value) {
        self.post(
            who,
            &format!("/api/teams/{team}/tickets"),
            json!({ "subject": subject, "priority": priority }),
        )
        .await
    }

    /// The status of ticket `id`, read as `who`.
    async fn status_of(&self, who: &str, id: &str) -> String {
        let (status, ticket) = self.get(who, &format!("/api/tickets/{id}")).await;
        assert_eq!(status, StatusCode::OK, "{ticket}");
        ticket["status"].as_str().unwrap().to_string()
    }

    /// The notifications about ticket `id`, read as `who`.
    async fn notifications(&self, who: &str, id: &str) -> Vec<Value> {
        let (status, body) = self
            .get(who, &format!("/api/tickets/{id}/notifications"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"].as_array().unwrap().clone()
    }
}

/// Ask `check` every 100 ms for up to 30 s until it answers.
async fn eventually<T, F, Fut>(what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for _ in 0..300 {
        if let Some(found) = check().await {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn the_helpdesk_runs_on_postgres_nats_and_object_storage() {
    let Some(backends) = backends() else { return };
    // Before any server starts, so the service's and the scheduler's metrics record
    // into it.
    testing::metrics::recording();
    let names = Names::new(&backends);

    // The schema, the stream and the bucket prefix: infrastructure, made as an operator
    // would, before the service starts.
    let admin = PgPool::connect(&backends.postgres).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{}\"", names.schema)))
        .execute(&admin)
        .await
        .unwrap();
    let drop_schema = || async {
        let drop = format!("DROP SCHEMA \"{}\" CASCADE", names.schema);
        if let Err(e) = sqlx::query(AssertSqlSafe(drop)).execute(&admin).await {
            eprintln!("could not drop the schema `{}`: {e}", names.schema);
        }
    };
    let stream = async {
        let jetstream = async_nats::jetstream::new(async_nats::connect(&backends.nats).await?);
        jetstream
            .create_stream(async_nats::jetstream::stream::Config {
                name: names.stream.clone(),
                subjects: vec![format!("{}.>", names.stream)],
                max_age: Duration::from_secs(600),
                ..Default::default()
            })
            .await?;
        anyhow::Ok(jetstream)
    };
    let jetstream = match stream.await {
        Ok(jetstream) => jetstream,
        Err(e) => {
            drop_schema().await;
            panic!("could not create the stream `{}`: {e}", names.stream);
        }
    };
    let dir = std::env::temp_dir().join(format!("{}-test", names.namespace));
    std::fs::create_dir_all(&dir).unwrap();

    // On a task of its own, so everything is removed whether or not it panics.
    let outcome = tokio::spawn(the_helpdesk(
        config_path(&backends, &names, &dir).await,
        names.schema.clone(),
        names.stream.clone(),
        names.namespace.clone(),
        names.objects.clone(),
        admin.clone(),
        jetstream.clone(),
    ))
    .await;

    if let Err(e) = jetstream.delete_stream(&names.stream).await {
        eprintln!("could not delete the stream `{}`: {e}", names.stream);
    }
    match ObjectBlobs::from_url(&names.objects, &BTreeMap::new()) {
        Ok(leftovers) => {
            for file in leftovers.list("").await.unwrap_or_default() {
                let _ = leftovers.delete(&file.key).await;
            }
        }
        Err(e) => eprintln!("could not empty `{}`: {e}", names.objects),
    }
    drop_schema().await;
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
}

/// Start the identity provider, and write the run's configuration into `dir`.
async fn config_path(
    backends: &Backends,
    names: &Names,
    dir: &std::path::Path,
) -> (String, Provider) {
    let provider = Provider::start().await;
    let path = dir.join("config.yaml");
    std::fs::write(&path, config(backends, names, &provider)).unwrap();
    (path.display().to_string(), provider)
}

async fn the_helpdesk(
    (config_path, provider): (String, Provider),
    schema: String,
    stream: String,
    namespace: String,
    objects: String,
    admin: PgPool,
    jetstream: async_nats::jetstream::Context,
) {
    let run = Run {
        args: ServerArgs {
            address: Some("127.0.0.1:0".to_string()),
            config_path: Some(config_path),
            // Nothing from a `JENNY__…` variable: the file says it all.
            env_prefix: Some("HELPDESK_EXAMPLE_TEST".to_string()),
            ..Default::default()
        },
    };
    let in_schema = |sql: &str| sql.replace("{schema}", &format!("\"{schema}\""));

    // --- two replicas of the same service -------------------------------------------
    let server = run.server();
    // What the scheduler and the consumer run as, and the authorizer they ask.
    let tasks = server.system_principal("tasks");
    let events = server.system_principal("events");
    let policies: Arc<dyn Authorizer> = server.policies().unwrap().clone();
    let one = Replica::start(server).await;
    let two = Replica::start(run.server()).await;
    let api = Http {
        client: Client::new(),
        base: one.api.clone(),
    };

    // --- health, readiness and metrics on the management listener -------------------
    let management = Http {
        client: Client::new(),
        base: one.management.clone(),
    };
    let (status, ready) = management.get("", "/j/health/ready").await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    let checks = ready["checks"].as_array().unwrap();
    for check in checks {
        assert_eq!(check["status"], "up", "{ready}");
    }
    for name in ["postgres", "nats"] {
        assert!(
            checks.iter().any(|check| check["name"] == name),
            "{name}: {ready}"
        );
    }
    let (status, _) = api.get("", "/j/health/ready").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not on the API's listener");
    let (status, _) = management.get("", "/j/health/live").await;
    assert_eq!(status, StatusCode::OK);

    // What `bind` made, in the run's schema: the migration's table, jenny's.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1",
    )
    .bind(&schema)
    .fetch_all(&admin)
    .await
    .unwrap();
    for table in [
        "_sqlx_migrations",
        "agents",
        "tickets",
        "notifications",
        "jenny_outbox",
        "jenny_leases",
        "jenny_revoked_keys",
    ] {
        assert!(tables.iter().any(|t| t == table), "{table}: {tables:?}");
    }

    // --- people ---------------------------------------------------------------------
    let olivia = provider.person("olivia", &["Operator"]);
    let carol = provider.person("carol", &[]); // acme.admins: admin of acme
    // An agent of acme.support whose identity provider says `TenantAdmin`: a role in a
    // token makes no one an admin, only membership of `<tenant>.admins` does.
    let frank = provider.person("frank", &["Agent", "TenantAdmin"]);
    let alice = provider.person("alice", &["Agent"]); // acme.support
    let bob = provider.person("bob", &["Agent"]); // acme.billing
    let dave = provider.person("dave", &["Agent"]); // globex.support
    let (status, _) = api.get("", "/api/teams/acme.support/tickets").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "authentication guards every route"
    );

    // --- tenants and teams: stored scopes, made by the operator ---------------------
    for (id, parents) in [
        ("acme", vec![]),
        ("acme.support", vec!["acme"]),
        ("acme.billing", vec!["acme"]),
        ("globex", vec![]),
        ("globex.support", vec!["globex"]),
        ("globex.admins", vec!["globex"]),
        ("acme.admins", vec!["acme"]),
    ] {
        let (status, body) = api
            .post(
                &olivia,
                "/j/scopes",
                json!({ "id": id, "parents": parents }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{id}: {body}");
    }
    for (scope, member) in [
        ("acme.admins", "carol"),
        ("acme.support", "alice"),
        ("acme.support", "frank"),
        ("globex.admins", "gina"),
        ("acme.billing", "bob"),
        ("globex.support", "dave"),
        // One integration serving two tenants.
        ("acme", "crm-bridge"),
        ("globex", "crm-bridge"),
    ] {
        let (status, body) = api
            .send(
                &olivia,
                Method::PUT,
                &format!("/j/scopes/{scope}/members/{member}"),
                None,
            )
            .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "{member} in {scope}: {body}"
        );
    }
    let (status, _) = api
        .post(&alice, "/j/scopes", json!({ "id": "rogue", "parents": [] }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only operators make tenants");

    // --- agents: a table, listed through its allowlist ------------------------------
    for (team, id, name) in [
        ("acme.support", "alice", "Alice Martin"),
        ("acme.support", "erin", "Erin Doe"),
        ("acme.billing", "bob", "Bob Stone"),
    ] {
        let (status, body) = api
            .put(
                &carol,
                &format!("/api/teams/{team}/agents/{id}"),
                json!({ "name": name }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
    }
    let (status, _) = api
        .put(
            &carol,
            "/api/teams/globex.support/agents/dave",
            json!({ "name": "Dave" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a tenant admin of acme only");
    let (status, _) = api
        .put(
            &frank,
            "/api/teams/acme.billing/agents/frank",
            json!({ "name": "Frank" }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a role in a token is no admin"
    );
    let (status, _) = api
        .put(
            &carol,
            "/api/teams/acme.admins/agents/erin",
            json!({ "name": "Erin" }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the admin scope is no team, so in no tenant Cedar lets carol into"
    );
    // Rosters are per team: acme's `dave` neither blocks nor reveals globex's.
    let gina = provider.person("gina", &[]); // globex.admins
    let (status, body) = api
        .put(
            &carol,
            "/api/teams/acme.support/agents/dave",
            json!({ "name": "Dave at Acme" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = api
        .put(
            &gina,
            "/api/teams/globex.support/agents/dave",
            json!({ "name": "Dave" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Dave");
    let (status, _) = api
        .put(
            &alice,
            "/api/teams/acme.support/agents/mallory",
            json!({ "name": "M" }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "agents do not keep the roster"
    );
    let (status, roster) = api
        .get(&alice, "/api/teams/acme.support/agents?sort=-name")
        .await;
    assert_eq!(status, StatusCode::OK, "{roster}");
    let names: Vec<&str> = roster["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Erin Doe", "Dave at Acme", "Alice Martin"]);
    let (status, _) = api
        .get(&alice, "/api/teams/acme.support/agents?sort=created_at")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "only the allowlist");
    let (team, name): (String, String) = sqlx::query_as(AssertSqlSafe(in_schema(
        "SELECT team, name FROM {schema}.agents WHERE principal = 'bob'",
    )))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(
        (team.as_str(), name.as_str()),
        ("acme.billing", "Bob Stone")
    );

    // --- tickets: opened in a team, a jsonb document each ---------------------------
    let (status, first) = api
        .open(&alice, "acme.support", "Cannot log in", "high")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first = first["id"].as_str().unwrap().to_string();
    let (status, second) = api
        .open(&alice, "acme.support", "Invoice missing", "low")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second = second["id"].as_str().unwrap().to_string();
    let (status, refund) = api.open(&carol, "acme.billing", "Refund", "normal").await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a tenant admin, in any of its teams"
    );
    let refund = format!("/api/tickets/{}", refund["id"].as_str().unwrap());
    assert_eq!(
        api.get(&frank, &refund).await.0,
        StatusCode::FORBIDDEN,
        "a role in a token is no admin: frank reads acme.support's tickets only"
    );

    let document: Value = sqlx::query_scalar(AssertSqlSafe(in_schema(
        "SELECT document FROM {schema}.tickets WHERE id = $1",
    )))
    .bind(&first)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(document["status"], "open");
    assert_eq!(document["team"], "acme.support");
    assert_eq!(document["requester"], "alice");

    // A domain rule becomes its status.
    let (status, problem) = api.open(&alice, "acme.support", "  ", "high").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    let (status, problem) = api.open(&alice, "acme.support", "x", "p1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    let (status, _) = api.open(&carol, "acme", "Not a team", "low").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a tenant holds no tickets");

    // Listing a team's tickets: filtered and sorted through the allowlist.
    let ids = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect()
    };
    let (status, body) = api
        .get(&alice, "/api/teams/acme.support/tickets?sort=sla_due_at")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body),
        [first.clone(), second.clone()],
        "high first: due sooner"
    );
    let (_, body) = api
        .get(
            &alice,
            "/api/teams/acme.support/tickets?filter=priority:eq:low",
        )
        .await;
    assert_eq!(ids(&body), std::slice::from_ref(&second));
    let (status, _) = api
        .get(
            &alice,
            "/api/teams/acme.support/tickets?filter=requester:eq:alice",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "only the allowlist");

    // ANCHOR: who_sees_what
    // --- who sees what: memberships, never paths -------------------------------------
    let ticket = format!("/api/tickets/{first}");
    assert_eq!(api.get(&alice, &ticket).await.0, StatusCode::OK, "her team");
    assert_eq!(
        api.get(&carol, &ticket).await.0,
        StatusCode::OK,
        "her tenant"
    );
    assert_eq!(
        api.get(&bob, &ticket).await.0,
        StatusCode::FORBIDDEN,
        "another team"
    );
    assert_eq!(
        api.get(&dave, &ticket).await.0,
        StatusCode::FORBIDDEN,
        "another tenant"
    );
    assert_eq!(
        api.get(&olivia, &ticket).await.0,
        StatusCode::FORBIDDEN,
        "operators read no tickets"
    );
    assert_eq!(
        api.get(&dave, "/api/teams/acme.support/tickets").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        api.open(&bob, "acme.support", "x", "low").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        api.open(&dave, "nowhere", "x", "low").await.0,
        StatusCode::FORBIDDEN,
        "a scope that does not exist is no one's"
    );
    // ANCHOR_END: who_sees_what

    // --- the conversation, and JSON Patch derived from GET and PUT -------------------
    let (status, commented) = api
        .post(
            &alice,
            &format!("{ticket}/comments"),
            json!({ "body": "Which browser?" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{commented}");
    assert_eq!(
        commented["status"], "pending",
        "answered: the SLA clock stops"
    );
    assert_eq!(commented["comments"][0]["author"], "alice");
    let patch = |body: Value, tag: &str| {
        api.client
            .patch(format!("{}{ticket}", api.base))
            .header("authorization", &alice)
            .header("content-type", "application/json-patch+json")
            .header("if-match", tag)
            .body(body.to_string())
            .send()
    };
    let response = patch(
        json!([{ "op": "replace", "path": "/priority", "value": "urgent" }]),
        "\"2\"",
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let patched: Value = response.json().await.unwrap();
    assert_eq!(patched["priority"], "urgent");
    let response = patch(
        json!([{ "op": "replace", "path": "/priority", "value": "low" }]),
        "\"2\"",
    )
    .await
    .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::PRECONDITION_FAILED,
        "moved on"
    );
    let response = patch(
        json!([{ "op": "replace", "path": "/status", "value": "resolved" }]),
        "\"3\"",
    )
    .await
    .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "status is read, never written through PUT"
    );

    // --- attachments: files in the bucket, under their ticket ------------------------
    let attachment = format!("{}{ticket}/attachments/screenshot.png", api.base);
    let response = api
        .client
        .put(&attachment)
        .header("authorization", &alice)
        .header("content-type", "image/png")
        .body(&b"\x89PNG not really"[..])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = api
        .client
        .get(&attachment)
        .header("authorization", &carol)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["content-disposition"], "attachment");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(&response.bytes().await.unwrap()[..], b"\x89PNG not really");
    let response = api
        .client
        .get(&attachment)
        .header("authorization", &dave)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // A file has a GET and a PUT, but no JSON to patch.
    let response = api
        .client
        .patch(&attachment)
        .header("authorization", &alice)
        .header("content-type", "application/json-patch+json")
        .body("[]")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let bucket = ObjectBlobs::from_url(&objects, &BTreeMap::new()).unwrap();
    let stored: Vec<String> = bucket
        .list(&format!("tickets/{first}"))
        .await
        .unwrap()
        .into_iter()
        .map(|file| file.key)
        .collect();
    assert_eq!(stored, [format!("tickets/{first}/screenshot.png")]);

    // --- events: with the write, through the outbox, the bus and JetStream ----------
    let (status, escalated) = api
        .post(&alice, &format!("{ticket}/escalate"), json!(null))
        .await;
    assert_eq!(status, StatusCode::OK, "{escalated}");
    assert_eq!(escalated["status"], "escalated");
    let (status, _) = api
        .post(&alice, &format!("{ticket}/escalate"), json!(null))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "once");
    let js = jetstream.get_stream(&stream).await.unwrap();
    let subject = |event: &str| format!("{stream}.{namespace}.{event}");
    for event in ["ticket.opened", "ticket.commented", "ticket.escalated"] {
        let message = eventually(event, || {
            let js = js.clone();
            let subject = subject(event);
            async move { js.get_last_raw_message_by_subject(&subject).await.ok() }
        })
        .await;
        let headers = &message.headers;
        assert_eq!(
            headers.get("event-name").map(|v| v.as_str()),
            Some(event),
            "{event}"
        );
        assert!(headers.get("event-id").is_some(), "{event}");
    }
    let outbox: i64 = eventually("the outbox to drain", || {
        let admin = admin.clone();
        let sql = in_schema("SELECT count(*) FROM {schema}.jenny_outbox");
        async move {
            let pending: i64 = sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_one(&admin)
                .await
                .unwrap();
            (pending == 0).then_some(pending)
        }
    })
    .await;
    assert_eq!(outbox, 0, "the relay deleted what it forwarded");

    // --- the consumer: a notification for the team, once per event ------------------
    let notified = eventually("the escalation's notification", || async {
        let found = api.notifications(&alice, &first).await;
        (!found.is_empty()).then_some(found)
    })
    .await;
    assert_eq!(notified.len(), 1);
    assert_eq!(notified[0]["reason"], "agent");
    assert_eq!(notified[0]["recipients"], json!(["alice", "dave", "erin"]));
    // The same event again, as a redelivery would bring it (without `Nats-Msg-Id`, so
    // JetStream does not drop it as a duplicate): the handler finds it handled.
    let original = js
        .get_last_raw_message_by_subject(&subject("ticket.escalated"))
        .await
        .unwrap();
    let mut again = async_nats::HeaderMap::new();
    for name in ["event-id", "event-name", "correlation-id"] {
        if let Some(value) = original.headers.get(name) {
            again.insert(name, value.as_str());
        }
    }
    let republished = jetstream
        .publish_with_headers(subject("ticket.escalated"), again, original.payload.clone())
        .await
        .unwrap()
        .await
        .unwrap();
    eventually("the redelivery to be handled", || {
        let js = js.clone();
        async move {
            let info = js.consumer_info("helpdesk-notifier").await.ok()?;
            (info.ack_floor.stream_sequence >= republished.sequence).then_some(())
        }
    })
    .await;
    assert_eq!(
        api.notifications(&alice, &first).await.len(),
        1,
        "idempotent"
    );
    let (status, resolved) = api
        .post(&alice, &format!("{ticket}/resolve"), json!(null))
        .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    eventually("ticket.resolved on the stream", || {
        let js = js.clone();
        let subject = subject("ticket.resolved");
        async move { js.get_last_raw_message_by_subject(&subject).await.ok() }
    })
    .await;

    // --- the metric: tickets opened, by priority -------------------------------------
    let opened = testing::metrics::recording().points("helpdesk.tickets.opened");
    assert!(opened.len() >= 3, "{opened:?}");
    for point in &opened {
        assert_eq!(point.keys(), ["priority"], "{point:?}");
    }
    assert!(
        opened
            .iter()
            .any(|p| p.attribute("priority") == Some("high"))
    );

    // --- the SLA task: one replica per slot, as System[helpdesk/tasks] ---------------
    let (_, overdue) = api
        .open(&alice, "acme.support", "Site down", "urgent")
        .await;
    let overdue = overdue["id"].as_str().unwrap().to_string();
    let two_hours_ago = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
    sqlx::query(AssertSqlSafe(in_schema(
        "UPDATE {schema}.tickets \
         SET document = jsonb_set(document, '{sla_due_at}', to_jsonb($2::text)) \
         WHERE id = $1",
    )))
    .bind(&overdue)
    .bind(&two_hours_ago)
    .execute(&admin)
    .await
    .unwrap();
    eventually("the SLA task to escalate the overdue ticket", || async {
        (api.status_of(&alice, &overdue).await == "escalated").then_some(())
    })
    .await;
    assert_eq!(api.status_of(&alice, &second).await, "open", "not overdue");
    let notified = eventually("the SLA escalation's notification", || async {
        let found = api.notifications(&alice, &overdue).await;
        (!found.is_empty()).then_some(found)
    })
    .await;
    assert_eq!(notified[0]["reason"], "sla");
    // The other replica found the slot's lease held, at least once.
    eventually("a slot skipped for its lease", || async {
        testing::metrics::recording()
            .points("jenny.task.skipped")
            .iter()
            .any(|p| {
                p.attribute("task") == Some("sla-escalation")
                    && p.attribute("reason") == Some("lease_held")
            })
            .then_some(())
    })
    .await;
    let leases: i64 = sqlx::query_scalar(AssertSqlSafe(in_schema(
        "SELECT count(*) FROM {schema}.jenny_leases",
    )))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert!(leases > 0, "slots were leased in Postgres");
    // A policy lets the task escalate, and nothing else, and nobody else the same way.
    let placement = Placement {
        team: ScopeId::new("acme.support").unwrap(),
        tenant: ScopeId::new("acme").unwrap(),
        is_team: true,
    };
    let ask = |principal: jenny::Principal, action: &'static str| {
        let cx = Context::new()
            .with_principal(principal)
            .with_authorizer(policies.clone());
        let request = AccessRequest::new(action, access::resource(TICKET, &second, &placement));
        async move { cx.authorize(&request).await }
    };
    assert!(ask(tasks.clone(), action::ESCALATE).await.is_ok());
    assert!(matches!(
        ask(tasks, action::RESOLVE).await,
        Err(DomainError::Forbidden { .. })
    ));
    assert!(matches!(
        ask(events, action::ESCALATE).await,
        Err(DomainError::Forbidden { .. })
    ));

    // --- an integration's key: its tenant, and `ticket.open`, nothing else ----------
    // ANCHOR: key_restriction
    // As `helpdesk keys mint --owner crm-bridge --scope acme --action ticket.open
    // --attr 'roles=["Integration"]'` mints it: jenny's own policies hold the key to the
    // scope and the action, whatever the service's policies grant its owner (ADR-023).
    let key = run.key("crm-bridge", &["acme"], &[action::OPEN]);
    let (status, opened) = api
        .open(&key, "acme.support", "Payment failed", "high")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{opened}");
    assert_eq!(opened["requester"], "crm-bridge");
    let from_key = opened["id"].as_str().unwrap().to_string();
    let (status, _) = api.open(&key, "acme.billing", "Another team", "low").await;
    assert_eq!(status, StatusCode::CREATED, "any team of its tenant");
    assert_eq!(
        api.open(&key, "globex.support", "Elsewhere", "low").await.0,
        StatusCode::FORBIDDEN,
        "not outside the key's tenant, though its owner may"
    );
    assert_eq!(
        api.get(&key, &format!("/api/tickets/{from_key}")).await.0,
        StatusCode::FORBIDDEN,
        "not reading, though its owner may"
    );
    // ANCHOR_END: key_restriction
    // The same owner unrestricted: what refused the key above was the key.
    let unrestricted = run.key("crm-bridge", &[], &[]);
    assert_eq!(
        api.open(&unrestricted, "globex.support", "Elsewhere", "low")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        api.get(&unrestricted, &format!("/api/tickets/{from_key}"))
            .await
            .0,
        StatusCode::OK
    );
    // Revoked by the operator: refused from then on.
    let token = key.trim_start_matches("ApiKey ");
    let jti = jsonwebtoken::dangerous::insecure_decode::<Value>(token)
        .unwrap()
        .claims["jti"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = api
        .send(
            &olivia,
            Method::DELETE,
            &format!("/j/keys/{jti}"),
            Some(json!({ "key": token })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        api.open(&key, "acme.support", "Again", "low").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.open(&unrestricted, "acme.support", "Still fine", "low")
            .await
            .0,
        StatusCode::CREATED,
        "only that key"
    );

    // ANCHOR: dead_letter
    // --- a notification that keeps failing ends in the dead letters ------------------
    // A ticket whose stored document breaks a value object no longer loads: the
    // notifier fails, is retried after 1 s and 5 s, and the third failure is the last.
    let (_, broken) = api
        .open(&alice, "acme.support", "About to break", "low")
        .await;
    let broken = broken["id"].as_str().unwrap().to_string();
    sqlx::query(AssertSqlSafe(in_schema(
        "UPDATE {schema}.tickets SET document = jsonb_set(document, '{subject}', '\" \"') \
         WHERE id = $1",
    )))
    .bind(&broken)
    .execute(&admin)
    .await
    .unwrap();
    let event = Uuid::new_v4().to_string();
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("event-id", event.as_str());
    headers.insert("event-name", "ticket.escalated");
    let payload = json!({
        "id": broken, "team": "acme.support", "priority": "low", "reason": "agent",
    });
    jetstream
        .publish_with_headers(
            subject("ticket.escalated"),
            headers,
            payload.to_string().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    let dead = eventually("the dead letter", || {
        let js = js.clone();
        let subject = format!("{stream}.dead");
        async move { js.get_last_raw_message_by_subject(&subject).await.ok() }
    })
    .await;
    let header = |name: &str| dead.headers.get(name).map(|v| v.as_str().to_string());
    assert_eq!(header("event-id"), Some(event));
    assert_eq!(header("dead-letter-deliveries").as_deref(), Some("3"));
    assert_eq!(
        header("dead-letter-subject"),
        Some(subject("ticket.escalated"))
    );
    assert!(header("dead-letter-reason").is_some());
    let payload: Value = serde_json::from_slice(&dead.payload).unwrap();
    assert_eq!(payload["id"], broken.as_str());
    // ANCHOR_END: dead_letter

    one.stop().await;
    two.stop().await;
}
