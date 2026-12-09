//! Turning credentials into a [`Principal`].
pub mod api_key;
pub mod certificate;
pub mod introspection;
pub mod jwk;
pub mod jwt;
pub mod policy;
pub mod revocation;
pub mod signed_key;

use async_trait::async_trait;
use sha2::Digest;

use std::sync::Arc;

use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal,
};
use jenny_core::port::outbound::Authenticator;

use crate::authentication::{
    api_key::{ApiKeyAuthContextConfig, ApiKeyClaims},
    certificate::{CertificateAuthConfig, CertificateError},
    introspection::Introspection,
    jwt::{JwtAuthContextConfig, JwtClaims},
    signed_key::SignedKeys,
};

impl From<JwtClaims> for Principal {
    /// The token's subject with its claims, and a
    /// [`JsonWebToken`](CredentialKind::JsonWebToken) credential named by its `jti`.
    fn from(value: JwtClaims) -> Self {
        let mut credential = CredentialDescriptor::new(CredentialKind::JsonWebToken)
            .with_expires_at_unix(value.expiration);
        if !value.token_id.is_empty() {
            credential = credential.with_id(value.token_id.clone());
        }
        Principal::builder(value.user_id)
            .with_attribute("audience", value.audience)
            .with_attribute("issued_at", value.issued_at)
            .with_attribute("issuer", value.issuer)
            .with_attribute("token_id", value.token_id)
            .with_attribute("not_before", value.not_before)
            .with_attribute("authorizing_party", value.authorizing_party)
            .with_attribute("expiration", value.expiration)
            .with_attributes(value.additional_claims)
            .build()
            .with_credential(credential)
    }
}

/// Which authentication mechanisms this service accepts.
///
/// Each mechanism is opt-in: a credential whose scheme has not been enabled is
/// rejected rather than silently ignored, so turning off JWT support cannot
/// accidentally leave a door open.
///
/// Both kinds of API key travel as `Authorization: ApiKey …`. With
/// [signed keys](Self::with_signed_keys_enabled) on, one whose JWS header has the type
/// `jenny-key+jwt` is verified against the signing keys in memory, and refused if it
/// does not verify; any other goes to the [hashed-key store](Self::with_api_key_enabled).
///
/// A [client certificate](Self::with_certificates_enabled) is one the server's TLS
/// handshake verified; `jenny-rest` hands it over only when the request has no
/// `Authorization` header.
///
/// A `Bearer` token whose header does not decode as a JWS is an opaque token: with
/// [introspection](Self::with_introspection_enabled) on, the identity provider is asked
/// about it (RFC 7662), and without, it is refused like any token that is not a JWT
/// (`malformed` when JWTs are enabled). A token whose header decodes is never
/// introspected, whether or not JWTs are enabled.
#[derive(Clone, Debug, Default)]
pub struct AuthenticationConfig {
    api_key: Option<ApiKeyAuthContextConfig>,
    jwt: Option<JwtAuthContextConfig>,
    signed_keys: Option<Arc<SignedKeys>>,
    certificates: Option<CertificateAuthConfig>,
    introspection: Option<Arc<Introspection>>,
}

impl AuthenticationConfig {
    pub fn with_api_key_enabled(mut self, config: ApiKeyAuthContextConfig) -> Self {
        self.api_key = Some(config);
        self
    }

    pub fn with_jwt_enabled(mut self, config: JwtAuthContextConfig) -> Self {
        self.jwt = Some(config);
        self
    }

    /// Accept signed API keys verified by `keys` (ADR-023), beside hashed ones if those
    /// are enabled too. See [`signed_key`].
    pub fn with_signed_keys_enabled(mut self, keys: impl Into<Arc<SignedKeys>>) -> Self {
        self.signed_keys = Some(keys.into());
        self
    }

    /// Accept the client certificates the server's TLS handshake (or a trusted proxy)
    /// verified (ADR-023): a machine certificate's principal is named by a field of the
    /// certificate, and a certificate a listed CA issued is the user the service's
    /// [`CertificateUsers`](certificate::CertificateUsers) resolver names (Decisions 6);
    /// either way its fields become attributes. A resolver that fails refuses the
    /// certificate as unavailable (503). See [`certificate`].
    pub fn with_certificates_enabled(mut self, config: CertificateAuthConfig) -> Self {
        self.certificates = Some(config);
        self
    }

