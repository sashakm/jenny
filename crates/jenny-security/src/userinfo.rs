//! Attributes from the identity provider's OIDC `userinfo` endpoint (ADR-024).
//!
//! An identity schema attribute may name a `userinfo` field as a source, as it names a
//! claim:
//!
//! ```yaml
//! security:
//!   identity:
//!     attributes:
//!       email:
//!         type: string
//!         from: [{ claim: email, if: email_verified }, { userinfo: email }]
//!     userinfo:
//!       url: https://idp.example.com/oauth2/userinfo
//!       timeout: 2s           # the defaults
//!       failure_ttl: 5s
//!       max_cache_ttl: 1h
//!       required: false
//! ```
//!
//! [`IdentityAuthenticator`](crate::IdentityAuthenticator) calls it with the bearer token
//! the request presented (`Authorization: Bearer`, a JWT or an introspected opaque
//! token), only when the schema has a `userinfo` source, and never for an API key, a
//! signed key or a client certificate, which have no token to present. Only an
//! `application/json` answer is read; a signed (`application/jwt`) one is a failure.
//!
//! An answer whose `sub` is not the principal's id is discarded, with a `warn`, as OIDC
//! Core 5.3.2 requires: its attributes are absent. Answers are cached per SHA-256 of
//! the token until the token's `exp` (its `expiration` claim, or an introspection
//! answer's `exp`), and at most `max_cache_ttl`; concurrent requests with one token make
//! one call; failures are remembered for `failure_ttl` (see [the shared remote module](crate::remote)).
//!
//! A call that fails leaves its attributes absent, so a policy that needs one denies.
//! With `required: true` it fails authentication instead, as
//! [unavailable](jenny_core::domain::AuthenticationError::Unavailable): 503, with
//! `Retry-After` its `failure_ttl`, counted in `jenny.auth.failures` as `unavailable`. A discarded answer is not a failure: its attributes
//! are absent either way.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;
use tracing::warn;
use url::Url;

use jenny_core::domain::{AuthenticationError, Principal};

use crate::remote::{self, TokenCache};

/// The `security.identity.userinfo` section. See the [module](self).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UserinfoConfig {
    /// The provider's `userinfo` endpoint. OIDC discovery of it is not built: it is
    /// configured.
    pub url: Url,
    /// How long a call may take. Default: 2 s.
    #[serde(
        default = "remote::default_timeout",
        deserialize_with = "remote::duration"
    )]
    pub timeout: Duration,
    /// How long a failed call is remembered. Default: 5 s.
    #[serde(
        default = "remote::default_failure_ttl",
        deserialize_with = "remote::duration"
    )]
    pub failure_ttl: Duration,
    /// The longest an answer is served, whatever the token's `exp`. Default: 1 h.
    #[serde(
        default = "remote::default_max_cache_ttl",
        deserialize_with = "remote::duration"
    )]
    pub max_cache_ttl: Duration,
    /// Fail authentication (503) when `userinfo` cannot be asked, rather than leave its
    /// attributes absent. Default: `false`.
    #[serde(default)]
    pub required: bool,
}

/// Why `security.identity.userinfo` does not load.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum UserinfoConfigError {
    #[error("`timeout` must be more than zero")]
    Timeout,
    #[error("the HTTP client could not be built: {0}")]
    Client(String),
}

impl UserinfoConfig {
    /// The client.
    pub fn load(&self) -> Result<Userinfo, UserinfoConfigError> {
        if self.timeout.is_zero() {
            return Err(UserinfoConfigError::Timeout);
        }
        Ok(Userinfo {
            url: self.url.clone(),
            timeout: self.timeout,
            failure_ttl: self.failure_ttl,
            required: self.required,
            client: remote::client().map_err(UserinfoConfigError::Client)?,
            cache: TokenCache::new(self.failure_ttl, self.max_cache_ttl),
        })
    }
}

/// A client of the provider's `userinfo` endpoint, with the per-token cache. Made by
/// [`UserinfoConfig::load`]; given to
/// [`IdentityAuthenticator::with_userinfo`](crate::IdentityAuthenticator::with_userinfo).
pub struct Userinfo {
    url: Url,
    timeout: Duration,
    failure_ttl: Duration,
    required: bool,
    client: reqwest::Client,
    /// `None` for an answer that was discarded.
    cache: TokenCache<Option<Arc<Map<String, Value>>>>,
}

impl fmt::Debug for Userinfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Userinfo")
            .field("url", &self.url.as_str())
            .field("timeout", &self.timeout)
            .field("failure_ttl", &self.failure_ttl)
            .field("required", &self.required)
            .finish_non_exhaustive()
    }
}

