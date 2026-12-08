//! Stored scopes through the runtime (ADR-025): `security.scopes` and `with_scopes`, the
//! `scopes` endpoint group, the readiness check, and the authorizer seeing each write.
#![cfg(feature = "security")]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use jenny_core::domain::{
    AuthenticationError, Credentials, Membership, PolicyLink, Principal, Scope,
};
use jenny_core::memory::Memory;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};
use jenny_core::port::{StorePolicyLinks, StoreScopes};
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

/// `admin` manages scopes; members of a scope read the notes in it; `reader` can be
/// delegated, by `delegate` within `team`.
const POLICIES: &str = r#"
permit (principal == User::"admin", action, resource is Scope);
permit (principal, action == Action::"read", resource)
  when { principal in Scope::"acme" && resource in Scope::"acme" };

@id("reader")
@delegable
@description("Read the notes of a scope")
permit (principal in ?principal, action == Action::"read", resource in ?resource);

@id("not-delegable")
permit (principal in ?principal, action, resource in ?resource);

@id("delegates")
permit (
  principal == User::"delegate",
  action in [Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"],
  resource in Scope::"team"
);

@id("banned")
forbid (principal == User::"banned", action, resource);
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
    // A certificate of the same id as a user is a member of its own (ADR-023).
    let (status, _, _) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/u-1?kind=certificate",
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
            "members": [
                { "kind": "certificate", "id": "u-1" },
                { "kind": "system", "id": "scopes-test/tasks" },
                { "kind": "user", "id": "u-1" }
            ]
        })
    );
    assert_eq!(
        request(addr, "GET", "/j/scopes/nowhere", Some("admin"), None)
            .await
            .0,
        404
    );
    // A segment that is not UTF-8 once decoded is a 400 problem document, not axum's
    // plain text (#134).
    let (status, _, body) = request(addr, "GET", "/j/scopes/%FF", Some("admin"), None).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["type"], "urn:jenny:problem:invalid", "{body}");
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
    for member in [
        "u-1",
        "scopes-test%2Ftasks?kind=system",
        "u-1?kind=certificate",
    ] {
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
    assert!(
        server.policy_delegation().unwrap().is_none(),
        "nothing to delegate without policy links"
    );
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

/// Stored scopes whose store cannot be read while `down` holds.
struct Outage {
    inner: StoreScopes,
    down: Arc<std::sync::atomic::AtomicBool>,
}

macro_rules! outage_store {
    ($aggregate:ty) => {
        #[async_trait]
        impl jenny_core::port::Store<$aggregate> for Outage {
            async fn find(
                &self,
                id: &<$aggregate as jenny_core::domain::Aggregate>::Id,
            ) -> jenny_core::domain::DomainResult<Option<jenny_core::port::Loaded<$aggregate>>>
            {
                jenny_core::port::Store::<$aggregate>::find(&self.inner, id).await
            }
            async fn insert(
                &self,
                aggregate: $aggregate,
            ) -> jenny_core::domain::DomainResult<jenny_core::port::Loaded<$aggregate>> {
                jenny_core::port::Store::<$aggregate>::insert(&self.inner, aggregate).await
            }
            async fn save(
                &self,
                aggregate: jenny_core::port::Loaded<$aggregate>,
            ) -> jenny_core::domain::DomainResult<jenny_core::port::Loaded<$aggregate>> {
                jenny_core::port::Store::<$aggregate>::save(&self.inner, aggregate).await
            }
            async fn remove(
                &self,
                id: &<$aggregate as jenny_core::domain::Aggregate>::Id,
                expected: Option<jenny_core::port::Version>,
            ) -> jenny_core::domain::DomainResult<$aggregate> {
                jenny_core::port::Store::<$aggregate>::remove(&self.inner, id, expected).await
            }
            async fn list(
                &self,
                criteria: &jenny_core::domain::Criteria,
            ) -> jenny_core::domain::DomainResult<Vec<$aggregate>> {
                jenny_core::port::Store::<$aggregate>::list(&self.inner, criteria).await
            }
        }
    };
}
outage_store!(Scope);
outage_store!(Membership);

#[async_trait]
impl jenny_core::port::Scopes for Outage {
    async fn all_scopes(&self) -> jenny_core::domain::DomainResult<Vec<Scope>> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(jenny_core::domain::DomainError::internal(
                "the store is down",
            ));
        }
        self.inner.all_scopes().await
    }
}

