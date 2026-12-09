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
            "dept:\n        type: string\n        from: [{ certificate: common_name }]",
            "not a certificate field",
        ),
        (
            "dept:\n        type: string\n        from: [{ claim: d }]\n        on_api_key: reread",
            "no profile source",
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

mod remote_sources {
    //! `userinfo` and introspection through the runtime, the REST layers and Cedar,
    //! against a stand-in identity provider on `127.0.0.1:0`.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use http::{Request, StatusCode, header};
    use jenny_rest::security::{Authentication, Authorization};
    use jenny_security::{AuthenticationConfig, CedarAuthorizer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    /// Answers `/introspect` (`opaque-ada` is active, anything else not), `/userinfo`
    /// (Ada's email), and `/broken` with a 500. Counts requests per path.
    async fn identity_provider() -> (String, Arc<[AtomicUsize; 3]>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls: Arc<[AtomicUsize; 3]> = Arc::new(Default::default());
        let counted = calls.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let calls = counted.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 16 * 1024];
                    let mut read = 0;
                    // Requests here are small: read until the head and a short body.
                    loop {
                        let n = socket.read(&mut buffer[read..]).await.unwrap_or(0);
                        read += n;
                        let text = String::from_utf8_lossy(&buffer[..read]);
                        if n == 0
                            || text.starts_with("GET") && text.contains("\r\n\r\n")
                            || text.contains("token=")
                        {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let exp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        + 60;
                    let (status, body) = if request.starts_with("POST /introspect") {
                        calls[0].fetch_add(1, Ordering::SeqCst);
                        if request.ends_with("token=opaque-ada") {
                            (
                                200,
                                json!({ "active": true, "sub": "ada", "exp": exp, "aud": "notes" }),
                            )
                        } else {
                            (200, json!({ "active": false }))
                        }
                    } else if request.starts_with("GET /userinfo") {
                        calls[1].fetch_add(1, Ordering::SeqCst);
                        (200, json!({ "sub": "ada", "email": "ada@example.com" }))
                    } else {
                        calls[2].fetch_add(1, Ordering::SeqCst);
                        (500, json!({}))
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (url, calls)
    }

    fn yaml(idp: &str, userinfo_path: &str, required: bool, introspect_path: &str) -> String {
        format!(
            "\
security:
  identity:
    attributes:
      email:
        type: string
        from: [{{ claim: email }}, {{ userinfo: email }}]
    userinfo:
      url: {idp}{userinfo_path}
      required: {required}
      timeout: 1s
    introspection:
      url: {idp}{introspect_path}
      client_id: notes
      client_secret: not-logged
      valid_audience: [notes]
"
        )
    }

    /// The service as a scaffold wires it: introspection into the `AuthenticationConfig`,
    /// that resolved through the schema, and Cedar over the generated `User` type.
    fn app(server: &JennyServer) -> Router {
        let authentication = AuthenticationConfig::default()
            .with_introspection_enabled(server.introspection().expect("configured"));
        let authenticator = server.identity_authenticator(Arc::new(authentication));
        let cedar = CedarAuthorizer::new(
            r#"permit (principal, action, resource) when { principal has email && principal.email like "*@example.com" };"#,
        )
        .unwrap()
        .with_identity_schema(server.identity_schema().unwrap())
        .unwrap();
        Router::new()
            .route("/whoami", get(|| async { "ok" }))
            .layer(Authorization::new(Arc::new(cedar)))
            .layer(Authentication::required(authenticator))
    }

    async fn call(app: &Router, token: &str) -> http::Response<Body> {
        app.clone()
            .oneshot(
                Request::get("/whoami")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_opaque_token_is_introspected_and_enriched_from_userinfo() {
        let (idp, calls) = identity_provider().await;
        let server = server(&yaml(&idp, "/userinfo", false, "/introspect")).unwrap();
        let app = app(&server);
        for _ in 0..3 {
            assert_eq!(call(&app, "opaque-ada").await.status(), StatusCode::OK);
        }
        assert_eq!(
            call(&app, "opaque-old").await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            calls[0].load(Ordering::SeqCst),
            2,
            "introspected once per token"
        );
        assert_eq!(
            calls[1].load(Ordering::SeqCst),
            1,
            "userinfo once per token"
        );
    }

    #[tokio::test]
    async fn an_optional_userinfo_that_fails_leaves_the_attribute_absent_and_the_policy_denies() {
        let (idp, calls) = identity_provider().await;
        let server = server(&yaml(&idp, "/broken", false, "/introspect")).unwrap();
        let app = app(&server);
        assert_eq!(
            call(&app, "opaque-ada").await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, "opaque-ada").await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            calls[2].load(Ordering::SeqCst),
            1,
            "the failure is remembered"
        );
    }

    #[tokio::test]
    async fn a_required_source_that_fails_is_a_503_with_retry_after() {
        let (idp, _) = identity_provider().await;
        // A required userinfo.
        let server = server(&yaml(&idp, "/broken", true, "/introspect")).unwrap();
        let response = call(&app(&server), "opaque-ada").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        // Introspection, always required.
        let server = server_with(&yaml(&idp, "/userinfo", false, "/broken"));
        let response = call(&app(&server), "opaque-ada").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        let body = String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !body.contains("opaque-ada") && !body.contains("not-logged"),
            "{body}"
        );
    }

    fn server_with(yaml: &str) -> JennyServer {
        super::server(yaml).unwrap()
    }

    #[test]
    fn a_userinfo_source_needs_the_endpoint_and_introspection_a_secret() {
        let error = super::server(
            "security:\n  identity:\n    attributes:\n      email:\n        type: string\n        from: [{ userinfo: email }]\n",
        )
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").contains("security.identity.userinfo"),
            "{error:#}"
        );
        let error = super::server(
            "security:\n  identity:\n    introspection:\n      url: http://idp/introspect\n      client_id: notes\n",
        )
        .err()
        .unwrap();
        assert!(format!("{error:#}").contains("client_secret"), "{error:#}");
        // Without an audience or authorizing party to hold tokens to, it does not start.
        let error = super::server(
            "security:\n  identity:\n    introspection:\n      url: http://idp/introspect\n      client_id: notes\n      client_secret: s\n",
        )
        .err()
        .unwrap();
        let message = format!("{error:#}");
        assert!(
            message.contains("security.identity.introspection")
                && message.contains("valid_audience")
                && message.contains("skip_audience_validation"),
            "{message}"
        );
        // Neither section is needed for the other, nor for a schema of claims.
        assert!(super::server(IDENTITY).unwrap().introspection().is_none());
    }
}
