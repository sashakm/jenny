//! Stored profiles through the runtime (ADR-024): `with_profiles`, the startup check,
//! and `GET`/`PATCH <framework_path>/me/profile`.
#![cfg(feature = "security")]

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal, Profile,
};
use jenny_core::memory::Memory;
use jenny_core::port::outbound::Authenticator;
use jenny_core::port::{Profiles, StoreProfiles};
use jenny_security::CedarAuthorizer;
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

fn server(yaml: &str) -> anyhow::Result<JennyServer> {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_PROFILES_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("profiles-test", "1.0.0"),
    )
}

const IDENTITY: &str = "\
security:
  identity:
    attributes:
      department:
        type: string
        from: [{ claim: dept }, { profile: department }]
      display_name:
        type: string
        user_editable: true
    profiles:
      cache_ttl: 1m
";

/// `ApiKey <name>` is the user `<name>`, authenticated with a hashed key; `ApiKey signed`
/// is `ada` through a signed key, `ApiKey certificate` a client certificate named `ada`,
/// and `ApiKey system` the service itself.
struct Keys;

#[async_trait]
impl Authenticator for Keys {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        let Credentials::ApiKey(key) = credentials else {
            return Err(AuthenticationError::unauthenticated("API keys only"));
        };
        Ok(match key.as_str() {
            "system" => Principal::system("profiles-test", "tasks"),
            "signed" => Principal::builder("ada")
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::SignedKey)),
            "certificate" => Principal::builder("ada")
                .build_certificate()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
            name => Principal::builder(name)
                .with_attribute("dept", "from-the-token")
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey)),
        })
    }
}

const POLICIES: &str = r#"
permit (principal, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);
permit (principal, action, resource) when { principal is System };
forbid (principal == User::"mallory", action, resource);
"#;

/// The status, the `ETag` if any, and the JSON body.
async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    authorization: Option<&str>,
    if_match: Option<&str>,
    body: Option<&str>,
) -> (u16, Option<String>, Value) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.unwrap_or_default();
    let mut head = format!(
        "{method} /j/me/profile HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(authorization) = authorization {
        head.push_str(&format!("Authorization: {authorization}\r\n"));
    }
    if let Some(tag) = if_match {
        head.push_str(&format!("If-Match: {tag}\r\n"));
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

#[tokio::test]
async fn a_schema_that_reads_profiles_needs_them_at_startup() {
    let error = server(IDENTITY).unwrap().bind().await.err().unwrap();
    let error = format!("{error:#}");
    assert!(error.contains("with_profiles"), "{error}");

    // A schema of claims alone needs none.
    let claims = "security:\n  identity:\n    attributes:\n      dept:\n        type: string\n        from: [{ claim: dept }]\n";
    let parts = server(claims).unwrap().bind().await.unwrap();
    drop(parts);

    // And with_profiles comes before the authenticator it is read through.
    let mut late = server(IDENTITY).unwrap();
    let _ = late.identity_authenticator(Arc::new(Keys));
    let error = late
        .with_profiles(StoreProfiles::new(Memory::<Profile>::new()))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("before identity_authenticator"),
        "{error}"
    );

    // A profile source that names another attribute is refused when the schema loads.
    let renamed = "security:\n  identity:\n    attributes:\n      dept:\n        type: string\n        from: [{ profile: department }]\n";
    let error = format!("{:#}", server(renamed).err().unwrap());
    assert!(error.contains("the attribute's own name"), "{error}");
}