/// The status and the `Retry-After` header of a `GET`, as `caller`.
async fn retry_after(
    addr: std::net::SocketAddr,
    path: &str,
    caller: &str,
) -> (u16, Option<String>) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head =
        format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: ApiKey {caller}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let retry_after = response.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("retry-after")
            .then(|| value.trim().to_string())
    });
    (status, retry_after)
}

#[tokio::test]
async fn while_the_scopes_are_stale_the_endpoints_answer_503_with_retry_after_then_recover() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(
        dir.path(),
        POLICIES,
        "  scopes:\n    refresh_interval: 1\n    max_staleness: 2\n",
    )
    .unwrap();
    server.with_authenticator(Arc::new(Keys));
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    server
        .with_scopes(Outage {
            inner: StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new()),
            down: down.clone(),
        })
        .unwrap();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // The first load failed: Cedar cannot decide, so not even the admin gets a 403.
    assert_eq!(
        retry_after(addr, "/j/scopes/acme", "admin").await,
        (503, Some("1".to_string()))
    );
    assert_eq!(
        retry_after(addr, "/j/scopes/acme", "nobody").await,
        (503, Some("1".to_string()))
    );

    // The store is back: the refresh task loads the scopes, and the answers are Cedar's.
    down.store(false, std::sync::atomic::Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (status, _) = retry_after(addr, "/j/scopes/acme", "admin").await;
        if status != 503 {
            assert_eq!(
                status, 404,
                "the admin may read a scope that does not exist"
            );
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never recovered");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        retry_after(addr, "/j/scopes/acme", "nobody").await,
        (403, None)
    );

    // Down again: the scopes in force serve until `max_staleness`, then 503 again.
    down.store(true, std::sync::atomic::Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match retry_after(addr, "/j/scopes/acme", "admin").await {
            (503, retry) => {
                assert_eq!(retry.as_deref(), Some("1"));
                break;
            }
            (status, _) => assert_eq!(status, 404, "served from the scopes in force"),
        }
        assert!(tokio::time::Instant::now() < deadline, "never went stale");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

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
    // Links come with the configured store, and need scopes first.
    let error = both
        .with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))
        .err()
        .unwrap();
    assert!(error.to_string().contains("with_scopes"), "{error}");
    let mut configured = server(dir.path(), POLICIES, SCOPES).unwrap();
    assert!(configured.policy_delegation().unwrap().is_some());
    let error = configured
        .with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))
        .err()
        .unwrap();
    assert!(error.to_string().contains("configured already"), "{error}");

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
    let delegation = server.policy_delegation().unwrap().expect("configured");
    let policies = server.policies().unwrap().clone();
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
    // A link, through the store beside the scopes: applied at once.
    let link = delegation
        .link(
            &acme,
            jenny_core::delegation::NewLink::new("reader")
                .to(jenny_core::domain::Grantee::user("u-3")),
            &cx,
        )
        .await
        .unwrap();
    assert_eq!(policies.link_ids(), [link.id().to_string()]);
    // A merge, through the same stores: `old` (with a child and a member) into `new`.
    let scope = |name: &str| jenny_core::domain::ScopeId::new(name).unwrap();
    for created in [
        Scope::new(scope("old")),
        Scope::new(scope("new")),
        Scope::new(scope("old.kid")).with_parent(scope("old")),
    ] {
        admin.create(created, &cx).await.unwrap();
    }
    admin
        .add_member(&scope("old"), jenny_core::domain::Member::user("u-5"), &cx)
        .await
        .unwrap();
    let merged = admin
        .merge(&scope("old"), &scope("new"), &cx)
        .await
        .unwrap();
    assert_eq!(merged.moved_children, [scope("old.kid")]);
    assert!(admin.read(&scope("old"), &cx).await.is_err());
    assert_eq!(
        admin.read(&scope("new"), &cx).await.unwrap().members,
        [jenny_core::domain::Member::user("u-5")]
    );
    parts
}

