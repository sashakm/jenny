//! Signed API keys through the runtime (ADR-023): signing keys from configuration, the
//! JWKS, the mint endpoint and the `keys mint` subcommand.
#![cfg(feature = "security")]

use std::sync::Arc;

use async_trait::async_trait;
use clap::Parser;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal,
};
use jenny_core::port::outbound::Authenticator;
use jenny_security::{AuthenticationConfig, CedarAuthorizer};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

const ED25519: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/data/test-keys/ed25519.pem"
);
const P256: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/data/test-keys/p256.pem"
);
const RSA_1024: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/data/test-keys/rsa1024.pem"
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
        // Nothing from the environment reaches these tests.
        env_prefix: Some("JENNY_TEST_SIGNED_KEYS_NONE".into()),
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
        jenny_core::Service::new("keys-test", "1.0.0"),
    )
}

fn keys_yaml(extra: &str) -> String {
    format!(
        "security:\n  signed_keys:\n    max_ttl: 1d\n    keys:\n      - kid: new\n        path: {ED25519}\n      - kid: old\n        path: {P256}\n        verify_only: true\n{extra}"
    )
}

/// `ApiKey admin` is an administrator, authenticated otherwise than with a signed key;
/// `ApiKey certificate` the same administrator as a machine client certificate would
/// name it; `ApiKey users-certificate` the administrator with a certificate a listed CA
/// issued (ADR-023 Decisions 6);
/// every other credential goes to the signed keys.
struct Admins(AuthenticationConfig);

#[async_trait]
impl Authenticator for Admins {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        match credentials {
            Credentials::ApiKey(key) if key == "admin" => Ok(Principal::builder("admin-1")
                .with_attribute("roles", ["Admin"])
                .with_attribute("tenant", "acme")
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey))),
            Credentials::ApiKey(key) if key == "nobody" => Ok(Principal::builder("nobody").build()),
            // As the certificate authenticator would make it, with a role that may mint.
            Credentials::ApiKey(key) if key == "certificate" => Ok(Principal::builder("admin-1")
                .with_attribute("roles", ["Admin"])
                .build_certificate()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate))),
            Credentials::ApiKey(key) if key == "users-certificate" => {
                Ok(Principal::builder("admin-1")
                    .with_attribute("roles", ["Admin"])
                    .build()
                    .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)))
            }
            other => self.0.authenticate(other).await,
        }
    }
}

const POLICIES: &str = r#"
permit (principal in Role::"Admin", action == Action::"mint-key", resource == Service::"keys-test");
"#;

