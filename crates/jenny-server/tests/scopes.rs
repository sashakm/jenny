//! Stored scopes through the runtime (ADR-025): `security.scopes` and `with_scopes`, the
//! `scopes` endpoint group, the readiness check, and the authorizer seeing each write.
#![cfg(feature = "security")]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use jenny_core::domain::{AuthenticationError, Credentials, Membership, Principal, Scope};
use jenny_core::memory::Memory;
use jenny_core::port::StoreScopes;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

/// A server with `policies` in a file of their own, and `extra` under `security`.
fn server(dir: &std::path::Path, policies: &str, extra: &str) -> anyhow::Result<JennyServer> {
    let file = dir.join("policies.cedar");
    std::fs::write(&file, policies).unwrap();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "server:\n  shutdown_delay_seconds: 0\nsecurity:\n  policies:\n    files: [{}]\n{extra}",
            file.display()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(config.to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_SCOPES_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("scopes-test", "1.0.0"),
    )
}

/// `ApiKey <name>` is the user `<name>`.
struct Keys;

#[async_trait]
impl Authenticator for Keys {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        match credentials {
            Credentials::ApiKey(name) => Ok(Principal::builder(name.as_str()).build()),
            _ => Err(AuthenticationError::unauthenticated("API keys only")),
        }
    }
}

/// `admin` manages scopes; members of a scope read the notes in it.
const POLICIES: &str = r#"
permit (principal == User::"admin", action, resource is Scope);
permit (principal, action == Action::"read", resource)
  when { principal in Scope::"acme" && resource in Scope::"acme" };
"#;

const SCOPES: &str =
    "  scopes:\n    store: memory\n    refresh_interval: 1\n    max_staleness: 5\n";