/// A server that is never bound, to move the real one out of a `&mut`.
#[cfg(any(feature = "persistence", feature = "messaging"))]
fn placeholder() -> JennyServer {
    let dir = tempfile::tempdir().unwrap();
    server(dir.path(), POLICIES, "").unwrap()
}

/// `security.scopes.store: postgres`: the tables `jenny_scopes`,
/// `jenny_scope_memberships` and `jenny_policy_links`, created by `bind`, in a schema of
/// its own. Needs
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
    // `acme`, `new` and `new`'s child `old.kid`; `old` was merged away.
    assert_eq!(count("jenny_scopes").await, 3);
    assert_eq!(count("jenny_scope_memberships").await, 2);
    assert_eq!(count("jenny_policy_links").await, 1);
    drop(parts);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{schema}\" CASCADE"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

/// `security.scopes.store: nats`: the buckets `<namespace>-scopes`,
/// `<namespace>-scope-memberships` and `<namespace>-policy-links`, in a namespace of its
/// own. Needs `JENNY_TEST_NATS_URL`.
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
        jenny_server::scopes::policy_links_bucket(&namespace),
    ] {
        let store = jetstream.get_key_value(&bucket).await.unwrap();
        assert!(store.keys().await.is_ok(), "{bucket}");
        jetstream.delete_key_value(&bucket).await.unwrap();
    }
}