    /// Authenticate opaque bearer tokens through the identity provider's token
    /// introspection (RFC 7662, ADR-024). See [`introspection`].
    pub fn with_introspection_enabled(
        mut self,
        introspection: impl Into<Arc<Introspection>>,
    ) -> Self {
        self.introspection = Some(introspection.into());
        self
    }

    pub fn introspection(&self) -> Option<&Arc<Introspection>> {
        self.introspection.as_ref()
    }

    pub fn certificates(&self) -> Option<&CertificateAuthConfig> {
        self.certificates.as_ref()
    }

    pub fn signed_keys(&self) -> Option<&Arc<SignedKeys>> {
        self.signed_keys.as_ref()
    }

    pub fn api_key(&self) -> Option<&ApiKeyAuthContextConfig> {
        self.api_key.as_ref()
    }

    pub fn jwt(&self) -> Option<&JwtAuthContextConfig> {
        self.jwt.as_ref()
    }
}

/// Why a credential was refused, as `jenny.auth.failures` labels it: a fixed set, read
/// off the error, never its message.
///
/// An `Authenticator` of your own counts its refusals with [`count_failure`] and one of
/// these; `AuthenticationConfig` does so itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureReason {
    /// No credentials where they were required.
    Missing,
    /// Not a credential at all: an unknown scheme, a token that does not parse.
    Malformed,
    Expired,
    BadSignature,
    /// A key id no signing key has (a key the key policy dropped among them), or an API
    /// key nobody was issued.
    UnknownKey,
    /// A signed key on the revocation list.
    Revoked,
    /// A signed key refused because the revocation list could not be loaded for longer
    /// than `max_staleness` (or not yet at all), with `on_stale: closed`.
    RevocationStale,
    /// Anything else: a wrong issuer or audience, an algorithm the key policy refuses for
    /// its key, a mechanism that is not enabled, a store that could not be read.
    Other,
    /// An opaque token the identity provider's introspection says is not active (or past
    /// its `exp`), or names no subject.
    Inactive,
    /// Whether the credential is good could not be found out: the identity provider's
    /// introspection, or a required `userinfo`, failed (an
    /// [`Unavailable`](AuthenticationError::Unavailable) error).
    Unavailable,
    /// An opaque token the identity provider issued to another client: its
    /// introspected `aud` or `azp` is not one this service accepts.
    Audience,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::BadSignature => "bad_signature",
            Self::UnknownKey => "unknown_key",
            Self::Revoked => "revoked",
            Self::RevocationStale => "revocation_stale",
            Self::Inactive => "inactive",
            Self::Unavailable => "unavailable",
            Self::Audience => "audience",
            Self::Other => "other",
        }
    }

    /// The reason a token was refused, from the error `verify_token` failed with.
    pub fn of_token_error(error: &anyhow::Error) -> Self {
        use jsonwebtoken::errors::ErrorKind;
        let jwt = error
            .downcast_ref::<jsonwebtoken::errors::Error>()
            .or_else(|| match error.downcast_ref::<jwk::JwkError>() {
                Some(jwk::JwkError::JwtError(e)) => Some(e),
                _ => None,
            });
        if let Some(jwt) = jwt {
            return match jwt.kind() {
                ErrorKind::ExpiredSignature => Self::Expired,
                ErrorKind::InvalidSignature => Self::BadSignature,
                ErrorKind::InvalidToken
                | ErrorKind::Base64(_)
                | ErrorKind::Json(_)
                | ErrorKind::Utf8(_)
                | ErrorKind::InvalidAlgorithmName
                | ErrorKind::MissingAlgorithm
                | ErrorKind::InvalidClaimFormat(_)
                | ErrorKind::MissingRequiredClaim(_) => Self::Malformed,
                _ => Self::Other,
            };
        }
        match error.downcast_ref::<jwk::JwkError>() {
            Some(jwk::JwkError::JwksLookupError()) => Self::UnknownKey,
            _ => Self::Other,
        }
    }
}

/// Count one refused credential. `jenny-rest` counts the ones it refuses before an
/// authenticator sees them (`missing`, `malformed`) itself.
pub fn count_failure(reason: FailureReason) {
    jenny_core::metrics::framework::auth_failure(reason.as_str());
}

