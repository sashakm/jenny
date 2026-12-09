//! Opaque bearer tokens, authenticated through the identity provider's token
//! introspection (RFC 7662, ADR-024).
//!
//! A `Bearer` credential whose header does not decode as a JWS is not a JWT. Without
//! introspection it is refused, as it always was. With it,
//! [`AuthenticationConfig`](super::AuthenticationConfig) asks the provider about it,
//! under `security.identity.introspection` in a jenny-server configuration:
//!
//! ```yaml
//! security:
//!   identity:
//!     introspection:
//!       url: https://idp.example.com/oauth2/introspect
//!       client_id: notes
//!       client_secret_path: /etc/jenny-idp/client-secret   # a mounted secret, or:
//!       # client_secret: …          # JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET
//!       valid_audience: [notes]     # and/or valid_authorizing_parties: [notes-web]
//!       timeout: 2s                 # the defaults
//!       failure_ttl: 5s
//!       max_cache_ttl: 1h
//! ```
//!
//! The request is a form `POST` of `token`, with HTTP Basic client authentication (the
//! client id and secret form-encoded first, RFC 6749 §2.3.1), and only an
//! `application/json` answer is read. Then:
//!
//! - `active: true` with a `sub` authenticates a principal named by `sub`, carrying
//!   every field of the answer as its attributes, as a JWT's claims are: the identity
//!   schema's `claim` sources read them (`{ claim: scope }`, `{ claim: email }`). Its
//!   credential is an [`OpaqueToken`](jenny_core::domain::CredentialKind::OpaqueToken),
//!   with the answer's `jti` as its id when there is one.
//! - `active: false`, an `exp` that has passed, or no `sub`, is refused: 401.
//! - The answer is held to the same audience rules as a JWT
//!   ([`OidcConfig`](super::jwt::OidcConfig)): its `aud` (a string or an array) must name
//!   one of `valid_audience` when that is set, and its `azp` (or, without one, its
//!   `client_id`) must be one of `valid_authorizing_parties` when that is set. A token
//!   the provider issued to another client is refused, 401, counted as
//!   [`audience`](FailureReason::Audience). Many providers answer for any live token of
//!   theirs, whichever client asks, so the configuration is refused at startup
//!   without either list, unless `skip_audience_validation: true` accepts that
//!   explicitly.
//! - A provider that cannot be asked (see [the shared remote module](crate::remote)) fails
//!   authentication as [unavailable](jenny_core::domain::AuthenticationError::Unavailable):
//!   503, `Retry-After` its `failure_ttl`. Introspection is always required: without
//!   it an opaque token cannot authenticate at all.
//!
//! Answers are cached per SHA-256 of the token until the answer's `exp`, and at most
//! `max_cache_ttl`; concurrent requests with one token make one call; failures are
//! remembered for `failure_ttl` (see [the shared remote module](crate::remote)). A token that decodes as
//! a JWS, a JWT or a signed API key, is never introspected. The token and the client
//! secret are never logged, and `Debug` shows the secret as `<redacted>`.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;
use tracing::warn;
use url::Url;

use jenny_core::domain::{AuthenticationError, CredentialDescriptor, CredentialKind, Principal};

use super::FailureReason;
use crate::remote::{self, SourceError, TokenCache};