fn wired(file: &tempfile::NamedTempFile) -> JennyServer {
    let mut server = server(file).unwrap();
    let keys = server.signed_keys().expect("signed keys are configured");
    let authentication = AuthenticationConfig::default().with_signed_keys_enabled(keys);
    server.with_authenticator(Arc::new(Admins(authentication)));
    server
        .with_authorizer(Arc::new(CedarAuthorizer::new(POLICIES).unwrap()))
        .unwrap();
    server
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

#[tokio::test]
async fn the_jwks_is_public_and_holds_no_private_material() {
    let file = config_file(&format!(
        "{}server:\n  management:\n    address: 127.0.0.1:0\n",
        keys_yaml("")
    ));
    let parts = wired(&file).bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // On the API listener, though the other groups moved to the management one.
    let (status, jwks) = request(addr, "GET", "/j/jwks.json", None, None).await;
    assert_eq!(status, 200);
    let keys = jwks["keys"].as_array().unwrap();
    let kids: Vec<&str> = keys.iter().map(|k| k["kid"].as_str().unwrap()).collect();
    assert_eq!(kids, ["new", "old"]);
    for key in keys {
        assert_eq!(key["use"], "sig");
        for private in ["d", "p", "q", "dp", "dq", "qi", "k"] {
            assert!(key.get(private).is_none(), "{private} in {key}");
        }
    }
    assert_eq!(
        request(addr, "GET", "/j/health/ready", None, None).await.0,
        404
    );

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_endpoint_mints_for_the_caller_and_refuses_signed_keys_and_certificates() {
    let file = config_file(&keys_yaml(""));
    let server = wired(&file);
    let keys = server.signed_keys().unwrap();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let mint = |authorization: Option<&'static str>, body: Value| {
        request(addr, "POST", "/j/keys", authorization, Some(body))
    };

    let (status, minted) = mint(
        Some("ApiKey admin"),
        json!({ "scopes": ["p-1"], "actions": ["GET"], "expires_in": "1h" }),
    )
    .await;
    assert_eq!(status, 201, "{minted}");
    assert_eq!(
        minted["expires_at"].as_u64().unwrap() - minted["issued_at"].as_u64().unwrap(),
        3600
    );
    let key = minted["key"].as_str().unwrap().to_string();

    // Owned by the caller, with the caller's attributes, restricted as asked.
    let principal = keys.verify(&key).unwrap().into_principal();
    assert_eq!(principal.id(), "admin-1");
    assert_eq!(
        principal.attribute::<String>("tenant").as_deref(),
        Some("acme")
    );
    assert!(principal.has_role("Admin"));
    let credential = principal.credential().unwrap();
    assert_eq!(credential.id(), minted["id"].as_str());
    assert_eq!(credential.scopes(), Some(&["p-1".to_string()][..]));

    // A signed key cannot mint, even one whose owner may.
    let unscoped = keys
        .mint_for(
            &Principal::builder("admin-1")
                .with_attribute("roles", ["Admin"])
                .build(),
            None,
            None,
            std::time::Duration::from_secs(60),
        )
        .unwrap();
    let bearer: &'static str = Box::leak(format!("ApiKey {}", unscoped.key()).into_boxed_str());
    let (status, problem) = mint(Some(bearer), json!({ "expires_in": 60 })).await;
    assert_eq!(status, 403, "{problem}");
    assert!(
        problem["detail"].as_str().unwrap().contains("signed key"),
        "{problem}"
    );

    // Nor can a machine certificate, though its roles would let it: a key would turn
    // `Certificate::"admin-1"` into `User::"admin-1"`.
    let (status, problem) = mint(Some("ApiKey certificate"), json!({ "expires_in": 60 })).await;
    assert_eq!(status, 403, "{problem}");
    assert!(
        problem["detail"]
            .as_str()
            .unwrap()
            .contains("client certificate"),
        "{problem}"
    );
    // A user's certificate mints like the user (ADR-023 Decisions 6).
    let (status, minted) = mint(
        Some("ApiKey users-certificate"),
        json!({ "expires_in": 60 }),
    )
    .await;
    assert_eq!(status, 201, "{minted}");

    // Authentication is required, Cedar decides, and max_ttl caps the lifetime.
    assert_eq!(mint(None, json!({ "expires_in": 60 })).await.0, 401);
    assert_eq!(
        mint(Some("ApiKey nobody"), json!({ "expires_in": 60 }))
            .await
            .0,
        403
    );
    let (status, problem) = mint(Some("ApiKey admin"), json!({ "expires_in": "2d" })).await;
    assert_eq!(status, 422, "{problem}");
    assert_eq!(
        mint(Some("ApiKey admin"), json!({ "expires_in": "soon" }))
            .await
            .0,
        400
    );
    assert_eq!(
        mint(
            Some("ApiKey admin"),
            json!({ "owner": "someone-else", "expires_in": 60 })
        )
        .await
        .0,
        400
    );
    assert_eq!(
        request(addr, "GET", "/j/keys", Some("ApiKey admin"), None)
            .await
            .0,
        405
    );

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn while_the_authorizer_cannot_decide_minting_is_a_503() {
    let file = config_file(&keys_yaml(""));
    let mut server = server(&file).unwrap();
    let keys = server.signed_keys().unwrap();
    let authentication = AuthenticationConfig::default().with_signed_keys_enabled(keys);
    server.with_authenticator(Arc::new(Admins(authentication)));
    // Stored scopes that are never refreshed: Cedar cannot decide anything.
    let scopes = jenny_core::port::StoreScopes::new(
        jenny_core::memory::Memory::<jenny_core::domain::Scope>::new(),
        jenny_core::memory::Memory::<jenny_core::domain::Membership>::new(),
    );
    let authorizer = CedarAuthorizer::new(POLICIES)
        .unwrap()
        .with_scopes(Arc::new(scopes), Default::default())
        .unwrap();
    server.with_authorizer(Arc::new(authorizer)).unwrap();
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    for caller in ["ApiKey admin", "ApiKey nobody"] {
        let (status, problem) = request(
            addr,
            "POST",
            "/j/keys",
            Some(caller),
            Some(json!({ "expires_in": 60 })),
        )
        .await;
        assert_eq!(status, 503, "{caller}: {problem}");
        assert_eq!(
            problem["type"], "urn:jenny:problem:unavailable",
            "{problem}"
        );
    }

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn without_an_authenticator_keys_are_not_minted_over_http() {
    let file = config_file(&keys_yaml(""));
    let parts = server(&file).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    assert_eq!(
        request(addr, "GET", "/j/jwks.json", None, None).await.0,
        200
    );
    assert_eq!(
        request(
            addr,
            "POST",
            "/j/keys",
            Some("ApiKey admin"),
            Some(json!({}))
        )
        .await
        .0,
        404
    );
    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn without_signed_keys_nothing_is_served() {
    let file = config_file("service_name: keys-test\n");
    let server = server(&file).unwrap();
    assert!(server.signed_keys().is_none());
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    assert_eq!(
        request(addr, "GET", "/j/jwks.json", None, None).await.0,
        404
    );
    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[test]
fn a_bad_signing_key_stops_the_service_naming_its_kid() {
    let weak = config_file(&format!(
        "security:\n  signed_keys:\n    keys:\n      - kid: weak-rsa\n        path: {RSA_1024}\n"
    ));
    let err = server(&weak).err().unwrap().to_string();
    assert!(
        err.contains("`weak-rsa`") && err.contains("key policy"),
        "{err}"
    );

    let missing = config_file(
        "security:\n  signed_keys:\n    keys:\n      - kid: gone\n        path: /nonexistent/gone.pem\n",
    );
    let err = server(&missing).err().unwrap().to_string();
    assert!(err.contains("`gone`"), "{err}");

    let two = config_file(&format!(
        "security:\n  signed_keys:\n    keys:\n      - kid: a\n        path: {ED25519}\n      - kid: b\n        path: {P256}\n"
    ));
    assert!(
        server(&two)
            .err()
            .unwrap()
            .to_string()
            .contains("exactly one")
    );
}

#[test]
fn the_subcommand_mints_with_nothing_but_the_signing_keys() {
    // A database and a NATS that do not exist: the subcommand never looks at them.
    let file = config_file(&format!(
        "service_name: offline\npersistence:\n  postgres:\n    url: postgres://nobody@127.0.0.1:1/none\nmessaging:\n  nats:\n    url: nats://127.0.0.1:1\n{}",
        keys_yaml("")
    ));
    let path = file.path().to_string_lossy().into_owned();
    let args = ServerArgs::try_parse_from([
        "svc",
        "--config-path",
        &path,
        "--env-prefix",
        "JENNY_TEST_SIGNED_KEYS_NONE",
        "keys",
        "mint",
        "--owner",
        "ci-bot",
        "--scope",
        "p-1",
        "--action",
        "GET",
        "--expires",
        "12h",
        "--attr",
        r#"roles=["Reader"]"#,
    ])
    .unwrap();
    let command = args.command.clone().unwrap();
    let key = jenny_server::keys::run(&command, &args, &jenny_core::Service::new("svc", "1.0.0"))
        .unwrap();

    let keys = server(&file).unwrap().signed_keys().unwrap();
    let claims = keys.verify(&key).unwrap();
    assert_eq!(claims.iss, "offline");
    assert_eq!(claims.exp - claims.iat, 12 * 3600);
    let principal = claims.into_principal();
    assert_eq!(principal.id(), "ci-bot");
    assert!(principal.has_role("Reader"));
    assert_eq!(
        principal.credential().unwrap().actions(),
        Some(&["GET".to_string()][..])
    );

    // Beyond max_ttl, or without keys configured, it fails with a reason.
    let too_long = ServerArgs::try_parse_from([
        "svc",
        "--config-path",
        &path,
        "keys",
        "mint",
        "--owner",
        "x",
        "--expires",
        "2d",
    ])
    .unwrap();
    let err = jenny_server::keys::run(
        too_long.command.as_ref().unwrap(),
        &too_long,
        &jenny_core::Service::new("svc", "1"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("max_ttl"), "{err}");

    let empty = config_file("service_name: offline\n");
    let empty_path = empty.path().to_string_lossy().into_owned();
    let none = ServerArgs::try_parse_from([
        "svc",
        "--config-path",
        &empty_path,
        "keys",
        "mint",
        "--owner",
        "x",
        "--expires",
        "1h",
    ])
    .unwrap();
    let err = jenny_server::keys::run(
        none.command.as_ref().unwrap(),
        &none,
        &jenny_core::Service::new("svc", "1"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("not configured"), "{err}");

    // A section that is there but wrong says what is wrong with it.
    let typo = config_file(&format!(
        "security:\n  signed_keys:\n    max_tll: 1d\n    keys:\n      - kid: k\n        path: {ED25519}\n"
    ));
    let typo_path = typo.path().to_string_lossy().into_owned();
    let bad = ServerArgs::try_parse_from([
        "svc",
        "--config-path",
        &typo_path,
        "keys",
        "mint",
        "--owner",
        "x",
        "--expires",
        "1h",
    ])
    .unwrap();
    let err = jenny_server::keys::run(
        bad.command.as_ref().unwrap(),
        &bad,
        &jenny_core::Service::new("svc", "1"),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("invalid `security.signed_keys`") && err.contains("max_tll"),
        "{err}"
    );
}