/// The link endpoints (ADR-025, #46): a delegate links a delegable template within the
/// scope it may delegate in, the grant applies at once, and unlinking revokes it.
#[tokio::test]
async fn the_link_endpoints_delegate_within_a_scope() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(
        dir.path(),
        POLICIES,
        &format!("{SCOPES}    max_links_per_scope: 2\n"),
    )
    .unwrap();
    server.with_authenticator(Arc::new(Keys));
    let authorizer = server.authorizer().unwrap().clone();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // `team` ⊃ `team.a`, with `u-1` in `team.a`; `acme` beside it, with `u-2`.
    for scope in [
        json!({ "id": "team" }),
        json!({ "id": "team.a", "parents": ["team"] }),
        json!({ "id": "team.c", "parents": ["team"] }),
        json!({ "id": "acme" }),
    ] {
        let (status, _, body) =
            request(addr, "POST", "/j/scopes", Some("admin"), Some(scope)).await;
        assert_eq!(status, 201, "{body}");
    }
    for (scope, member) in [("team.a", "u-1"), ("acme", "u-2")] {
        let path = format!("/j/scopes/{scope}/members/{member}");
        assert_eq!(
            request(addr, "PUT", &path, Some("admin"), None).await.0,
            204
        );
    }
    assert!(!reads(authorizer.as_ref(), "u-1", "team").await);

    // Refused: what is not delegable, outside the scope, or not the delegate's to do.
    let reader_for =
        |who: &str| json!({ "template": "reader", "principal": { "kind": "user", "id": who } });
    for (caller, scope, link, expected) in [
        (
            Some("delegate"),
            "team",
            json!({ "template": "nowhere", "principal": { "kind": "user", "id": "u-1" } }),
            400,
        ),
        (
            Some("delegate"),
            "team",
            json!({ "template": "not-delegable", "principal": { "kind": "user", "id": "u-1" } }),
            400,
        ),
        (Some("delegate"), "team", reader_for("u-2"), 400),
        (
            Some("delegate"),
            "team",
            json!({ "template": "reader", "resource": "acme", "principal": { "kind": "user", "id": "u-1" } }),
            400,
        ),
        (
            Some("delegate"),
            "team",
            json!({ "template": "reader" }),
            400,
        ),
        (
            Some("delegate"),
            "team",
            json!({ "template": "reader", "extra": 1 }),
            400,
        ),
        (Some("delegate"), "acme", reader_for("u-2"), 403),
        (Some("u-1"), "team", reader_for("u-1"), 403),
        (None, "team", reader_for("u-1"), 401),
        (Some("admin"), "nowhere", reader_for("u-1"), 404),
    ] {
        let path = format!("/j/scopes/{scope}/links");
        let (status, _, body) = request(addr, "POST", &path, caller, Some(link.clone())).await;
        assert_eq!(status, expected, "{caller:?} {scope} {link}: {body}");
    }

    // Linked for a member of the nested scope: it grants at once.
    let (status, etag, body) = request(
        addr,
        "POST",
        "/j/scopes/team/links",
        Some("delegate"),
        Some(reader_for("u-1")),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(etag.as_deref(), Some("\"1\""));
    let link = body["id"].as_str().unwrap().to_string();
    assert_eq!(body["template"], "reader");
    assert_eq!(body["scope"], "team");
    assert_eq!(body["resource"], "team");
    assert_eq!(
        body["created_by"],
        json!({ "kind": "user", "id": "delegate" })
    );
    assert!(reads(authorizer.as_ref(), "u-1", "team").await, "at once");
    assert!(reads(authorizer.as_ref(), "u-1", "team.a").await);
    assert!(!reads(authorizer.as_ref(), "u-1", "acme").await);
    assert!(!reads(authorizer.as_ref(), "u-3", "team").await);

    // The listing: the scope's links and the delegable templates, nothing else.
    let (status, _, list) =
        request(addr, "GET", "/j/scopes/team/links", Some("delegate"), None).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["links"].as_array().unwrap().len(), 1);
    assert_eq!(list["links"][0]["id"], link.as_str());
    let templates = list["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 1, "{list}");
    assert_eq!(templates[0]["id"], "reader");
    assert_eq!(templates[0]["description"], "Read the notes of a scope");
    assert_eq!(templates[0]["principal_slot"], true);
    let shown = list.to_string();
    for hidden in ["banned", "forbid", "not-delegable", "delegates", "acme"] {
        assert!(!shown.contains(hidden), "{hidden}: {shown}");
    }
    assert_eq!(
        request(addr, "GET", "/j/scopes/team/links", Some("u-1"), None)
            .await
            .0,
        403
    );

    // At most `max_links_per_scope` (2 here).
    let (status, _, body) = request(
        addr,
        "POST",
        "/j/scopes/team/links",
        Some("delegate"),
        Some(json!({ "template": "reader", "resource": "team.c", "principal": { "kind": "scope", "id": "team.a" } })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let second = body["id"].as_str().unwrap().to_string();
    let (status, _, body) = request(
        addr,
        "POST",
        "/j/scopes/team/links",
        Some("delegate"),
        Some(reader_for("u-1")),
    )
    .await;
    assert_eq!(status, 409, "{body}");

    // A scope a link names is not deleted, so its id can never revive the link.
    let (status, _, body) = request(addr, "DELETE", "/j/scopes/team.c", Some("admin"), None).await;
    assert_eq!(status, 409, "{body}");

    // Unlinked, the grant goes at once; a second time, the link is not there.
    for id in [&link, &second] {
        let path = format!("/j/scopes/team/links/{id}");
        assert_eq!(
            request(addr, "DELETE", &path, Some("delegate"), None)
                .await
                .0,
            204
        );
    }
    assert!(!reads(authorizer.as_ref(), "u-1", "team").await, "revoked");
    assert_eq!(
        request(addr, "DELETE", "/j/scopes/team.c", Some("admin"), None)
            .await
            .0,
        204
    );
    let path = format!("/j/scopes/team/links/{link}");
    assert_eq!(
        request(addr, "DELETE", &path, Some("delegate"), None)
            .await
            .0,
        404
    );
    assert_eq!(
        request(
            addr,
            "DELETE",
            "/j/scopes/team/links/a.b",
            Some("delegate"),
            None
        )
        .await
        .0,
        400
    );

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}

/// Merging over HTTP (ADR-025, #47): `POST /j/scopes/{a}/merge` moves A's children and
/// members to B and removes A, refused while a link or a policy names A.
#[tokio::test]
async fn the_merge_endpoint_moves_a_scope_into_another_or_says_why_not() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(dir.path(), POLICIES, SCOPES).unwrap();
    server.with_authenticator(Arc::new(Keys));
    let authorizer = server.authorizer().unwrap().clone();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // `acme` ⊃ `sales` ⊃ `east`, `u-1` in `sales`; `team` beside them.
    for scope in [
        json!({ "id": "acme" }),
        json!({ "id": "sales", "parents": ["acme"] }),
        json!({ "id": "east", "parents": ["sales"] }),
        json!({ "id": "team" }),
    ] {
        let (status, _, body) =
            request(addr, "POST", "/j/scopes", Some("admin"), Some(scope)).await;
        assert_eq!(status, 201, "{body}");
    }
    let (status, _, _) = request(
        addr,
        "PUT",
        "/j/scopes/sales/members/u-1",
        Some("admin"),
        None,
    )
    .await;
    assert_eq!(status, 204);
    assert!(reads(authorizer.as_ref(), "u-1", "acme").await);

    let merge = |from: &str| format!("/j/scopes/{from}/merge");
    for (caller, from, body, expected) in [
        (Some("admin"), "sales", json!({ "into": "sales" }), 409),
        (Some("admin"), "sales", json!({ "into": "east" }), 409),
        // The policies name `Scope::"acme"`.
        (Some("admin"), "acme", json!({ "into": "team" }), 409),
        (Some("admin"), "sales", json!({ "into": "nowhere" }), 404),
        (Some("admin"), "sales", json!({ "into": "a b" }), 400),
        (Some("admin"), "sales", json!({ "to": "team" }), 400),
        (Some("u-1"), "sales", json!({ "into": "team" }), 403),
        (None, "sales", json!({ "into": "team" }), 401),
    ] {
        let (status, _, answer) =
            request(addr, "POST", &merge(from), caller, Some(body.clone())).await;
        assert_eq!(status, expected, "{from} {body}: {answer}");
    }
    let (_, _, answer) = request(
        addr,
        "POST",
        &merge("acme"),
        Some("admin"),
        Some(json!({ "into": "team" })),
    )
    .await;
    assert!(
        answer.to_string().contains("Scope::\\\"acme\\\""),
        "{answer}"
    );

    let (status, _, merged) = request(
        addr,
        "POST",
        &merge("sales"),
        Some("admin"),
        Some(json!({ "into": "team" })),
    )
    .await;
    assert_eq!(status, 200, "{merged}");
    assert_eq!(
        merged,
        json!({
            "from": "sales", "into": "team", "moved_children": ["east"],
            "moved_members": [{ "kind": "user", "id": "u-1" }]
        })
    );
    assert_eq!(
        request(addr, "GET", "/j/scopes/sales", Some("admin"), None)
            .await
            .0,
        404
    );
    let (_, _, team) = request(addr, "GET", "/j/scopes/team", Some("admin"), None).await;
    assert_eq!(team["members"], json!([{ "kind": "user", "id": "u-1" }]));
    let (_, _, east) = request(addr, "GET", "/j/scopes/east", Some("admin"), None).await;
    assert_eq!(east["parents"], json!(["team"]));
    // At once: `u-1` left `acme` with `sales`, whose parents did not move to `team`.
    assert!(!reads(authorizer.as_ref(), "u-1", "acme").await);

    // A link naming the scope blocks its merge.
    let (status, _, _) = request(
        addr,
        "POST",
        "/j/scopes/team/links",
        Some("delegate"),
        Some(json!({ "template": "reader", "principal": { "kind": "user", "id": "u-1" } })),
    )
    .await;
    assert_eq!(status, 201);
    let (status, _, answer) = request(
        addr,
        "POST",
        &merge("team"),
        Some("admin"),
        Some(json!({ "into": "acme" })),
    )
    .await;
    assert_eq!(status, 409, "{answer}");
    assert!(answer.to_string().contains("link-"), "{answer}");

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}