/// The status, the `ETag` if any, and the JSON body.
async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    caller: Option<&str>,
    body: Option<Value>,
) -> (u16, Option<String>, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(caller) = caller {
        head.push_str(&format!("Authorization: ApiKey {caller}\r\n"));
    }
    stream
        .write_all(format!("{head}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let etag = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("etag")
            .then(|| value.trim().to_string())
    });
    (
        status,
        etag,
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}

/// `request` as the admin, with an `If-Match`.
async fn request_if_match(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    tag: &str,
    body: Value,
) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.to_string();
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Authorization: ApiKey admin\r\nIf-Match: {tag}\r\nContent-Length: {}\r\n",
        body.len()
    );
    stream
        .write_all(format!("{head}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

async fn reads(authorizer: &dyn Authorizer, who: &str, scope: &str) -> bool {
    let note = Resource::new("Note", 1).within(Resource::new("Scope", scope));
    authorizer
        .authorize(
            &Principal::builder(who).build(),
            &AccessRequest::new("read", note),
        )
        .await
        .is_ok()
}

#[tokio::test]
async fn the_endpoints_manage_scopes_and_the_authorizer_sees_each_write_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(dir.path(), POLICIES, SCOPES).unwrap();
    server.with_authenticator(Arc::new(Keys));
    let authorizer = server.authorizer().unwrap().clone();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // Created by the admin only, with a version; a second time is a conflict.
    let (status, etag, body) = request(
        addr,
        "POST",
        "/j/scopes",
        Some("admin"),
        Some(json!({ "id": "acme", "name": "ACME" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(etag.as_deref(), Some("\"1\""));
    assert_eq!(
        body,
        json!({ "id": "acme", "parents": [], "open_grants": false, "name": "ACME" })
    );
    for (caller, scope, expected) in [
        (
            Some("admin"),
            json!({ "id": "sales", "parents": ["acme"] }),
            201,
        ),
        (Some("admin"), json!({ "id": "acme" }), 409),
        (
            Some("admin"),
            json!({ "id": "x", "parents": ["nowhere"] }),
            400,
        ),
        (Some("admin"), json!({ "id": "a/b" }), 400),
        (Some("admin"), json!({ "id": "x", "extra": true }), 400),
        (Some("u-1"), json!({ "id": "mine" }), 403),
        (None, json!({ "id": "mine" }), 401),
    ] {
        let (status, _, body) = request(addr, "POST", "/j/scopes", caller, Some(scope)).await;
        assert_eq!(status, expected, "{body}");
    }

    // A member, at once: the authorizer sees it before any refresh.
    assert!(!reads(authorizer.as_ref(), "u-1", "sales").await);
    let (status, _, _) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/u-1",
        Some("admin"),
        None,
    )
    .await;
    assert_eq!(status, 204);
    assert!(
        reads(authorizer.as_ref(), "u-1", "sales").await,
        "sales is in acme"
    );
    let (status, _, _) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/u-1",
        Some("u-1"),
        None,
    )
    .await;
    assert_eq!(status, 403);
    let (status, _, _) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/scopes-test%2Ftasks?kind=system",
        Some("admin"),
        None,
    )
    .await;
    assert_eq!(status, 204);

    let (status, etag, body) = request(addr, "GET", "/j/scopes/sales", Some("admin"), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(etag.as_deref(), Some("\"1\""));
    assert_eq!(
        body,
        json!({
            "id": "sales", "parents": ["acme"], "open_grants": false,
            "members": [{ "kind": "system", "id": "scopes-test/tasks" }, { "kind": "user", "id": "u-1" }]
        })
    );
    assert_eq!(
        request(addr, "GET", "/j/scopes/nowhere", Some("admin"), None)
            .await
            .0,
        404
    );
    // A query a member route does not take is a problem document too.
    let (status, _, body) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/u-1?kind=robot",
        Some("admin"),
        None,
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["type"], "urn:jenny:problem:invalid", "{body}");

    // A parent that closes a cycle, a scope with children: conflicts.
    let (status, _, body) = request(
        addr,
        "PUT",
        "/j/scopes/acme/parents",
        Some("admin"),
        Some(json!(["sales"])),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        request(addr, "DELETE", "/j/scopes/acme", Some("admin"), None)
            .await
            .0,
        409
    );

    // A version that has moved on is refused.
    let (status, body) =
        request_if_match(addr, "PUT", "/j/scopes/sales/parents", "\"7\"", json!([])).await;
    assert_eq!(status, 412, "{body}");

    // Out of acme: the member's access goes with it, at once.
    let (status, etag, body) = request(
        addr,
        "PUT",
        "/j/scopes/sales/parents",
        Some("admin"),
        Some(json!([])),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(etag.as_deref(), Some("\"2\""));
    assert!(!reads(authorizer.as_ref(), "u-1", "sales").await);

    // Members first, then the scope.
    assert_eq!(
        request(addr, "DELETE", "/j/scopes/sales", Some("admin"), None)
            .await
            .0,
        409
    );
    for member in ["u-1", "scopes-test%2Ftasks?kind=system"] {
        let path = format!("/j/scopes/sales/members/{member}");
        assert_eq!(
            request(addr, "DELETE", &path, Some("admin"), None).await.0,
            204
        );
    }
    assert_eq!(
        request(addr, "DELETE", "/j/scopes/sales", Some("admin"), None)
            .await
            .0,
        204
    );
    assert_eq!(
        request(addr, "GET", "/j/scopes/sales", Some("admin"), None)
            .await
            .0,
        404
    );

    // Readiness reports the scopes.
    let (status, _, body) = request(addr, "GET", "/j/health/status", None, None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.to_string().contains("\"scopes\""), "{body}");

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn with_scopes_takes_the_services_stores_and_a_write_elsewhere_arrives_on_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(
        dir.path(),
        POLICIES,
        "  scopes:\n    refresh_interval: 1\n    max_staleness: 5\n",
    )
    .unwrap();
    let scopes = Arc::new(Memory::<Scope>::new());
    let memberships = Arc::new(Memory::<Membership>::new());
    server
        .with_scopes(StoreScopes::shared(scopes.clone(), memberships.clone()))
        .unwrap();
    let admin = server.scope_admin().unwrap().expect("configured");
    let authorizer = server.authorizer().unwrap().clone();
    let parts = server.bind().await.unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // Another replica writes straight into the stores.
    let other = jenny_core::scopes::ScopeAdmin::new(
        Arc::new(StoreScopes::shared(scopes, memberships)),
        jenny_core::port::Events::new(Arc::new(jenny_core::testing::RecordedEvents::default())),
    );
    let cx = jenny_core::port::Context::new()
        .with_principal(Principal::builder("admin").build())
        .with_authorizer(authorizer.clone());
    other
        .create(
            Scope::new(jenny_core::domain::ScopeId::new("acme").unwrap()),
            &cx,
        )
        .await
        .unwrap();
    other
        .add_member(
            &jenny_core::domain::ScopeId::new("acme").unwrap(),
            jenny_core::domain::Member::user("u-2"),
            &cx,
        )
        .await
        .unwrap();
    // Not seen before a refresh: the authorizer's unit tests check that without a clock
    // that can race; here, only that the refresh task brings it in.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !reads(authorizer.as_ref(), "u-2", "acme").await {
        assert!(tokio::time::Instant::now() < deadline, "never refreshed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(admin);

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn misconfigured_scopes_stop_the_service() {
    let dir = tempfile::tempdir().unwrap();

    // Neither a store nor with_scopes.
    let error = server(dir.path(), POLICIES, "  scopes: {}\n")
        .unwrap()
        .bind()
        .await
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("names no `store`"),
        "{error:#}"
    );

    // Both.
    let mut both = server(dir.path(), POLICIES, SCOPES).unwrap();
    let error = both
        .with_scopes(StoreScopes::new(
            Memory::<Scope>::new(),
            Memory::<Membership>::new(),
        ))
        .err()
        .unwrap();
    assert!(error.to_string().contains("choose one"), "{error}");

    // A schema that does not declare `Scope`.
    let schema = dir.path().join("schema.cedarschema");
    std::fs::write(&schema, "entity User; entity Note;").unwrap();
    let error = server(
        dir.path(),
        "permit (principal, action, resource);",
        &format!("    schema: {}\n{SCOPES}", schema.display()),
    )
    .unwrap()
    .bind()
    .await
    .err()
    .unwrap();
    assert!(
        format!("{error:#}").contains("must declare `Scope`"),
        "{error:#}"
    );

    // Without `security.policies`, nothing to attach them to.
    let config = dir.path().join("bare.yaml");
    std::fs::write(&config, "security:\n  scopes:\n    store: memory\n").unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(config.to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_SCOPES_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let config = source.server_config(&args).unwrap();
    let error = JennyServer::from_config(config, source, jenny_core::Service::new("t", "1"))
        .unwrap()
        .bind()
        .await
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("need `security.policies`"),
        "{error:#}"
    );
}

/// The test URL, or `None` (and a note) without it; under `CI` it must be set.
#[allow(dead_code)]
fn backend_url(variable: &str) -> Option<String> {
    match std::env::var(variable) {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("CI").is_some() => panic!("{variable} must be set in CI"),
        Err(_) => {
            eprintln!("skipping: {variable} is not set");
            None
        }
    }
}

/// Writes through `scope_admin`, seen by the authorizer: what a configured store must do.
#[cfg(any(feature = "persistence", feature = "messaging"))]
async fn a_member_reads_through(server: &mut JennyServer) -> jenny_server::ServerParts {
    let admin = server.scope_admin().unwrap().expect("configured");
    let authorizer = server.authorizer().unwrap().clone();
    let parts = std::mem::replace(server, placeholder())
        .bind()
        .await
        .unwrap();
    let cx = jenny_core::port::Context::new()
        .with_principal(Principal::builder("admin").build())
        .with_authorizer(authorizer.clone());
    let acme = jenny_core::domain::ScopeId::new("acme").unwrap();
    admin.create(Scope::new(acme.clone()), &cx).await.unwrap();
    admin
        .add_member(&acme, jenny_core::domain::Member::user("u-3"), &cx)
        .await
        .unwrap();
    assert!(reads(authorizer.as_ref(), "u-3", "acme").await);
    assert!(!reads(authorizer.as_ref(), "u-4", "acme").await);
    parts
}

/// A server that is never bound, to move the real one out of a `&mut`.
#[cfg(any(feature = "persistence", feature = "messaging"))]
fn placeholder() -> JennyServer {
    let dir = tempfile::tempdir().unwrap();
    server(dir.path(), POLICIES, "").unwrap()
}

/// `security.scopes.store: postgres`: the tables `jenny_scopes` and
/// `jenny_scope_memberships`, created by `bind`, in a schema of its own. Needs
/// `JENNY_TEST_POSTGRES_URL`.
#[cfg(feature = "persistence")]
#[tokio::test]
async fn postgres_configured_scopes_live_in_their_tables() {
    use jenny_persistence::sqlx;
    let Some(url) = backend_url("JENNY_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let schema = format!("scopes_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(
        dir.path(),
        POLICIES,
        &format!(
            "  scopes:\n    store: postgres\npersistence:\n  postgres:\n    url: \"{scoped}\"\n"
        ),
    )
    .unwrap();
    let parts = a_member_reads_through(&mut server).await;
    let count = |table: &'static str| {
        let admin = admin.clone();
        let schema = schema.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM \"{schema}\".{table}"
            )))
            .fetch_one(&admin)
            .await
            .unwrap()
        }
    };
    assert_eq!(count("jenny_scopes").await, 1);
    assert_eq!(count("jenny_scope_memberships").await, 1);
    drop(parts);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{schema}\" CASCADE"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

/// `security.scopes.store: nats`: the buckets `<namespace>-scopes` and
/// `<namespace>-scope-memberships`, in a namespace of its own. Needs `JENNY_TEST_NATS_URL`.
#[cfg(feature = "messaging")]
#[tokio::test]
async fn nats_configured_scopes_live_in_their_buckets() {
    let Some(url) = backend_url("JENNY_TEST_NATS_URL") else {
        return;
    };
    let namespace = format!("scopes-{}", uuid::Uuid::new_v4().simple());
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(
        dir.path(),
        POLICIES,
        &format!(
            "  scopes:\n    store: nats\nmessaging:\n  namespace: {namespace}\n  nats:\n    url: \"{url}\"\n"
        ),
    )
    .unwrap();
    let parts = a_member_reads_through(&mut server).await;
    drop(parts);
    let jetstream = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
    for bucket in [
        jenny_server::scopes::scopes_bucket(&namespace),
        jenny_server::scopes::memberships_bucket(&namespace),
    ] {
        let store = jetstream.get_key_value(&bucket).await.unwrap();
        assert!(store.keys().await.is_ok(), "{bucket}");
        jetstream.delete_key_value(&bucket).await.unwrap();
    }
}
