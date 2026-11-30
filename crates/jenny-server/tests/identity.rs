//! The identity attribute schema through the runtime (ADR-024): read from
//! `security.identity.attributes`, checked at startup, and resolving principals.
#![cfg(feature = "security")]

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal,
};
use jenny_core::port::outbound::Authenticator;
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

fn server(yaml: &str) -> anyhow::Result<JennyServer> {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        // Nothing from the environment reaches these tests.
        env_prefix: Some("JENNY_TEST_IDENTITY_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("identity-test", "1.0.0"),
    )
}

/// Every credential is the same token's claims.
struct Claims;

#[async_trait]
impl Authenticator for Claims {
    async fn authenticate(&self, _: &Credentials) -> Result<Principal, AuthenticationError> {
        Ok(Principal::builder("u-1")
            .with_attribute("realm_access", json!({ "roles": ["Writer"] }))
            .with_attribute("email", "ada@example.com")
            .with_attribute("email_verified", false)
            .with_attribute("issuer", "https://idp.example.com")
            .build()
            .with_credential(
                CredentialDescriptor::new(CredentialKind::JsonWebToken).with_id("t-1"),
            ))
    }
}

const IDENTITY: &str = "\
security:
  identity:
    attributes:
      roles:
        type: { set: string }
        from: [{ claim: realm_access.roles }, { claim: groups }]
      email:
        type: string
        from: [{ claim: email, if: email_verified }]
      display_name:
        type: string
        user_editable: true
";

#[tokio::test]
async fn the_configured_schema_resolves_principals() {
    let server = server(IDENTITY).unwrap();
    let schema = server.identity_schema().expect("configured");
    assert!(schema.attribute("display_name").unwrap().user_editable());
    assert!(
        schema
            .cedar_schema(None)
            .contains(r#"claimed?: { "display_name"?: String }"#)
    );

    let authenticator = server.identity_authenticator(Arc::new(Claims));
    let principal = authenticator
        .authenticate(&Credentials::JsonWebToken("t".into()))
        .await
        .unwrap();
    assert_eq!(principal.id(), "u-1");
    assert_eq!(principal.roles(), ["Writer"]);
    assert_eq!(
        principal.attributes().keys().collect::<Vec<_>>(),
        vec!["roles"],
        "an unverified email, the issuer and everything undeclared are dropped"
    );
    assert!(principal.claimed().is_empty());
    assert_eq!(principal.credential().unwrap().id(), Some("t-1"));
}

#[tokio::test]
async fn without_the_section_principals_are_unchanged() {
    for yaml in [
        "service_name: identity-test\n",
        "security: {}\n",
        "security:\n  identity: {}\n",
    ] {
        let server = server(yaml).unwrap();
        assert!(server.identity_schema().is_none());
        let inner: Arc<dyn Authenticator> = Arc::new(Claims);
        let authenticator = server.identity_authenticator(inner.clone());
        assert!(Arc::ptr_eq(&inner, &authenticator));
        let credentials = Credentials::JsonWebToken("t".into());
        assert_eq!(
            authenticator.authenticate(&credentials).await.unwrap(),
            Claims.authenticate(&credentials).await.unwrap()
        );
    }
}

#[test]
fn an_invalid_declaration_stops_the_service_naming_the_attribute() {
    let cases = [
        (
            "id:\n        type: string\n        from: [{ claim: sub }]",
            "`id`",
        ),
        (
            "dept:\n        type: text\n        from: [{ claim: dept }]",
            "`dept`",
        ),
        ("dept:\n        type: string", "`dept`"),
        (
            "dept:\n        type: string\n        from: [{ claim: 'a..b' }]",
            "`dept`",
        ),
        (
            "dept:\n        type: string\n        from: [{ userinfo: dept }]",
            "not supported yet",
        ),
    ];
    for (declaration, expected) in cases {
        let yaml = format!("security:\n  identity:\n    attributes:\n      {declaration}\n");
        let error = format!("{:#}", server(&yaml).err().expect(&yaml));
        assert!(error.contains(expected), "{yaml}\n→ {error}");
    }
    // A typo in the section itself is refused too.
    let error = server("security:\n  identity:\n    attribute: {}\n")
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("attribute"), "{error:#}");
}