#[async_trait]
impl Authenticator for AuthenticationConfig {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        let (result, reason) = self.verify(credentials).await;
        if let Some(reason) = reason {
            count_failure(reason);
        }
        result
    }
}

impl AuthenticationConfig {
    /// The principal, or the error and why.
    async fn verify(
        &self,
        credentials: &Credentials,
    ) -> (
        Result<Principal, AuthenticationError>,
        Option<FailureReason>,
    ) {
        let refuse = |reason: FailureReason, message: String| {
            (
                Err(AuthenticationError::unauthenticated(message)),
                Some(reason),
            )
        };
        match credentials {
            Credentials::ApiKey(secret) => {
                if let Some(keys) = &self.signed_keys
                    && signed_key::is_signed_key(secret)
                {
                    // Never retried as a hashed key: it is one of ours or nothing.
                    return match keys.verify(secret) {
                        Ok(claims) => (Ok(claims.into_principal()), None),
                        Err(e) => refuse(e.reason(), e.to_string()),
                    };
                }
                let Some(config) = self.api_key() else {
                    return refuse(
                        FailureReason::Other,
                        "api key authentication is not enabled".to_string(),
                    );
                };
                // Keys are stored hashed, so a leaked store does not leak usable keys.
                let hashed = sha2::Sha256::digest(secret.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>();
                let claims: ApiKeyClaims = match config.get(&hashed).await {
                    Ok(Some(claims)) => claims,
                    Ok(None) => {
                        return refuse(FailureReason::UnknownKey, "unknown api key".to_string());
                    }
                    Err(e) => return refuse(FailureReason::Other, e.to_string()),
                };
                if claims.is_expired_at(std::time::SystemTime::now()) {
                    return refuse(FailureReason::Expired, "expired api key".to_string());
                }
                let mut credential = CredentialDescriptor::new(CredentialKind::ApiKey);
                if let Some(id) = claims.attributes.get("jti").and_then(|v| v.as_str()) {
                    credential = credential.with_id(id);
                }
                if let Some(expiration) = claims.expiration {
                    credential = credential.with_expires_at_unix(expiration);
                }
                (
                    Ok(Principal::from(claims).with_credential(credential)),
                    None,
                )
            }
            Credentials::JsonWebToken(token) => {
                if let Some(introspection) = &self.introspection
                    && jsonwebtoken::decode_header(token).is_err()
                {
                    // Not a JWS, so not a JWT nor a signed key: an opaque token.
                    return match introspection.principal(token).await {
                        Ok(principal) => (Ok(principal), None),
                        Err(e) => (
                            Err(introspection.authentication_error(&e)),
                            Some(e.reason()),
                        ),
                    };
                }
                let Some(config) = self.jwt() else {
                    return refuse(
                        FailureReason::Other,
                        "jwt authentication is not enabled".to_string(),
                    );
                };
                match config.verify_token(token).await {
                    Ok(data) => (Ok(Principal::from(data.claims)), None),
                    Err(e) => refuse(FailureReason::of_token_error(&e), e.to_string()),
                }
            }
            Credentials::Certificate(certificate) => {
                let Some(config) = self.certificates() else {
                    return refuse(
                        FailureReason::Other,
                        "certificate authentication is not enabled".to_string(),
                    );
                };
                match config.principal(certificate).await {
                    Ok(principal) => (Ok(principal), None),
                    Err(e @ CertificateError::Unavailable { retry_after }) => (
                        Err(AuthenticationError::unavailable(e.to_string(), retry_after)),
                        Some(FailureReason::Unavailable),
                    ),
                    Err(e @ CertificateError::Malformed(_)) => {
                        refuse(FailureReason::Malformed, e.to_string())
                    }
                    Err(e @ CertificateError::Expired) => {
                        refuse(FailureReason::Expired, e.to_string())
                    }
                    Err(e) => refuse(FailureReason::Other, e.to_string()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_disabled_mechanism_rejects_rather_than_ignores() {
        let config = AuthenticationConfig::default();

        let err = config
            .authenticate(&Credentials::ApiKey("whatever".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("api key authentication"));

        let err = config
            .authenticate(&Credentials::JsonWebToken("whatever".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("jwt authentication"));

        let certificate = jenny_core::domain::ClientCertificate::new(b"x".to_vec(), []);
        let err = config
            .authenticate(&Credentials::Certificate(certificate.clone()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("certificate authentication"));

        // Enabled, a leaf that is not a certificate is refused as malformed.
        let err = AuthenticationConfig::default()
            .with_certificates_enabled(CertificateAuthConfig::default())
            .authenticate(&Credentials::Certificate(certificate))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not parse"), "{err}");
    }

    #[tokio::test]
    async fn an_unknown_api_key_is_rejected() {
        let config = AuthenticationConfig::default()
            .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(Default::default()));
        let err = config
            .authenticate(&Credentials::ApiKey("nope".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown api key"));
    }

    #[tokio::test]
    async fn a_users_certificate_is_refused_401_without_a_user_and_503_when_unresolved() {
        use crate::authentication::certificate::{
            CertificateFields, CertificateUser, CertificateUsers,
        };
        use jenny_core::domain::{ClientCertificate, DomainError, PrincipalKind};
        use std::time::Duration;

        struct Answer(fn() -> Result<Option<CertificateUser>, DomainError>);
        #[async_trait]
        impl CertificateUsers for Answer {
            async fn user(
                &self,
                _: &CertificateFields,
                _: &ClientCertificate,
            ) -> Result<Option<CertificateUser>, DomainError> {
                (self.0)()
            }
        }

        let ca = rcgen::CertifiedIssuer::self_signed(
            {
                let mut params = rcgen::CertificateParams::default();
                params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
                params
            },
            rcgen::KeyPair::generate().unwrap(),
        )
        .unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["ada.people".to_string()])
            .unwrap()
            .signed_by(&rcgen::KeyPair::generate().unwrap(), &ca)
            .unwrap();
        let credentials = Credentials::Certificate(ClientCertificate::new(leaf.der().to_vec(), []));
        let with = |answer| {
            AuthenticationConfig::default().with_certificates_enabled(
                CertificateAuthConfig::default()
                    .with_user_issuer(ca.der().to_vec())
                    .unwrap()
                    .with_users(Arc::new(Answer(answer))),
            )
        };

        let principal = with(|| Ok(Some(CertificateUser::new("u-ada"))))
            .authenticate(&credentials)
            .await
            .unwrap();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert_eq!(principal.id(), "u-ada");

        let err = with(|| Ok(None))
            .authenticate(&credentials)
            .await
            .unwrap_err();
        assert!(!err.is_unavailable(), "{err}");
        let err = with(|| Err(DomainError::unavailable("down", Duration::from_secs(9))))
            .authenticate(&credentials)
            .await
            .unwrap_err();
        assert_eq!(err.retry_after(), Some(Duration::from_secs(9)), "{err}");
        let err = with(|| Err(DomainError::internal("broken")))
            .authenticate(&credentials)
            .await
            .unwrap_err();
        assert_eq!(err.retry_after(), Some(Duration::from_secs(5)), "{err}");
    }

    #[tokio::test]
    async fn a_known_api_key_yields_its_principal() {
        // The store is keyed by the SHA-256 of the presented key.
        let secret = "s3cret";
        let hashed = sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let store = std::collections::HashMap::from([(
            hashed,
            r#"{"user_id":"svc-1","name":"Batch Job","roles":["Dispatch"]}"#
                .to_string()
                .into_boxed_str(),
        )]);

        let config = AuthenticationConfig::default()
            .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(store));
        let principal = config
            .authenticate(&Credentials::ApiKey(secret.into()))
            .await
            .unwrap();

        assert_eq!(principal.id(), "svc-1");
        assert_eq!(principal.to_string(), "Principal(Batch Job)");
        assert!(principal.has_role("Dispatch"));
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::ApiKey);
        assert!(!credential.is_restricted());
    }

    fn signed_keys() -> SignedKeys {
        SignedKeys::builder("svc")
            .signing_key(
                "k1",
                include_bytes!("../../../docs/data/test-keys/ed25519.pem"),
            )
            .unwrap()
            .build()
            .unwrap()
    }

    fn hashed(secret: &str) -> String {
        sha2::Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[tokio::test]
    async fn signed_and_hashed_keys_work_side_by_side() {
        let keys = Arc::new(signed_keys());
        let store = std::collections::HashMap::from([(
            hashed("plain-secret"),
            r#"{"id":"svc-1"}"#.to_string().into_boxed_str(),
        )]);
        let config = AuthenticationConfig::default()
            .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(store))
            .with_signed_keys_enabled(keys.clone());

        let minted = keys
            .mint(
                &signed_key::MintRequest::new("u-1", std::time::Duration::from_secs(60))
                    .with_scopes(["p-1"]),
            )
            .unwrap();
        let principal = config
            .authenticate(&Credentials::ApiKey(minted.key().into()))
            .await
            .unwrap();
        assert_eq!(principal.id(), "u-1");
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::SignedKey);
        assert_eq!(credential.id(), Some(minted.id()));
        assert_eq!(
            expiry(principal),
            Some(minted.expires_at() as i64),
            "a signed key's exp"
        );

        let hashed = config
            .authenticate(&Credentials::ApiKey("plain-secret".into()))
            .await
            .unwrap();
        assert_eq!(hashed.id(), "svc-1");
        assert_eq!(hashed.credential().unwrap().kind(), CredentialKind::ApiKey);
        assert_eq!(expiry(hashed), None, "a stored key without an expiration");
    }

    #[tokio::test]
    async fn a_signed_key_that_fails_is_never_tried_as_a_hashed_key() {
        let keys = signed_keys();
        let minted = keys
            .mint(&signed_key::MintRequest::new(
                "u-1",
                std::time::Duration::from_secs(60),
            ))
            .unwrap();
        // The same string, as a hashed key that would be accepted.
        let store = std::collections::HashMap::from([(
            hashed(minted.key()),
            r#"{"id":"impostor"}"#.to_string().into_boxed_str(),
        )]);
        let other = SignedKeys::builder("svc")
            .signing_key(
                "other",
                include_bytes!("../../../docs/data/test-keys/p256.pem"),
            )
            .unwrap()
            .build()
            .unwrap();
        let config = AuthenticationConfig::default()
            .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(store))
            .with_signed_keys_enabled(other);
        let err = config
            .authenticate(&Credentials::ApiKey(minted.key().into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown signing key"), "{err}");

        // Without signed keys enabled, it is just a string to look up.
        let config = AuthenticationConfig::default().with_api_key_enabled(
            ApiKeyAuthContextConfig::new_static(std::collections::HashMap::from([(
                hashed(minted.key()),
                r#"{"id":"looked-up"}"#.to_string().into_boxed_str(),
            )])),
        );
        assert_eq!(
            config
                .authenticate(&Credentials::ApiKey(minted.key().into()))
                .await
                .unwrap()
                .id(),
            "looked-up"
        );
    }

    #[tokio::test]
    async fn a_signed_key_presented_as_a_jwt_is_refused_before_any_key_is_fetched() {
        // Even a JWT verifier that would trust the service's own JWKS: as a JWT the key
        // would lose its scopes.
        let keys = signed_keys();
        let minted = keys
            .mint(
                &signed_key::MintRequest::new("u-1", std::time::Duration::from_secs(60))
                    .with_scopes(["p-1"]),
            )
            .unwrap();
        let jwt = JwtAuthContextConfig::new(
            jwk::JwksCache::new("http://127.0.0.1:1/jwks.json", 60),
            vec![],
            vec![],
            vec![],
        );
        let config = AuthenticationConfig::default()
            .with_jwt_enabled(jwt)
            .with_signed_keys_enabled(keys);
        let err = config
            .authenticate(&Credentials::JsonWebToken(minted.key().into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("signed API key"), "{err}");
    }

    /// When the context `principal` is set on says its credential expires, in Unix
    /// seconds.
    fn expiry(principal: Principal) -> Option<i64> {
        jenny_core::port::Context::new()
            .with_principal(principal)
            .credential_expiry()
            .map(|at| at.timestamp())
    }

    #[test]
    fn a_jwt_principal_names_its_token() {
        let principal = Principal::from(JwtClaims {
            user_id: "u".into(),
            token_id: "t-1".into(),
            expiration: 1_900_000_000,
            ..Default::default()
        });
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::JsonWebToken);
        assert_eq!(credential.id(), Some("t-1"));
        assert_eq!(expiry(principal), Some(1_900_000_000), "its exp");
        let anonymous = Principal::from(JwtClaims::default());
        assert_eq!(anonymous.credential().unwrap().id(), None);
    }

    #[tokio::test]
    async fn an_expired_api_key_is_rejected() {
        let hashed = |secret: &str| {
            sha2::Sha256::digest(secret.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let store = std::collections::HashMap::from([
            (
                hashed("old"),
                r#"{"id":"svc-1","expiration":1}"#.to_string().into_boxed_str(),
            ),
            (
                hashed("current"),
                r#"{"id":"svc-2","expiration":32503680000}"#
                    .to_string()
                    .into_boxed_str(),
            ),
        ]);
        let config = AuthenticationConfig::default()
            .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(store));

        let err = config
            .authenticate(&Credentials::ApiKey("old".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expired"));
        let current = config
            .authenticate(&Credentials::ApiKey("current".into()))
            .await
            .unwrap();
        assert_eq!(current.id(), "svc-2");
        assert_eq!(
            expiry(current),
            Some(32503680000),
            "a stored key's expiration"
        );
    }

    #[tokio::test]
    async fn failures_are_counted_by_a_reason_from_a_fixed_set() {
        let recording = jenny_core::testing::metrics::recording();
        let expired = sha2::Sha256::digest(b"metrics-old")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let config = AuthenticationConfig::default().with_api_key_enabled(
            ApiKeyAuthContextConfig::new_static(std::collections::HashMap::from([(
                expired,
                r#"{"id":"svc-1","expiration":1}"#.to_string().into_boxed_str(),
            )])),
        );
        let before = |reason: &str| {
            recording
                .points("jenny.auth.failures")
                .iter()
                .filter(|p| p.attribute("reason") == Some(reason))
                .count()
        };
        let (unknown, old, other) = (before("unknown_key"), before("expired"), before("other"));
        for key in ["nope-4711", "metrics-old"] {
            let _ = config.authenticate(&Credentials::ApiKey(key.into())).await;
        }
        let _ = config
            .authenticate(&Credentials::JsonWebToken("not.a.token".into()))
            .await;
        assert!(before("unknown_key") > unknown);
        assert!(before("expired") > old);
        assert!(before("other") > other, "jwt is not enabled");
        for point in recording.points("jenny.auth.failures") {
            assert_eq!(point.keys(), ["reason"]);
            assert!(
                [
                    "missing",
                    "malformed",
                    "expired",
                    "bad_signature",
                    "unknown_key",
                    "revoked",
                    "revocation_stale",
                    "inactive",
                    "audience",
                    "unavailable",
                    "other"
                ]
                .contains(&point.attribute("reason").unwrap()),
                "{point:?}"
            );
        }
    }

    #[tokio::test]
    async fn opaque_tokens_are_introspected_and_a_jws_never_is() {
        crate::remote::test_server::listened(async {
            use crate::remote::test_server::serve;
            use base64::Engine as _;
            let recording = jenny_core::testing::metrics::recording();
            let server = serve(std::time::Duration::ZERO, |seen| {
                let body = match seen.body.as_str() {
                    "token=opaque-good" => {
                        serde_json::json!({ "active": true, "sub": "u-1", "aud": "notes" })
                    }
                    "token=opaque-foreign" => {
                        serde_json::json!({ "active": true, "sub": "u-1", "aud": "other" })
                    }
                    _ => serde_json::json!({ "active": false }),
                };
                (200, "application/json", body.to_string())
            })
            .await;
            let introspection: introspection::IntrospectionConfig =
                serde_json::from_value(serde_json::json!({
                    "url": server.url, "client_id": "c", "client_secret": "s",
                    "valid_audience": ["notes"],
                }))
                .unwrap();
            let config = AuthenticationConfig::default()
                .with_introspection_enabled(introspection.load().unwrap());
            let bearer = |token: &str| Credentials::JsonWebToken(token.into());

            let principal = config.authenticate(&bearer("opaque-good")).await.unwrap();
            assert_eq!(principal.id(), "u-1");
            assert_eq!(
                principal.credential().unwrap().kind(),
                CredentialKind::OpaqueToken
            );
            assert_eq!(expiry(principal), None, "an answer without an exp");
            let inactive = config
                .authenticate(&bearer("opaque-old"))
                .await
                .unwrap_err();
            assert!(!inactive.is_unavailable(), "{inactive}");
            assert_eq!(server.calls(), 2);

            // A live token issued to another client: 401, counted as audience.
            let audience = || {
                recording
                    .points("jenny.auth.failures")
                    .iter()
                    .filter(|p| p.attribute("reason") == Some("audience"))
                    .count()
            };
            let before = audience();
            let foreign = config
                .authenticate(&bearer("opaque-foreign"))
                .await
                .unwrap_err();
            assert!(!foreign.is_unavailable(), "{foreign}");
            assert!(foreign.to_string().contains("audience"), "{foreign}");
            assert!(audience() > before);
            assert_eq!(server.calls(), 3);

            // A token whose header decodes is a JWS: never introspected, whether JWTs are
            // enabled or not (here they are not).
            let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(r#"{"alg":"RS256","typ":"JWT","kid":"k"}"#);
            let error = config
                .authenticate(&bearer(&format!("{header}.e30.c2ln")))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("jwt authentication"), "{error}");
            assert_eq!(server.calls(), 3);

            // Without introspection, an opaque token is refused as before.
            let error = AuthenticationConfig::default()
                .authenticate(&bearer("opaque-good"))
                .await
                .unwrap_err();
            assert!(!error.is_unavailable());

            // A provider that is down: 503 material, counted as unavailable.
            let unavailable = || {
                recording
                    .points("jenny.auth.failures")
                    .iter()
                    .filter(|p| p.attribute("reason") == Some("unavailable"))
                    .count()
            };
            let before = unavailable();
            let down: introspection::IntrospectionConfig =
                serde_json::from_value(serde_json::json!({
                    "url": "http://127.0.0.1:9/introspect", "client_id": "c", "client_secret": "s",
                    "skip_audience_validation": true,
                }))
                .unwrap();
            let error = AuthenticationConfig::default()
                .with_introspection_enabled(down.load().unwrap())
                .authenticate(&bearer("opaque-good"))
                .await
                .unwrap_err();
            assert!(error.is_unavailable(), "{error}");
            assert_eq!(
                error.retry_after(),
                Some(crate::remote::DEFAULT_FAILURE_TTL)
            );
            assert!(unavailable() > before);

            // Each call is timed, by source and outcome.
            let calls = recording.points("jenny.identity.source.duration");
            assert!(
                calls
                    .iter()
                    .any(|p| p.attribute("jenny.source") == Some("introspection")
                        && p.attribute("outcome") == Some("error")),
                "{calls:?}"
            );
            for point in calls {
                assert_eq!(point.keys(), ["jenny.source", "outcome"]);
                assert!(
                    ["introspection", "userinfo"]
                        .contains(&point.attribute("jenny.source").unwrap())
                );
                assert!(["ok", "timeout", "error"].contains(&point.attribute("outcome").unwrap()));
            }
        })
        .await;
    }

    #[test]
    fn token_errors_map_onto_reasons() {
        use jsonwebtoken::errors::{Error, ErrorKind};
        let reason = |kind: ErrorKind| {
            FailureReason::of_token_error(&anyhow::Error::from(Error::from(kind)))
        };
        assert_eq!(reason(ErrorKind::ExpiredSignature), FailureReason::Expired);
        assert_eq!(
            reason(ErrorKind::InvalidSignature),
            FailureReason::BadSignature
        );
        assert_eq!(reason(ErrorKind::InvalidToken), FailureReason::Malformed);
        assert_eq!(reason(ErrorKind::InvalidIssuer), FailureReason::Other);
        assert_eq!(
            FailureReason::of_token_error(&anyhow::Error::from(jwk::JwkError::JwksLookupError())),
            FailureReason::UnknownKey
        );
        assert_eq!(
            FailureReason::of_token_error(&anyhow::Error::from(jwk::JwkError::JwtError(
                Error::from(ErrorKind::ExpiredSignature)
            ))),
            FailureReason::Expired
        );
        let malformed = jsonwebtoken::decode_header("not-a-token").unwrap_err();
        assert_eq!(
            FailureReason::of_token_error(&anyhow::Error::from(malformed)),
            FailureReason::Malformed
        );
    }

    #[tokio::test]
    async fn the_config_is_usable_through_the_port() {
        let erased: std::sync::Arc<dyn Authenticator> =
            std::sync::Arc::new(AuthenticationConfig::default());
        assert!(
            erased
                .authenticate(&Credentials::ApiKey("x".into()))
                .await
                .is_err()
        );
    }
}
