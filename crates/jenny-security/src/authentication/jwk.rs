//! A cache of an identity provider's JSON web keys, so verifying a token does not cost a
//! network round trip.
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use serde::Deserialize;
use thiserror::Error;
use tracing::{debug, info, warn};

use super::policy::{KeyPolicy, Refusal};

static HTTP_CLIENT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
static HTTP_CLIENT_USER_AGENT: &str =
    concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// How long after a failed fetch the next one may be attempted.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// How often a token with an unknown key id may trigger a fetch, unless configured
/// otherwise. The key id is chosen by whoever sent the token, so without a limit every
/// forged token would cost a request to the provider.
pub const DEFAULT_UNKNOWN_KEY_REFETCH: Duration = Duration::from_secs(10);

/// Error type for JWK related results
#[derive(Debug, Error)]
pub enum JwkError {
    #[error("Failure while interacting with auth provider: {0}")]
    ProviderError(String),
    #[error("Signing key not found in JWKS")]
    JwksLookupError(),
    #[error("Could not process JWK: {0}")]
    JwkFormatError(String),
    #[error("Failure while processing token: {0}")]
    JwtError(#[from] jsonwebtoken::errors::Error),
}

/// The keys as last fetched, and when.
#[derive(Clone, Debug, Default)]
struct Snapshot {
    keys: JwkSet,
    fetched_at: Option<Instant>,
    attempted_at: Option<Instant>,
}

/// An identity provider's key set, fetched on first use and refreshed when it is older
/// than its time-to-live or a token names a key it does not hold.
///
/// Lookups never wait for each other. One task refreshes at a time, and while it does,
/// or when a refresh fails, the others keep verifying against the keys already held: a
/// provider outage does not take authentication down with it until the provider has
/// rotated its keys. Only the very first fetch, when there is nothing to fall back on,
/// is waited for.
///
/// Every key set is filtered through a [`KeyPolicy`] as it is loaded: a key the policy
/// refuses (an `oct` key, an RSA modulus under 2048 bits, a curve outside it, a key
/// that does not even parse) is dropped with a warning naming its `kid` and the reason,
/// and the rest of the set stays usable. A lookup never returns a refused key.
///
/// ```
/// use jenny_security::authentication::jwk::JwksCache;
///
/// let jwks_cache = JwksCache::new("https://www.googleapis.com/oauth2/v3/certs", 3600);
/// ```
#[derive(Debug)]
pub struct JwksCache {
    jwks_url: String,
    ttl: Duration,
    unknown_key_refetch: Duration,
    policy: KeyPolicy,
    client: reqwest::Client,
    state: ArcSwap<Snapshot>,
    refreshing: tokio::sync::Mutex<()>,
}

impl JwksCache {
    /// Create new cache with the url of the jwks server and the cache entries time to live
    /// in seconds.
    pub fn new(jwks_url: &str, ttl: u64) -> Self {
        Self {
            jwks_url: jwks_url.to_owned(),
            ttl: Duration::from_secs(ttl),
            unknown_key_refetch: DEFAULT_UNKNOWN_KEY_REFETCH,
            policy: KeyPolicy::default(),
            client: reqwest::Client::new(),
            state: ArcSwap::from_pointee(Snapshot::default()),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    /// How long after any fetch a token naming an unknown key may trigger another one.
    pub fn with_unknown_key_refetch(mut self, interval: Duration) -> Self {
        self.unknown_key_refetch = interval;
        self
    }

    /// The key policy loaded key sets are filtered through, instead of the default one.
    pub fn with_policy(mut self, policy: KeyPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The key policy loaded key sets are filtered through.
    pub fn policy(&self) -> &KeyPolicy {
        &self.policy
    }

    /// The key with `kid`, fetching or refreshing the key set first when needed.
    pub async fn read_jwk(&self, kid: &str) -> Result<Jwk, JwkError> {
        let seen = self.state.load_full();
        // After a failed fetch, the next one waits a moment rather than every request
        // trying again.
        let backoff = if seen.attempted_at != seen.fetched_at {
            RETRY_AFTER_FAILURE
        } else {
            Duration::ZERO
        };
        match seen.fetched_at {
            None => {
                info!(url = %self.jwks_url, "loading the initial JWKS");
                self.refresh(&seen, true, backoff).await?;
                if self.state.load().fetched_at.is_none() {
                    return Err(JwkError::ProviderError(
                        "the key set could not be loaded yet".to_string(),
                    ));
                }
            }
            Some(fetched_at) if fetched_at.elapsed() >= self.ttl => {
                if let Err(e) = self.refresh(&seen, false, backoff).await {
                    warn!("could not refresh the JWKS, verifying against the cached keys: {e}");
                }
            }
            Some(_) => {}
        }

        if let Some(jwk) = self.find(kid) {
            return Ok(jwk);
        }

        // The provider may have rotated its keys since the last fetch.
        let seen = self.state.load_full();
        if let Err(e) = self.refresh(&seen, true, self.unknown_key_refetch).await {
            warn!("could not refresh the JWKS for an unknown key id: {e}");
        }
        self.find(kid).ok_or(JwkError::JwksLookupError())
    }

    fn find(&self, kid: &str) -> Option<Jwk> {
        self.state.load().keys.find(kid).cloned()
    }

    /// Fetch the key set, unless another task attempted a fetch since `seen` was taken
    /// or the last attempt is less than `min_gap` ago. With `wait` false, a fetch that is
    /// already underway is not waited for.
    async fn refresh(
        &self,
        seen: &Snapshot,
        wait: bool,
        min_gap: Duration,
    ) -> Result<(), JwkError> {
        let _guard = if wait {
            self.refreshing.lock().await
        } else {
            match self.refreshing.try_lock() {
                Ok(guard) => guard,
                Err(_) => return Ok(()),
            }
        };

        let current = self.state.load_full();
        if current.attempted_at != seen.attempted_at
            || current
                .attempted_at
                .is_some_and(|at| at.elapsed() < min_gap)
        {
            return Ok(());
        }

        let attempted_at = Instant::now();
        let fetched = Self::load_jwks_with(&self.client, &self.jwks_url, &self.policy).await;
        let next = match &fetched {
            Ok(keys) => Snapshot {
                keys: keys.clone(),
                fetched_at: Some(attempted_at),
                attempted_at: Some(attempted_at),
            },
            Err(_) => Snapshot {
                attempted_at: Some(attempted_at),
                ..(*current).clone()
            },
        };
        self.state.store(Arc::new(next));
        fetched.map(|_| ())
    }

    /// Fetch a key set from the identity provider, keeping only the keys the default
    /// [`KeyPolicy`] accepts.
    pub async fn load_jwks(jwks_url: &str) -> Result<JwkSet, JwkError> {
        Self::load_jwks_with(&reqwest::Client::new(), jwks_url, &KeyPolicy::default()).await
    }

    async fn load_jwks_with(
        client: &reqwest::Client,
        jwks_url: &str,
        policy: &KeyPolicy,
    ) -> Result<JwkSet, JwkError> {
        let fetched = client
            .get(jwks_url)
            .header(
                reqwest::header::USER_AGENT,
                reqwest::header::HeaderValue::from_static(HTTP_CLIENT_USER_AGENT),
            )
            .timeout(HTTP_CLIENT_RESPONSE_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| JwkError::ProviderError(e.to_string()))?
            .json::<RawKeySet>()
            .await
            .map_err(|e| JwkError::ProviderError(e.to_string()))?;
        Ok(filter(fetched, policy))
    }
}

/// A key set as served, each key still unparsed, so one that `jsonwebtoken` cannot read
/// is dropped on its own rather than failing the whole set.
#[derive(Deserialize)]
struct RawKeySet {
    keys: Vec<serde_json::Value>,
}

/// The keys of `set` that parse and that `policy` accepts. Each other key is dropped
/// with one warning naming its `kid`, its declared `alg` and the reason; an encryption
/// key, which belongs in a key set but not in verifying, only at debug level.
fn filter(set: RawKeySet, policy: &KeyPolicy) -> JwkSet {
    let keys = set
        .keys
        .into_iter()
        .filter_map(|raw| {
            let field = |name: &str| {
                raw.get(name)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<none>")
                    .to_string()
            };
            let (kid, alg) = (field("kid"), field("alg"));
            let jwk = match serde_json::from_value::<Jwk>(raw) {
                Ok(jwk) => jwk,
                Err(e) => {
                    let reason = format!("the key does not parse: {e}");
                    warn!(kid, alg, reason, "dropping a key from the JWKS");
                    return None;
                }
            };
            match policy.check_key(&jwk) {
                Ok(_) => Some(jwk),
                Err(Refusal::NotForSigning) => {
                    debug!(kid, alg, "skipping an encryption key in the JWKS");
                    None
                }
                Err(refusal) => {
                    let reason = refusal.to_string();
                    warn!(kid, alg, reason, "dropping a key from the JWKS");
                    None
                }
            }
        })
        .collect();
    JwkSet { keys }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// What `f` logs at debug and above, without ANSI colours.
    fn logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // Another test may have registered the same callsites while no subscriber was
        // listening; without a rebuild they could stay disabled here.
        let out = tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        (out, text)
    }

    #[test]
    fn refused_and_unreadable_keys_are_dropped_and_the_rest_kept() {
        let good: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/data/jwk_rsa.json")).unwrap();
        let set: RawKeySet = serde_json::from_value(json!({ "keys": [
            { "kty": "oct", "kid": "shared", "k": "c2VjcmV0" },
            good,
            { "kty": "EC", "kid": "k1", "crv": "secp256k1", "x": "AA", "y": "AA" },
            { "kty": "RSA", "kid": "broken", "n": 7, "e": "AQAB" },
            "not even an object",
            // Keycloak publishes one beside its signing keys.
            { "kty": "RSA", "kid": "enc01", "use": "enc", "alg": "RSA-OAEP",
              "n": good["n"], "e": "AQAB" },
            { "kty": "RSA", "kid": "enc-declared-hs", "alg": "HS256", "n": good["n"], "e": "AQAB" },
        ]}))
        .unwrap();

        let (kept, logged) = logs(|| filter(set, &KeyPolicy::default()));
        let warnings: Vec<_> = logged.lines().filter(|l| l.contains("WARN")).collect();
        assert_eq!(warnings.len(), 5, "one warning per dropped key:\n{logged}");
        for (kid, reason) in [
            ("shared", "symmetric"),
            ("k1", "secp256k1"),
            ("broken", "malformed key"),
            ("<none>", "does not parse"),
            ("enc-declared-hs", "HS256"),
        ] {
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains(&format!("kid=\"{kid}\"")) && w.contains(reason)),
                "no warning for {kid} ({reason}):\n{logged}"
            );
        }
        assert!(
            !warnings.iter().any(|w| w.contains("enc01")),
            "an encryption key is not worth a warning:\n{logged}"
        );
        assert!(logged.contains("skipping an encryption key"), "{logged}");
        let kids: Vec<_> = kept
            .keys
            .iter()
            .map(|k| k.common.key_id.as_deref().unwrap())
            .collect();
        assert_eq!(kids, ["rsa01"]);
    }

    #[test]
    fn a_raised_floor_drops_shorter_rsa_keys() {
        let good: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/data/jwk_rsa.json")).unwrap();
        let set: RawKeySet = serde_json::from_value(json!({ "keys": [good] })).unwrap();
        let policy = KeyPolicy::default().with_min_rsa_bits(3072).unwrap();
        // Under a listening subscriber too, so it cannot leave the warning's callsite
        // disabled for the test above.
        let (kept, logged) = logs(|| filter(set, &policy));
        assert!(kept.keys.is_empty());
        assert!(logged.contains("3072 bits"), "{logged}");
    }
}