#[tokio::test]
async fn the_endpoint_reads_and_writes_the_callers_own_claimed_values() {
    let mut server = server(IDENTITY).unwrap();
    server
        .with_profiles(StoreProfiles::new(Memory::<Profile>::new()))
        .unwrap();
    let authenticator = server.identity_authenticator(Arc::new(Keys));
    server.with_authenticator(authenticator.clone());
    server
        .with_authorizer(Arc::new(CedarAuthorizer::new(POLICIES).unwrap()))
        .unwrap();
    let profiles = server.profiles().expect("configured");
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let ada = Some("ApiKey ada");

    // Nothing yet, and no version to match.
    let (status, etag, body) = request(addr, "GET", ada, None, None).await;
    assert_eq!((status, etag, body), (200, None, json!({})));
    let (status, _, _) = request(
        addr,
        "PATCH",
        ada,
        Some("\"1\""),
        Some(r#"{"display_name": "Ada"}"#),
    )
    .await;
    assert_eq!(status, 412);

    let (status, etag, body) =
        request(addr, "PATCH", ada, None, Some(r#"{"display_name": "Ada"}"#)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(etag.as_deref(), Some("\"1\""));
    assert_eq!(body, json!({ "display_name": "Ada" }));
    let (_, etag, body) = request(addr, "GET", ada, None, None).await;
    assert_eq!(
        (etag.as_deref(), body),
        (Some("\"1\""), json!({ "display_name": "Ada" }))
    );

    // Seen at once by this process, and only as a claimed value; the trusted
    // `department` still comes from the token first.
    let principal = authenticator
        .authenticate(&Credentials::ApiKey("ada".into()))
        .await
        .unwrap();
    assert_eq!(principal.claimed().get("display_name"), Some(&json!("Ada")));
    assert!(!principal.has_attribute("display_name"));
    assert_eq!(
        principal.attribute::<String>("department").as_deref(),
        Some("from-the-token")
    );

    // A stale If-Match: 412, and nothing written.
    let (status, _, _) = request(
        addr,
        "PATCH",
        ada,
        Some("\"1\""),
        Some(r#"{"display_name": null}"#),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _, body) = request(
        addr,
        "PATCH",
        ada,
        Some("\"1\""),
        Some(r#"{"display_name": "Again"}"#),
    )
    .await;
    assert_eq!(status, 412, "{body}");
    let (_, etag, body) = request(addr, "GET", ada, None, None).await;
    assert_eq!((etag.as_deref(), body), (Some("\"2\""), json!({})));

    // A name the user may not set, a wrong type: 422 naming each.
    let (status, _, body) = request(
        addr,
        "PATCH",
        ada,
        None,
        Some(r#"{"department": "editorial", "display_name": 7}"#),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    let fields: Vec<&str> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["field"].as_str().unwrap())
        .collect();
    assert!(
        fields.contains(&"department") && fields.contains(&"display_name"),
        "{body}"
    );
    let (status, _, _) = request(addr, "PATCH", ada, None, Some("[]")).await;
    assert_eq!(status, 400);

    // Refused: no credentials, a signed key, a client certificate named like the user
    // (ADR-023), the service itself, and whom Cedar denies.
    for (authorization, expected) in [
        (None, 401),
        (Some("ApiKey signed"), 403),
        (Some("ApiKey certificate"), 403),
        (Some("ApiKey system"), 403),
        (Some("ApiKey mallory"), 403),
    ] {
        for method in ["GET", "PATCH"] {
            let (status, _, body) = request(
                addr,
                method,
                authorization,
                None,
                Some(r#"{"display_name": "X"}"#),
            )
            .await;
            assert_eq!(status, expected, "{method} as {authorization:?}: {body}");
        }
    }
    // None of them wrote anything.
    assert!(
        profiles
            .load("ada")
            .await
            .unwrap()
            .unwrap()
            .claimed()
            .is_empty()
    );
    assert!(profiles.load("mallory").await.unwrap().is_none());

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn without_an_authorizer_the_endpoint_is_not_served() {
    let mut server = server(IDENTITY).unwrap();
    server
        .with_profiles(StoreProfiles::new(Memory::<Profile>::new()))
        .unwrap();
    let authenticator = server.identity_authenticator(Arc::new(Keys));
    server.with_authenticator(authenticator);
    assert!(server.user_profiles().is_some());
    let parts = server.bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());
    let (status, _, _) = request(addr, "GET", Some("ApiKey ada"), None, None).await;
    assert_eq!(status, 404);
    handle.shutdown();
    serving.await.unwrap().unwrap();
}
