//! Revoking signed API keys through the runtime (ADR-023, 3/5): the list in a store,
//! refreshed by every replica, the revoke endpoint, readiness and `keys revoke`.
//!
//! The Postgres and NATS tests need `JENNY_TEST_POSTGRES_URL` / `JENNY_TEST_NATS_URL`
//! (`just test-postgres`, `just test-nats`); without them they skip, and under `CI` fail.
#![cfg(feature = "security")]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::Parser;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal,
};
use jenny_core::port::outbound::Authenticator;
use jenny_security::authentication::signed_key::SignedKeys;
use jenny_security::{AuthenticationConfig, CedarAuthorizer};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

const ED25519: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/data/test-keys/ed25519.pem"
);

fn config_file(yaml: &str) -> tempfile::NamedTempFile {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    file
}

fn args(file: &tempfile::NamedTempFile) -> ServerArgs {
    ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_REVOCATION_NONE".into()),
        ..Default::default()
    }
}

fn server(file: &tempfile::NamedTempFile) -> anyhow::Result<JennyServer> {
    let args = args(file);
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("revoke-test", "1.0.0"),
    )
}

/// Signing keys with a revocation list in `store`, refreshed every second.
fn yaml(store: &str, extra: &str) -> String {
    format!(
        "service_name: revoke-test\nsecurity:\n  signed_keys:\n    max_ttl: 1d\n    keys:\n      - kid: k\n        path: {ED25519}\n    revocation:\n      store: {store}\n      refresh_interval: 1s\n      max_staleness: 10s\n{extra}"
    )
}

/// `ApiKey admin` and `ApiKey nobody` are users authenticated otherwise than with a
/// signed key; every other credential goes to the signed keys.
struct Callers(AuthenticationConfig);

#[async_trait]
impl Authenticator for Callers {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        let user = |id: &str, roles: &[&str]| {
            Principal::builder(id)
                .with_attribute("roles", roles)
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey))
        };
        match credentials {
            Credentials::ApiKey(key) if key == "admin" => Ok(user("admin-1", &["Admin"])),
            Credentials::ApiKey(key) if key == "nobody" => Ok(user("nobody", &[])),
            other => self.0.authenticate(other).await,
        }
    }
}

const POLICIES: &str = r#"
permit (principal in Role::"Admin", action, resource == Service::"revoke-test");
"#;

fn wired(file: &tempfile::NamedTempFile) -> (JennyServer, Arc<SignedKeys>) {
    let mut server = server(file).unwrap();
    let keys = server.signed_keys().expect("signed keys are configured");
    let authentication = AuthenticationConfig::default().with_signed_keys_enabled(keys.clone());
    server.with_authenticator(Arc::new(Callers(authentication)));
    server
        .with_authorizer(Arc::new(CedarAuthorizer::new(POLICIES).unwrap()))
        .unwrap();
    (server, keys)
}

