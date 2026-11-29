//! Turning credentials into a [`Principal`].
pub mod api_key;
pub mod jwk;
pub mod jwt;
pub mod policy;

use async_trait::async_trait;
use sha2::Digest;

use jenny_core::domain::{AuthenticationError, Credentials, Principal};
use jenny_core::port::outbound::Authenticator;

use crate::authentication::{
    api_key::{ApiKeyAuthContextConfig, ApiKeyClaims},
    jwt::{JwtAuthContextConfig, JwtClaims},
};

impl From<JwtClaims> for Principal {
    fn from(value: JwtClaims) -> Self {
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
    }
}

/// Which authentication mechanisms this service accepts.
///
/// Each mechanism is opt-in: a credential whose scheme has not been enabled is
/// rejected rather than silently ignored, so turning off JWT support cannot
/// accidentally leave a door open.
#[derive(Clone, Debug, Default)]
pub struct AuthenticationConfig {
    api_key: Option<ApiKeyAuthContextConfig>,
    jwt: Option<JwtAuthContextConfig>,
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
    /// Anything else: a wrong issuer or audience, an algorithm the key policy refuses for
    /// its key, a mechanism that is not enabled, a store that could not be read.
    Other,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::BadSignature => "bad_signature",
            Self::UnknownKey => "unknown_key",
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
            (Err(AuthenticationError(message)), Some(reason))
        };
        match credentials {
            Credentials::ApiKey(secret) => {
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
                (Ok(Principal::from(claims)), None)
            }
            Credentials::JsonWebToken(token) => {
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
        assert_eq!(
            config
                .authenticate(&Credentials::ApiKey("current".into()))
                .await
                .unwrap()
                .id(),
            "svc-2"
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
                    "other"
                ]
                .contains(&point.attribute("reason").unwrap()),
                "{point:?}"
            );
        }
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