impl Userinfo {
    /// What `userinfo` says about `principal`, who presented `token`: from the cache
    /// while fresh, else from the provider. `None` when it failed or was discarded,
    /// unless it is `required` and failed, which is an
    /// [unavailable](AuthenticationError::Unavailable) error.
    pub async fn fetch(
        &self,
        token: &str,
        principal: &Principal,
    ) -> Result<Option<Arc<Map<String, Value>>>, AuthenticationError> {
        let exp = ["expiration", "exp"]
            .iter()
            .find_map(|name| principal.raw_attribute(name).and_then(Value::as_u64));
        let answer = self
            .cache
            .get(token, async {
                let request = self.client.get(self.url.clone()).bearer_auth(token);
                match remote::call("userinfo", request, self.timeout).await {
                    Ok(fields)
                        if fields.get("sub").and_then(Value::as_str) == Some(principal.id()) =>
                    {
                        Ok((Some(Arc::new(fields)), exp))
                    }
                    Ok(_) => {
                        // Neither value is logged: the principal is in the request's span.
                        warn!(
                            required = self.required,
                            "identity: the userinfo answer's `sub` is not the principal's id; \
                             it is discarded (OIDC Core 5.3.2)"
                        );
                        Ok((None, exp))
                    }
                    Err(error) => {
                        warn!(
                            error = %error,
                            retry_in = ?self.failure_ttl,
                            required = self.required,
                            "identity: userinfo failed; its attributes are absent"
                        );
                        Err(error)
                    }
                }
            })
            .await;
        match answer {
            Ok(fields) => Ok(fields),
            Err(error) if self.required => {
                crate::authentication::count_failure(
                    crate::authentication::FailureReason::Unavailable,
                );
                Err(AuthenticationError::unavailable(
                    format!("userinfo failed: {error}"),
                    self.failure_ttl,
                ))
            }
            Err(_) => Ok(None),
        }
    }

    /// Whether a failure fails authentication.
    pub fn required(&self) -> bool {
        self.required
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::test_server::{listened, serve};
    use serde_json::json;

    fn config(url: &str) -> UserinfoConfig {
        serde_json::from_value(json!({ "url": format!("{url}/userinfo") })).unwrap()
    }

    fn principal(id: &str) -> Principal {
        Principal::builder(id)
            .with_attribute("expiration", remote::now() + 60)
            .build()
    }

    #[tokio::test]
    async fn it_is_called_with_the_bearer_token_and_cached() {
        let server = serve(Duration::ZERO, |_| {
            (
                200,
                "application/json",
                json!({ "sub": "u-1", "email": "a@x" }).to_string(),
            )
        })
        .await;
        let userinfo = config(&server.url).load().unwrap();
        for _ in 0..3 {
            let fields = userinfo
                .fetch("tok", &principal("u-1"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fields.get("email"), Some(&json!("a@x")));
        }
        assert_eq!(server.calls(), 1);
        let seen = server.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.method, "GET");
        assert_eq!(seen.path, "/userinfo");
        assert_eq!(seen.header("authorization"), Some("Bearer tok"));
    }

    #[tokio::test]
    async fn an_answer_about_someone_else_is_discarded() {
        let server = serve(Duration::ZERO, |_| {
            (
                200,
                "application/json",
                json!({ "sub": "u-2", "email": "b@x" }).to_string(),
            )
        })
        .await;
        let userinfo = config(&server.url).load().unwrap();
        let fetched = listened(userinfo.fetch("tok", &principal("u-1"))).await;
        assert_eq!(fetched, Ok(None));
        // Discarded, not failed: even when required.
        let mut required = config(&server.url);
        required.required = true;
        let fetched = listened(required.load().unwrap().fetch("tok", &principal("u-1"))).await;
        assert_eq!(fetched, Ok(None));
    }

    #[tokio::test]
    async fn a_failure_is_absent_unless_required() {
        let server = serve(Duration::ZERO, |_| (500, "text/plain", "boom".into())).await;
        let optional = config(&server.url).load().unwrap();
        assert_eq!(
            listened(optional.fetch("tok", &principal("u-1"))).await,
            Ok(None)
        );
        let mut required = config(&server.url);
        required.required = true;
        required.failure_ttl = Duration::from_secs(7);
        let error = listened(required.load().unwrap().fetch("tok", &principal("u-1")))
            .await
            .unwrap_err();
        assert!(error.is_unavailable());
        assert_eq!(error.retry_after(), Some(Duration::from_secs(7)));
        assert!(!error.reason().contains("tok"));
    }
}