/// The status and the JSON body.
async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(authorization) = authorization {
        head.push_str(&format!("Authorization: {authorization}\r\n"));
    }
    stream
        .write_all(format!("{head}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    (status, body)
}

/// A key minted for `owner`, with its `jti`, `exp` and the header value it travels in.
struct Minted {
    jti: String,
    exp: u64,
    key: String,
    header: String,
}

fn mint(keys: &SignedKeys, owner: &str) -> Minted {
    let minted = keys
        .mint_for(
            &Principal::builder(owner)
                .with_attribute("roles", ["Admin"])
                .build(),
            None,
            None,
            Duration::from_secs(3600),
        )
        .unwrap();
    Minted {
        jti: minted.id().to_string(),
        exp: minted.expires_at(),
        key: minted.key().to_string(),
        header: format!("ApiKey {}", minted.key()),
    }
}

/// Whether the key still authenticates: a signed key may never mint, so an accepted
/// one is refused with 403 and a refused one with 401.
async fn authenticates(addr: std::net::SocketAddr, key: &Minted) -> bool {
    let (status, body) = request(
        addr,
        "POST",
        "/j/keys",
        Some(&key.header),
        Some(json!({ "expires_in": 60 })),
    )
    .await;
    match status {
        403 => true,
        401 => false,
        other => panic!("{other}: {body}"),
    }
}

#[cfg(any(feature = "persistence", feature = "messaging"))]
async fn eventually_refused(addr: std::net::SocketAddr, key: &Minted) {
    for _ in 0..50 {
        if !authenticates(addr, key).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("`{}` was never refused", key.jti);
}

#[tokio::test]
async fn revoking_over_http_refuses_the_key_at_once() {
    let file = config_file(&yaml("memory", ""));
    let (server, keys) = wired(&file);
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let revoke = |key: Option<&str>, jti: &str, body: Value| {
        let (key, path) = (key.map(str::to_owned), format!("/j/keys/{jti}"));
        async move { request(addr, "DELETE", &path, key.as_deref(), Some(body)).await }
    };

    // Readiness names the list, which loaded before serving.
    let (status, ready) = request(addr, "GET", "/j/health/status", None, None).await;
    assert_eq!(status, 200, "{ready}");
    assert!(ready.to_string().contains("revocation-list"), "{ready}");

    // The owner revokes their own key, presented in full, authenticated with itself.
    let own = mint(&keys, "u-owner");
    assert!(authenticates(addr, &own).await);
    let (status, body) = revoke(Some(&own.header), &own.jti, json!({ "key": own.key })).await;
    assert_eq!(status, 204, "{body}");
    assert!(
        !authenticates(addr, &own).await,
        "refused on this replica at once"
    );
    // Again: no error, and the revoked key cannot authenticate to do it.
    assert_eq!(
        revoke(Some("ApiKey admin"), &own.jti, json!({ "key": own.key }))
            .await
            .0,
        204
    );
    assert_eq!(
        revoke(Some(&own.header), &own.jti, json!({ "key": own.key }))
            .await
            .0,
        401
    );

    // An administrator revokes by `jti` and `exp`, as Cedar permits `revoke-key`.
    let theirs = mint(&keys, "u-other");
    let (status, body) = revoke(
        Some("ApiKey admin"),
        &theirs.jti,
        json!({ "expires_at": theirs.exp, "reason": "leaked" }),
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert!(!authenticates(addr, &theirs).await);

    // Nobody else may, with or without the key.
    let victim = mint(&keys, "u-victim");
    assert_eq!(
        revoke(
            Some("ApiKey nobody"),
            &victim.jti,
            json!({ "expires_at": victim.exp })
        )
        .await
        .0,
        403
    );
    assert_eq!(
        revoke(
            Some("ApiKey nobody"),
            &victim.jti,
            json!({ "key": victim.key })
        )
        .await
        .0,
        403
    );
    // A signed key revokes only its owner's keys, presented in full.
    let sibling = mint(&keys, "u-victim");
    let (status, problem) = revoke(
        Some(&sibling.header),
        &victim.jti,
        json!({ "expires_at": victim.exp }),
    )
    .await;
    assert_eq!(status, 403, "{problem}");
    assert!(authenticates(addr, &victim).await);
    assert_eq!(
        revoke(
            Some(&sibling.header),
            &victim.jti,
            json!({ "key": victim.key })
        )
        .await
        .0,
        204
    );
    assert!(!authenticates(addr, &victim).await);
    assert!(authenticates(addr, &sibling).await, "only the one revoked");

    // What is malformed is refused before anything is stored.
    let spare = mint(&keys, "u-spare");
    assert_eq!(
        revoke(None, &spare.jti, json!({ "key": spare.key }))
            .await
            .0,
        401
    );
    for body in [
        json!({}),
        json!({ "key": spare.key, "expires_at": spare.exp }),
        json!({ "expires_at": "soon" }),
        json!({ "jti": spare.jti }),
    ] {
        assert_eq!(
            revoke(Some("ApiKey admin"), &spare.jti, body.clone())
                .await
                .0,
            400,
            "{body}"
        );
    }
    let (status, problem) = revoke(
        Some("ApiKey admin"),
        "another-jti",
        json!({ "key": spare.key }),
    )
    .await;
    assert_eq!(status, 422, "{problem}");
    // An `exp` that has passed revokes nothing, and says so; a `jti` no key has is
    // refused before any store sees it.
    let (status, problem) =
        revoke(Some("ApiKey admin"), &spare.jti, json!({ "expires_at": 1 })).await;
    assert_eq!(status, 422, "{problem}");
    let (status, problem) = revoke(
        Some("ApiKey admin"),
        "not%20a%3Ajti",
        json!({ "expires_at": spare.exp }),
    )
    .await;
    assert_eq!(status, 400, "{problem}");
    assert_eq!(
        revoke(
            Some("ApiKey admin"),
            &spare.jti,
            json!({ "key": "not.a.key" })
        )
        .await
        .0,
        422
    );
    assert!(authenticates(addr, &spare).await);

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn without_a_revocation_store_nothing_changes() {
    let file = config_file(&format!(
        "service_name: revoke-test\nsecurity:\n  signed_keys:\n    keys:\n      - kid: k\n        path: {ED25519}\n"
    ));
    let (server, keys) = wired(&file);
    assert!(keys.revocations().is_none());
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let key = mint(&keys, "u-1");
    assert!(authenticates(addr, &key).await);
    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/j/keys/{}", key.jti),
        Some("ApiKey admin"),
        Some(json!({ "expires_at": key.exp })),
    )
    .await;
    assert_eq!(status, 404, "no route to revoke without a store");
    let (_, ready) = request(addr, "GET", "/j/health/status", None, None).await;
    assert!(!ready.to_string().contains("revocation-list"), "{ready}");

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[test]
fn a_bad_revocation_section_stops_the_service() {
    let file = config_file(&yaml("memory", "").replace("max_staleness: 10s", "max_staleness: 1s"));
    let err = server(&file).err().unwrap().to_string();
    assert!(err.contains("max_staleness"), "{err}");
    let file = config_file(&yaml("redis", ""));
    assert!(server(&file).is_err());
}

#[cfg(not(feature = "persistence"))]
#[tokio::test]
async fn a_postgres_store_needs_the_persistence_feature() {
    let file = config_file(&yaml("postgres", ""));
    let err = server(&file)
        .unwrap()
        .bind()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("persistence"), "{err}");
}

#[cfg(feature = "persistence")]
#[tokio::test]
async fn a_postgres_store_needs_a_url() {
    let file = config_file(&yaml("postgres", ""));
    let err = server(&file)
        .unwrap()
        .bind()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("persistence.postgres.url"), "{err}");
}

#[cfg(feature = "messaging")]
#[tokio::test]
async fn a_nats_store_needs_a_url() {
    let file = config_file(&yaml("nats", ""));
    let err = server(&file)
        .unwrap()
        .bind()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("messaging.nats.url"), "{err}");
}

/// `keys revoke <jti> --expires-at <ts>` with the configuration in `file`.
fn revoke_command(file: &tempfile::NamedTempFile, jti: &str, at: &str) -> anyhow::Result<String> {
    let path = file.path().to_string_lossy().into_owned();
    let args = ServerArgs::try_parse_from([
        "svc",
        "--config-path",
        &path,
        "--env-prefix",
        "JENNY_TEST_REVOCATION_NONE",
        "keys",
        "revoke",
        jti,
        "--expires-at",
        at,
        "--reason",
        "test",
    ])
    .unwrap();
    jenny_server::keys::run(
        args.command.as_ref().unwrap(),
        &args,
        &jenny_core::Service::new("svc", "1"),
    )
}

#[test]
fn the_subcommand_needs_a_store_it_can_reach_from_outside() {
    let none = config_file(&format!(
        "security:\n  signed_keys:\n    keys:\n      - kid: k\n        path: {ED25519}\n"
    ));
    let err = revoke_command(&none, "j-1", "4102444800")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not configured") && err.contains("kid"),
        "{err}"
    );

    let memory = config_file(&yaml("memory", ""));
    let err = revoke_command(&memory, "j-1", "4102444800")
        .unwrap_err()
        .to_string();
    assert!(err.contains("memory") && err.contains("HTTP"), "{err}");

    let postgres = config_file(&yaml("postgres", ""));
    let err = revoke_command(&postgres, "j-1", "4102444800")
        .unwrap_err()
        .to_string();
    assert!(err.contains("postgres"), "{err}");

    let nats = config_file(&yaml("nats", ""));
    let err = revoke_command(&nats, "j-1", "4102444800")
        .unwrap_err()
        .to_string();
    assert!(err.contains("nats"), "{err}");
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

/// The cache against a real `PgDocuments` in a table of its own, then the runtime with
/// its `jenny_revoked_keys` in a schema of its own: revoked by the subcommand, refused
/// by the running replica from its next refresh. Needs `JENNY_TEST_POSTGRES_URL`.
#[cfg(feature = "persistence")]
#[tokio::test]
async fn postgres_revocations_reach_every_replica() {
    use jenny_core::port::Store;
    use jenny_persistence::sqlx;
    use jenny_security::authentication::revocation::{
        RevocationList, RevocationSettings, RevokeRequest, RevokedKey, revoke,
    };

    let Some(url) = backend_url("JENNY_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();

    // The cache over a table of its own.
    let table = format!("revoked_{}", uuid::Uuid::new_v4().simple());
    let config = jenny_persistence::PostgresConfig {
        url: Some(url.clone()),
        ..Default::default()
    };
    let postgres = jenny_persistence::Postgres::connect_lazy(&config).unwrap();
    let store = postgres.documents_in::<RevokedKey>(&table);
    postgres.prepare().await.unwrap();
    let list = RevocationList::new(RevocationSettings::default());
    store
        .insert(RevokedKey {
            jti: "j-expired".into(),
            revoked_at: 1,
            expires_at: 2,
            reason: None,
        })
        .await
        .unwrap();
    let elsewhere = RevocationList::new(RevocationSettings::default());
    revoke(&store, &elsewhere, RevokeRequest::new("j-1", 4_102_444_800))
        .await
        .unwrap();
    assert_eq!(list.refresh(&store).await.unwrap(), 1);
    assert!(list.admit("j-1").is_err());
    assert!(list.admit("j-2").is_ok());
    assert!(
        store
            .find(&"j-expired".to_string())
            .await
            .unwrap()
            .is_none(),
        "pruned"
    );
    postgres.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE \"{table}\"")))
        .execute(&admin)
        .await
        .unwrap();

    // The runtime, in a schema of its own.
    let schema = format!("revocation_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let file = config_file(&yaml(
        "postgres",
        &format!("persistence:\n  postgres:\n    url: \"{scoped}\"\n"),
    ));
    let (server, keys) = wired(&file);
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let key = mint(&keys, "u-1");
    assert!(authenticates(addr, &key).await);
    let printed = revoke_command(&file, &key.jti, &key.exp.to_string()).unwrap();
    assert!(printed.contains(&key.jti), "{printed}");
    eventually_refused(addr, &key).await;
    let stored: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM \"{schema}\".jenny_revoked_keys"
    )))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(stored, 1);

    handle.shutdown();
    serving.await.unwrap().unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{schema}\" CASCADE"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