/// The `security.identity.introspection` section. See the [module](self).
#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IntrospectionConfig {
    /// The provider's introspection endpoint. OIDC discovery of it is not built: it is
    /// configured.
    pub url: Url,
    /// The client this service authenticates to the provider as.
    pub client_id: String,
    /// The client's secret, best set through the environment
    /// (`JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET`). Exactly one of this
    /// and `client_secret_path`.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// A file holding the client's secret, such as a mounted Kubernetes secret; read at
    /// startup, a trailing newline dropped.
    #[serde(default)]
    pub client_secret_path: Option<PathBuf>,
    /// The audiences this service accepts: the answer's `aud` (a string or an array)
    /// must contain one of them. As [`OidcConfig::valid_audience`](super::jwt::OidcConfig::valid_audience).
    #[serde(default)]
    pub valid_audience: Option<Vec<String>>,
    /// The authorizing parties this service accepts: the answer's `azp`, or its
    /// `client_id` when it has no `azp`, must be one of them. As
    /// [`OidcConfig::valid_authorizing_parties`](super::jwt::OidcConfig::valid_authorizing_parties).
    #[serde(default)]
    pub valid_authorizing_parties: Option<Vec<String>>,
    /// Accept tokens whatever audience and authorizing party they name. Default: false
    ///
    /// Without either check, a token the provider issued to *any* client is accepted
    /// here, so this has to be asked for explicitly.
    #[serde(default)]
    pub skip_audience_validation: bool,
    /// How long a call may take. Default: 2 s.
    #[serde(
        default = "remote::default_timeout",
        deserialize_with = "remote::duration"
    )]
    pub timeout: Duration,
    /// How long a failed call is remembered, and the `Retry-After` of the 503 meanwhile.
    /// Default: 5 s.
    #[serde(
        default = "remote::default_failure_ttl",
        deserialize_with = "remote::duration"
    )]
    pub failure_ttl: Duration,
    /// The longest an answer is served, whatever its `exp`. Default: 1 h.
    #[serde(
        default = "remote::default_max_cache_ttl",
        deserialize_with = "remote::duration"
    )]
    pub max_cache_ttl: Duration,
}

impl fmt::Debug for IntrospectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IntrospectionConfig")
            .field("url", &self.url.as_str())
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("client_secret_path", &self.client_secret_path)
            .field("valid_audience", &self.valid_audience)
            .field("valid_authorizing_parties", &self.valid_authorizing_parties)
            .field("skip_audience_validation", &self.skip_audience_validation)
            .field("timeout", &self.timeout)
            .field("failure_ttl", &self.failure_ttl)
            .field("max_cache_ttl", &self.max_cache_ttl)
            .finish()
    }
}

/// Why `security.identity.introspection` does not load.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IntrospectionConfigError {
    #[error("set exactly one of `client_secret` and `client_secret_path`")]
    Secret,
    #[error("could not read `client_secret_path` {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("`client_secret_path` {0} is empty")]
    Empty(PathBuf),
    #[error("`timeout` must be more than zero")]
    Timeout,
    #[error("the HTTP client could not be built: {0}")]
    Client(String),
    #[error(
        "set `valid_audience` or `valid_authorizing_parties`; without either, tokens the \
         provider issued to any other client are accepted (`skip_audience_validation: true` \
         allows that explicitly)"
    )]
    Audience,
}

impl IntrospectionConfig {
    /// The client, with its secret read. Fails when there is not exactly one secret, or
    /// its file cannot be read or is empty, and when neither `valid_audience` nor
    /// `valid_authorizing_parties` is set, unless `skip_audience_validation` says so.
    pub fn load(&self) -> Result<Introspection, IntrospectionConfigError> {
        let secret = match (&self.client_secret, &self.client_secret_path) {
            (Some(secret), None) if !secret.is_empty() => secret.clone(),
            (None, Some(path)) => {
                let read = std::fs::read_to_string(path).map_err(|source| {
                    IntrospectionConfigError::Read {
                        path: path.clone(),
                        source,
                    }
                })?;
                let secret = read.trim_end_matches(['\r', '\n']).to_string();
                if secret.is_empty() {
                    return Err(IntrospectionConfigError::Empty(path.clone()));
                }
                secret
            }
            _ => return Err(IntrospectionConfigError::Secret),
        };
        if self.timeout.is_zero() {
            return Err(IntrospectionConfigError::Timeout);
        }
        let valid_audience = self.valid_audience.clone().unwrap_or_default();
        let valid_authorizing_parties = self.valid_authorizing_parties.clone().unwrap_or_default();
        if valid_audience.is_empty() && valid_authorizing_parties.is_empty() {
            if !self.skip_audience_validation {
                return Err(IntrospectionConfigError::Audience);
            }
            warn!(
                "identity: introspected tokens' audience and authorizing party are not checked. \
                 This is insecure."
            );
        }
        Ok(Introspection {
            url: self.url.clone(),
            client_id: self.client_id.clone(),
            secret,
            valid_audience,
            valid_authorizing_parties,
            timeout: self.timeout,
            failure_ttl: self.failure_ttl,
            client: remote::client().map_err(IntrospectionConfigError::Client)?,
            cache: TokenCache::new(self.failure_ttl, self.max_cache_ttl),
        })
    }
}

/// Why an opaque token did not authenticate.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum IntrospectionError {
    /// The provider says the token is not active, or its `exp` has passed.
    #[error("the token is not active")]
    Inactive,
    /// The provider says it is active, but names no subject.
    #[error("the introspected token names no subject (`sub`)")]
    NoSubject,
    /// The token was issued to another client: its `aud` names none of
    /// `valid_audience`, or its `azp` (`client_id`) none of `valid_authorizing_parties`.
    #[error("the introspected token was issued for another audience or authorizing party")]
    Audience,
    /// The provider could not be asked.
    #[error("token introspection failed: {0}")]
    Unavailable(SourceError),
}

impl IntrospectionError {
    /// How `jenny.auth.failures` counts it.
    pub fn reason(&self) -> FailureReason {
        match self {
            Self::Inactive | Self::NoSubject => FailureReason::Inactive,
            Self::Audience => FailureReason::Audience,
            Self::Unavailable(_) => FailureReason::Unavailable,
        }
    }
}

/// A client of the provider's introspection endpoint, with the per-token cache. Made by
/// [`IntrospectionConfig::load`]; given to
/// [`AuthenticationConfig::with_introspection_enabled`](super::AuthenticationConfig::with_introspection_enabled).
pub struct Introspection {
    url: Url,
    client_id: String,
    secret: String,
    valid_audience: Vec<String>,
    valid_authorizing_parties: Vec<String>,
    timeout: Duration,
    failure_ttl: Duration,
    client: reqwest::Client,
    cache: TokenCache<Arc<Map<String, Value>>>,
}

impl fmt::Debug for Introspection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Introspection")
            .field("url", &self.url.as_str())
            .field("client_id", &self.client_id)
            .field("valid_audience", &self.valid_audience)
            .field("valid_authorizing_parties", &self.valid_authorizing_parties)
            .field("timeout", &self.timeout)
            .field("failure_ttl", &self.failure_ttl)
            .finish_non_exhaustive()
    }
}

impl Introspection {
    /// The principal `token` stands for, from the cache while fresh, else from the
    /// provider.
    pub async fn principal(&self, token: &str) -> Result<Principal, IntrospectionError> {
        let answer = self
            .cache
            .get(token, async {
                let fields = self.call(token).await.inspect_err(|error| {
                    warn!(
                        error = %error,
                        retry_in = ?self.failure_ttl,
                        "identity: token introspection failed; opaque tokens are refused as unavailable"
                    );
                })?;
                let exp = remote::expiry(&fields, "exp");
                Ok((Arc::new(fields), exp))
            })
            .await
            .map_err(IntrospectionError::Unavailable)?;
        let expired = remote::expiry(&answer, "exp").is_some_and(|exp| exp <= remote::unix_now());
        if answer.get("active") != Some(&Value::Bool(true)) || expired {
            return Err(IntrospectionError::Inactive);
        }
        if !self.issued_for_this_service(&answer) {
            return Err(IntrospectionError::Audience);
        }
        let Some(subject) = answer
            .get("sub")
            .and_then(Value::as_str)
            .filter(|sub| !sub.is_empty())
        else {
            return Err(IntrospectionError::NoSubject);
        };
        let mut credential = CredentialDescriptor::new(CredentialKind::OpaqueToken);
        if let Some(jti) = answer.get("jti").and_then(Value::as_str) {
            credential = credential.with_id(jti);
        }
        if let Some(exp) = remote::expiry(&answer, "exp") {
            credential = credential.with_expires_at_unix(exp);
        }
        Ok(Principal::builder(subject)
            .with_attributes((*answer).clone())
            .build()
            .with_credential(credential))
    }