/// The cache against a real `NatsKv` in a bucket of its own, then the runtime with its
/// `<namespace>-revoked-keys` in a namespace of its own: revoked by the subcommand,
/// refused by the running replica from its next refresh. Needs `JENNY_TEST_NATS_URL`.
#[cfg(feature = "messaging")]
#[tokio::test]
async fn nats_revocations_reach_every_replica() {
    use jenny_core::port::Store;
    use jenny_security::authentication::revocation::{
        RevocationList, RevocationSettings, RevokeRequest, RevokedKey, revoke,
    };

    let Some(url) = backend_url("JENNY_TEST_NATS_URL") else {
        return;
    };
    let namespace = format!("revocation-{}", uuid::Uuid::new_v4().simple());
    let connection = jenny_messaging::NatsConnectionConfig {
        url: Some(url.clone()),
        ..Default::default()
    };

    // The cache over a bucket of its own.
    let nats = jenny_messaging::kv::Nats::new(connection, namespace.clone());
    let bucket = format!("{namespace}-cache");
    let store = nats.kv_in::<RevokedKey>(&bucket);
    nats.prepare().await.unwrap();
    store
        .insert(RevokedKey {
            jti: "j-expired".into(),
            revoked_at: 1,
            expires_at: 2,
            reason: None,
        })
        .await
        .unwrap();
    let elsewhere = RevocationList::new(RevocationSettings::default());
    revoke(&store, &elsewhere, RevokeRequest::new("j-1", 4_102_444_800))
        .await
        .unwrap();
    let list = RevocationList::new(RevocationSettings::default());
    assert_eq!(list.refresh(&store).await.unwrap(), 1);
    assert!(list.admit("j-1").is_err());
    assert!(list.admit("j-2").is_ok());
    assert!(
        store
            .find(&"j-expired".to_string())
            .await
            .unwrap()
            .is_none(),
        "pruned"
    );
    nats.close().await;

    // The runtime, in a namespace of its own.
    let file = config_file(&yaml(
        "nats",
        &format!("messaging:\n  namespace: {namespace}\n  nats:\n    url: \"{url}\"\n"),
    ));
    let (server, keys) = wired(&file);
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let key = mint(&keys, "u-1");
    assert!(authenticates(addr, &key).await);
    let printed = revoke_command(&file, &key.jti, &key.exp.to_string()).unwrap();
    assert!(printed.contains(&key.jti), "{printed}");
    eventually_refused(addr, &key).await;

    handle.shutdown();
    serving.await.unwrap().unwrap();
    let client = async_nats::connect(&url).await.unwrap();
    let jetstream = async_nats::jetstream::new(client);
    for bucket in [bucket, jenny_server::keys::revocation_bucket(&namespace)] {
        jetstream.delete_key_value(&bucket).await.unwrap();
    }
}