    /// Whether the answer's `aud` and `azp` (or `client_id`) are ones this service
    /// accepts. An empty list checks nothing.
    fn issued_for_this_service(&self, answer: &Map<String, Value>) -> bool {
        let audience_ok = self.valid_audience.is_empty()
            || match answer.get("aud") {
                Some(Value::String(aud)) => self.valid_audience.contains(aud),
                Some(Value::Array(auds)) => auds
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|aud| self.valid_audience.iter().any(|valid| valid == aud)),
                _ => false,
            };
        let party_ok = self.valid_authorizing_parties.is_empty()
            || answer
                .get("azp")
                .and_then(Value::as_str)
                .or_else(|| answer.get("client_id").and_then(Value::as_str))
                .is_some_and(|party| {
                    self.valid_authorizing_parties
                        .iter()
                        .any(|valid| valid == party)
                });
        audience_ok && party_ok
    }

    /// How long a failure is remembered: the `Retry-After` of an unavailable
    /// introspection.
    pub fn failure_ttl(&self) -> Duration {
        self.failure_ttl
    }

    /// `error` as authentication reports it: 401 for a token the provider refused, 503
    /// with `Retry-After` for a provider that could not be asked.
    pub fn authentication_error(&self, error: &IntrospectionError) -> AuthenticationError {
        match error {
            IntrospectionError::Unavailable(_) => {
                AuthenticationError::unavailable(error.to_string(), self.failure_ttl)
            }
            _ => AuthenticationError::unauthenticated(error.to_string()),
        }
    }

    async fn call(&self, token: &str) -> Result<Map<String, Value>, SourceError> {
        let encode = |value: &str| {
            url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
        };
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token)
            .finish();
        let request = self
            .client
            .post(self.url.clone())
            .basic_auth(encode(&self.client_id), Some(encode(&self.secret)))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body);
        remote::call("introspection", request, self.timeout).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::test_server::{Reply, Seen, listened, serve};
    use serde_json::json;

    fn config(url: &str) -> IntrospectionConfig {
        serde_json::from_value(json!({
            "url": format!("{url}/introspect"),
            "client_id": "notes app",
            "client_secret": "s3cr&t",
            "valid_audience": ["notes"],
        }))
        .unwrap()
    }

    /// A configuration with `checks` (`valid_audience`, …) instead of the default
    /// `valid_audience: [notes]`.
    fn checked(url: &str, checks: Value) -> IntrospectionConfig {
        let mut config = json!({
            "url": format!("{url}/introspect"), "client_id": "notes", "client_secret": "s",
        });
        config
            .as_object_mut()
            .unwrap()
            .extend(checks.as_object().unwrap().clone());
        serde_json::from_value(config).unwrap()
    }

    /// An active answer for `u-1`, with the fields of the token, which is their JSON.
    fn echo(seen: &Seen) -> Reply {
        let token = url::form_urlencoded::parse(seen.body.as_bytes())
            .find(|(key, _)| key == "token")
            .map(|(_, token)| token.into_owned())
            .unwrap_or_default();
        let mut body = json!({ "active": true, "sub": "u-1", "exp": remote::now() + 60 });
        let fields: Map<String, Value> = serde_json::from_str(&token).unwrap();
        body.as_object_mut().unwrap().extend(fields);
        (200, "application/json", body.to_string())
    }

    fn active(seen: &Seen) -> Reply {
        let token = seen.body.strip_prefix("token=").unwrap_or_default();
        let body = match token {
            "good" => json!({
                "active": true, "sub": "u-1", "scope": "read write", "jti": "j-1", "aud": "notes",
                "exp": remote::now() + 60, "email": "ada@example.com",
            }),
            "nosub" => json!({ "active": true, "aud": "notes" }),
            "expired" => json!({ "active": true, "sub": "u-1", "exp": remote::now() - 1 }),
            _ => json!({ "active": false }),
        };
        (200, "application/json", body.to_string())
    }

    #[tokio::test]
    async fn an_active_token_is_a_principal_with_the_answer_as_its_claims() {
        let server = serve(Duration::ZERO, active).await;
        let introspection = config(&server.url).load().unwrap();
        let principal = introspection.principal("good").await.unwrap();
        assert_eq!(principal.id(), "u-1");
        assert_eq!(
            principal.attribute::<String>("email").as_deref(),
            Some("ada@example.com")
        );
        assert_eq!(
            principal.attribute::<String>("scope").as_deref(),
            Some("read write")
        );
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::OpaqueToken);
        assert_eq!(credential.id(), Some("j-1"));
        let exp = principal.attribute::<i64>("exp").unwrap();
        let cx = jenny_core::port::Context::new().with_principal(principal.clone());
        assert_eq!(
            cx.credential_expiry().map(|at| at.timestamp()),
            Some(exp),
            "the answer's exp"
        );

        // A form POST of the token, with Basic client authentication, form-encoded.
        let seen = server.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.path, "/introspect");
        assert_eq!(seen.body, "token=good");
        assert_eq!(
            seen.header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        use base64::Engine as _;
        let basic = base64::engine::general_purpose::STANDARD.encode("notes+app:s3cr%26t");
        assert_eq!(
            seen.header("authorization"),
            Some(format!("Basic {basic}").as_str())
        );
    }

    #[tokio::test]
    async fn inactive_and_subjectless_tokens_are_refused() {
        let server = serve(Duration::ZERO, active).await;
        let introspection = config(&server.url).load().unwrap();
        let inactive = introspection.principal("revoked").await.unwrap_err();
        assert_eq!(inactive, IntrospectionError::Inactive);
        assert_eq!(inactive.reason(), FailureReason::Inactive);
        assert!(
            !introspection
                .authentication_error(&inactive)
                .is_unavailable()
        );
        assert_eq!(
            introspection.principal("nosub").await.unwrap_err(),
            IntrospectionError::NoSubject
        );
        assert_eq!(
            introspection.principal("expired").await.unwrap_err(),
            IntrospectionError::Inactive,
            "active, but past its exp"
        );
    }

    #[tokio::test]
    async fn the_audience_must_be_one_of_valid_audience() {
        let server = serve(Duration::ZERO, echo).await;
        let introspection = checked(&server.url, json!({ "valid_audience": ["notes", "web"] }))
            .load()
            .unwrap();
        for accepted in [
            json!({ "aud": "notes" }),
            json!({ "aud": ["account", "web"] }),
            json!({ "aud": "web", "azp": "anyone" }),
        ] {
            let principal = introspection.principal(&accepted.to_string()).await;
            assert_eq!(principal.unwrap().id(), "u-1", "{accepted}");
        }
        for refused in [
            json!({ "aud": "reports" }),
            json!({ "aud": ["account", "reports"] }),
            json!({ "aud": [] }),
            json!({ "aud": "" }),
            json!({ "aud": 7 }),
            json!({}),
            json!({ "azp": "notes", "client_id": "notes" }),
        ] {
            let error = introspection
                .principal(&refused.to_string())
                .await
                .unwrap_err();
            assert_eq!(error, IntrospectionError::Audience, "{refused}");
            assert_eq!(error.reason(), FailureReason::Audience);
            let error = introspection.authentication_error(&error);
            assert!(!error.is_unavailable(), "a 401, not a 503");
        }
    }

    #[tokio::test]
    async fn the_authorizing_party_is_azp_else_client_id() {
        let server = serve(Duration::ZERO, echo).await;
        let introspection = checked(
            &server.url,
            json!({ "valid_authorizing_parties": ["notes-web"] }),
        )
        .load()
        .unwrap();
        for accepted in [
            json!({ "azp": "notes-web" }),
            json!({ "client_id": "notes-web" }),
            json!({ "azp": null, "client_id": "notes-web" }),
            // No `aud` is needed when only authorizing parties are checked.
            json!({ "azp": "notes-web", "aud": "anything" }),
        ] {
            let principal = introspection.principal(&accepted.to_string()).await;
            assert!(principal.is_ok(), "{accepted}");
        }
        for refused in [
            json!({ "azp": "reports" }),
            json!({ "client_id": "reports" }),
            // `azp` is the authorizing party when there is one.
            json!({ "azp": "reports", "client_id": "notes-web" }),
            json!({ "aud": "notes-web" }),
            json!({}),
        ] {
            assert_eq!(
                introspection.principal(&refused.to_string()).await,
                Err(IntrospectionError::Audience),
                "{refused}"
            );
        }

        // With both, both must match.
        let both = checked(
            &server.url,
            json!({ "valid_audience": ["notes"], "valid_authorizing_parties": ["notes-web"] }),
        )
        .load()
        .unwrap();
        assert!(
            both.principal(&json!({ "aud": "notes", "azp": "notes-web" }).to_string())
                .await
                .is_ok()
        );
        for refused in [
            json!({ "aud": "notes", "azp": "reports" }),
            json!({ "aud": "reports", "azp": "notes-web" }),
        ] {
            assert_eq!(
                both.principal(&refused.to_string()).await,
                Err(IntrospectionError::Audience),
                "{refused}"
            );
        }
    }

    #[tokio::test]
    async fn neither_check_needs_skip_audience_validation() {
        for unchecked in [
            json!({}),
            json!({ "valid_audience": [], "valid_authorizing_parties": [] }),
            json!({ "valid_audience": null }),
            json!({ "skip_audience_validation": false }),
        ] {
            let error = checked("http://idp", unchecked.clone()).load().unwrap_err();
            assert!(
                matches!(error, IntrospectionConfigError::Audience),
                "{unchecked}: {error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains("valid_audience")
                    && message.contains("any other client")
                    && message.contains("skip_audience_validation: true"),
                "{message}"
            );
        }

        let server = serve(Duration::ZERO, echo).await;
        let skipped = checked(&server.url, json!({ "skip_audience_validation": true }))
            .load()
            .unwrap();
        for anything in [json!({ "aud": "reports", "azp": "reports" }), json!({})] {
            assert!(
                skipped.principal(&anything.to_string()).await.is_ok(),
                "{anything}"
            );
        }
        // Lists set beside it are still checked.
        let both = checked(
            &server.url,
            json!({ "skip_audience_validation": true, "valid_audience": ["notes"] }),
        )
        .load()
        .unwrap();
        assert_eq!(
            both.principal(&json!({ "aud": "reports" }).to_string())
                .await,
            Err(IntrospectionError::Audience)
        );
    }

    #[tokio::test]
    async fn a_token_for_another_audience_is_not_introspected_again() {
        listened(async {
            let server = serve(Duration::ZERO, echo).await;
            let introspection = config(&server.url).load().unwrap();
            let foreign = json!({ "aud": "reports" }).to_string();
            for _ in 0..3 {
                assert_eq!(
                    introspection.principal(&foreign).await,
                    Err(IntrospectionError::Audience)
                );
            }
            assert_eq!(server.calls(), 1, "cached until its exp, as any answer");
        })
        .await;
    }

    #[tokio::test]
    async fn answers_are_cached_and_failures_remembered() {
        listened(async {
            let server = serve(Duration::ZERO, active).await;
            let introspection = config(&server.url).load().unwrap();
            for _ in 0..3 {
                introspection.principal("good").await.unwrap();
                introspection.principal("revoked").await.unwrap_err();
            }
            assert_eq!(server.calls(), 2);

            let down = serve(Duration::ZERO, |_| (503, "text/plain", "down".into())).await;
            let introspection = config(&down.url).load().unwrap();
            for _ in 0..3 {
                let error = introspection.principal("good").await.unwrap_err();
                assert_eq!(
                    error,
                    IntrospectionError::Unavailable(SourceError::Status(503))
                );
                let error = introspection.authentication_error(&error);
                assert_eq!(error.retry_after(), Some(remote::DEFAULT_FAILURE_TTL));
            }
            assert_eq!(down.calls(), 1, "remembered for failure_ttl");
        })
        .await;
    }

    #[tokio::test]
    async fn a_slow_provider_times_out_and_is_not_asked_again_within_failure_ttl() {
        listened(async {
            let slow = serve(Duration::from_secs(5), active).await;
            let mut config = config(&slow.url);
            config.timeout = Duration::from_millis(100);
            let introspection = config.load().unwrap();
            let started = std::time::Instant::now();
            let error = introspection.principal("good").await.unwrap_err();
            assert_eq!(
                error,
                IntrospectionError::Unavailable(SourceError::Timeout(Duration::from_millis(100)))
            );
            // The second request neither calls nor waits.
            let again = std::time::Instant::now();
            introspection.principal("good").await.unwrap_err();
            assert!(again.elapsed() < Duration::from_millis(50));
            assert!(started.elapsed() < Duration::from_secs(2));
            assert_eq!(slow.calls(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn only_a_json_object_is_an_answer() {
        listened(async {
            for reply in [
                (200, "text/html", "<html/>".to_string()),
                (200, "application/json", "[1]".to_string()),
                (200, "application/json", "{ not json".to_string()),
                (401, "application/json", "{}".to_string()),
            ] {
                let server = serve(Duration::ZERO, move |_| reply.clone()).await;
                let error = config(&server.url).load().unwrap().principal("t").await;
                assert!(
                    matches!(error, Err(IntrospectionError::Unavailable(_))),
                    "{error:?}"
                );
            }
            // A charset parameter is fine.
            let server = serve(Duration::ZERO, |_| {
                (
                    200,
                    "application/json; charset=utf-8",
                    r#"{"active":true,"sub":"u","aud":"notes"}"#.into(),
                )
            })
            .await;
            assert!(
                config(&server.url)
                    .load()
                    .unwrap()
                    .principal("t")
                    .await
                    .is_ok()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn neither_the_token_nor_the_secret_is_logged() {
        use std::sync::Mutex;
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let down = serve(Duration::ZERO, |_| {
            (500, "text/plain", "s3cr&t token-4711".into())
        })
        .await;
        let introspection = config(&down.url).load().unwrap();
        let error = introspection.principal("token-4711").await.unwrap_err();
        let authentication = introspection.authentication_error(&error);
        let up = serve(Duration::ZERO, active).await;
        let introspection = config(&up.url).load().unwrap();
        introspection.principal("good").await.unwrap();
        introspection.principal("token-4711").await.unwrap_err();

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("token introspection failed"), "{log}");
        for secret in ["token-4711", "s3cr", "token=good", "ada@example.com"] {
            assert!(!log.contains(secret), "{secret} in {log}");
            assert!(!authentication.reason().contains(secret));
        }
    }

    #[test]
    fn exactly_one_secret_is_read_and_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, "from-file\n").unwrap();
        let mut config = config("http://idp");
        assert!(!format!("{config:?}").contains("s3cr&t"));
        let loaded = config.load().unwrap();
        assert!(!format!("{loaded:?}").contains("s3cr&t"));

        config.client_secret_path = Some(path.clone());
        assert!(matches!(
            config.load(),
            Err(IntrospectionConfigError::Secret)
        ));
        config.client_secret = None;
        assert_eq!(config.load().unwrap().secret, "from-file");
        std::fs::write(&path, "\n").unwrap();
        assert!(matches!(
            config.load(),
            Err(IntrospectionConfigError::Empty(_))
        ));
        config.client_secret_path = Some(dir.path().join("missing"));
        assert!(matches!(
            config.load(),
            Err(IntrospectionConfigError::Read { .. })
        ));
        config.client_secret_path = None;
        assert!(matches!(
            config.load(),
            Err(IntrospectionConfigError::Secret)
        ));

        let defaults = self::config("http://idp");
        assert_eq!(defaults.timeout, Duration::from_secs(2));
        assert_eq!(defaults.failure_ttl, Duration::from_secs(5));
        assert_eq!(defaults.max_cache_ttl, Duration::from_secs(3600));
        assert!(
            serde_json::from_value::<IntrospectionConfig>(json!({
                "url": "http://idp", "client_id": "c", "client_secret": "s", "secret": "x",
            }))
            .is_err(),
            "unknown keys are refused"
        );
    }
}
