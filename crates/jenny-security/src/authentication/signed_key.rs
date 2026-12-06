//! Signed API keys: keys the service mints, and verifies with no lookup (ADR-023).
//!
//! A hashed API key needs its store on every request, so authentication is only as
//! available as that store. A signed key carries its own proof: it verifies against a
//! public key held in memory, with no I/O at all.
//!
//! ### The format
//!
//! A signed key is a compact JWS. Its header names the signing key and the type:
//!
//! ```json
//! { "alg": "EdDSA", "kid": "2026-11", "typ": "jenny-key+jwt" }
//! ```
//!
//! and its claims are:
//!
//! | Claim | |
//! |---|---|
//! | `jti` | the key's own id: what logs name and a revocation list lists |
//! | `sub` | its owner, the [`Principal`]'s id |
//! | `iss` | the service that minted it, its `service_name` |
//! | `iat`, `exp` | when it was issued, and when it expires (required; `exp - iat` ≤ [`max_ttl`](SignedKeys::max_ttl)) |
//! | `nbf` | optional; honoured when present |
//! | `scopes` | optional: the ids of the `Scope` entities it is good for |
//! | `actions` | optional: the action names it is good for |
//! | `attrs` | the owner's [`Principal`] attributes when it was minted, and its claimed values apart, as the object `attrs.claimed` |
//! | `resolved` | `true` when `attrs` is a caller's principal as the identity schema resolved it ([`SignedKeys::mint_for`] for a caller [marked resolved](CredentialDescriptor::has_resolved_attributes)); absent for raw values, such as an operator's |
//!
//! Verifying restores `attrs.claimed` as the principal's
//! [claimed values](Principal::claimed), never as attributes, so minting never turns
//! what the user said about themselves into a trusted value (ADR-024). What the
//! snapshot stands for, attribute by attribute, is the identity schema's
//! [`on_api_key`](crate::identity#api-keys).
//!
//! `exp` and `nbf` are checked with [`LEEWAY_SECONDS`] (a minute) of clock skew.
//!
//! It travels as `Authorization: ApiKey <jws>`, like a hashed key, and never as a
//! bearer token: the JWT verifier refuses anything with this `typ`, since as a JWT it
//! would lose its scopes. An `ApiKey` whose
//! header has the type `jenny-key+jwt` is verified here; anything else goes to the
//! hashed-key store. One that looks signed and does not verify is refused, and never
//! tried as a hashed key.
//!
//! ### Scopes and actions
//!
//! A key with `scopes` or `actions` can do what its owner can, and no more than those
//! allow: [`CedarAuthorizer`](crate::CedarAuthorizer) forbids any request whose
//! resource is in none of the scopes, or whose action is none of the actions, whatever
//! the service's own policies permit.
//!
//! ### Signing keys, and rotating them
//!
//! Signing keys come from configuration only, a PEM each (a mounted secret), and are
//! never generated, because two replicas would generate different ones. Exactly one of
//! them signs; every one of them verifies. Each passes the
//! [`KeyPolicy`]: Ed25519 (the recommended default), P-256,
//! P-384, or RSA of at least 2048 bits.
//!
//! ```yaml
//! security:
//!   signed_keys:
//!     max_ttl: 30d                  # the longest a key may live; the default
//!     keys:
//!       - kid: "2026-11"
//!         path: /etc/jenny-keys/2026-11.pem
//!       - kid: "2026-08"
//!         path: /etc/jenny-keys/2026-08.pem
//!         verify_only: true
//! ```
//!
//! Rotation takes four deployments, each safe on its own:
//!
//! 1. **Add** the new key as `verify_only`, so every replica accepts what it will sign.
//! 2. **Switch**: make the new key the signer and the old one `verify_only`.
//! 3. **Wait** until the last key the old one signed has expired: at most `max_ttl`
//!    after the switch.
//! 4. **Remove** the old key.
//!
//! ### Revocation
//!
//! Without a store, revocation is expiry plus retiring a `kid`: a signed key is good
//! until it expires, so keep expiries short, and removing a `kid` revokes every key it
//! signed at once, as an unknown `kid` is refused.
//!
//! With `revocation` configured (a [`Store`](jenny_core::port::Store) in Postgres, NATS
//! or memory), single keys are revoked by their `jti` too: a
//! [`RevocationList`] refreshed on an interval, checked
//! with no I/O, failing closed once it is too stale. See [`revocation`](super::revocation).
//!
//! ```
//! use std::time::Duration;
//! use jenny_security::authentication::signed_key::{MintRequest, SignedKeys};
//!
//! let pem = include_bytes!("../../../../docs/data/test-keys/ed25519.pem");
//! let keys = SignedKeys::builder("my-notes").signing_key("2026-11", pem)?.build()?;
//!
//! let minted = keys.mint(
//!     &MintRequest::new("u-1", Duration::from_secs(3600)).with_scopes(["project-1"]),
//! )?;
//! let principal = keys.verify(minted.key())?.into_principal();
//! assert_eq!(principal.id(), "u-1");
//! assert_eq!(principal.credential().unwrap().scopes(), Some(&["project-1".to_string()][..]));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use jenny_core::domain::{CredentialDescriptor, CredentialKind, Principal, PrincipalKind};

use super::FailureReason;
use super::policy::{KeyFamily, KeyPolicy, MIN_RSA_BITS, PolicyError, Refusal};
use super::revocation::{RevocationConfig, RevocationConfigError, RevocationList};

/// The `typ` header of a signed key, which tells it apart from any other token.
pub const KEY_TYPE: &str = "jenny-key+jwt";

/// The clock skew `exp` and `nbf` are checked with, in seconds.
pub const LEEWAY_SECONDS: u64 = 60;

/// The `attrs` member that keeps the owner's claimed values apart from its attributes.
const CLAIMED: &str = "claimed";

/// The longest a key may live unless `max_ttl` says otherwise: 30 days.
pub const DEFAULT_MAX_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// One signing key in `security.signed_keys.keys`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SigningKeyConfig {
    /// The key id, written into every key it signs.
    pub kid: String,
    /// A PEM file: a PKCS#8 private key (Ed25519, P-256, P-384, RSA) or a PKCS#1 RSA
    /// one. A `verify_only` key may be a public key instead.
    pub path: PathBuf,
    /// Verify with it, never sign. Default: false. Exactly one key signs.
    #[serde(default)]
    pub verify_only: bool,
    /// The algorithm to sign and verify with. Default: `EdDSA`, `ES256` or `ES384` by
    /// the key's curve, `PS256` for RSA. It must fit the key.
    #[serde(default)]
    pub algorithm: Option<String>,
}

/// The `security.signed_keys` section: the signing keys and the longest a key may live.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SignedKeysConfig {
    /// Every key that verifies; exactly one without `verify_only` signs.
    #[serde(default)]
    pub keys: Vec<SigningKeyConfig>,
    /// The longest `exp - iat` a key may have, minted or verified: `30d`, `12h`, `90m`
    /// or seconds. Default: 30 days ([`DEFAULT_MAX_TTL`]).
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub max_ttl: Option<Duration>,
    /// The shortest RSA modulus a signing key may have, in bits. Default: 2048.
    #[serde(default)]
    pub min_rsa_bits: Option<u32>,
    /// A revocation list of `jti`s in a store, refreshed on an interval. Unset, keys are
    /// revoked by expiry and by retiring their `kid` only. See
    /// [`revocation`](super::revocation).
    #[serde(default)]
    pub revocation: Option<RevocationConfig>,
}

impl SignedKeysConfig {
    /// Read every PEM and check it, for keys whose issuer is `issuer`, the service's
    /// name. A key that is missing, unreadable or outside the key policy fails, naming
    /// its `kid`.
    ///
    /// With `revocation` set, the keys carry an empty [`RevocationList`] that has not
    /// been loaded: under `on_stale: closed` every key is refused until someone keeps it
    /// fresh ([`RevocationList::keep_fresh`]), as `jenny-server` does.
    pub fn load(&self, issuer: impl Into<String>) -> Result<SignedKeys, SignedKeyError> {
        let policy = KeyPolicy::default()
            .with_min_rsa_bits(self.min_rsa_bits.unwrap_or(MIN_RSA_BITS))
            .map_err(SignedKeyError::Policy)?;
        let mut builder = SignedKeys::builder(issuer)
            .with_policy(policy)
            .with_max_ttl(self.max_ttl.unwrap_or(DEFAULT_MAX_TTL));
        for key in &self.keys {
            let pem = std::fs::read(&key.path).map_err(|source| SignedKeyError::Read {
                kid: key.kid.clone(),
                path: key.path.clone(),
                source,
            })?;
            let algorithm = key
                .algorithm
                .as_deref()
                .map(|name| {
                    Algorithm::from_str(name).map_err(|_| SignedKeyError::Algorithm {
                        kid: key.kid.clone(),
                        name: name.to_string(),
                    })
                })
                .transpose()?;
            builder = builder.key(&key.kid, &pem, key.verify_only, algorithm)?;
        }
        if let Some(revocation) = &self.revocation {
            let settings = revocation.settings().map_err(SignedKeyError::Revocation)?;
            builder = builder.with_revocations(Arc::new(RevocationList::new(settings)));
        }
        builder.build()
    }
}

/// Why the signing keys could not be loaded. Each names the `kid` at fault.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SignedKeyError {
    #[error("signing key `{kid}`: could not read {}: {source}", path.display())]
    Read {
        kid: String,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "signing key `{kid}`: not a PEM key jenny can use (a PKCS#8 Ed25519, P-256, P-384 or \
         RSA key, or a PKCS#1 RSA key)"
    )]
    InvalidPem { kid: String },
    #[error("signing key `{kid}` is a public key, which cannot sign: mark it `verify_only`")]
    PublicOnly { kid: String },
    #[error("signing key `{kid}`: `{name}` is not an algorithm name")]
    Algorithm { kid: String, name: String },
    #[error("signing key `{kid}` is refused by the key policy: {refusal}")]
    Refused { kid: String, refusal: Refusal },
    #[error("signing key `{0}` is listed twice")]
    Duplicate(String),
    #[error(
        "exactly one signing key must sign (not `verify_only`), but {0} do: mark the others \
         `verify_only`"
    )]
    Signers(usize),
    #[error("`max_ttl` must be longer than zero")]
    MaxTtl,
    #[error("{0}")]
    Policy(PolicyError),
    #[error("`revocation`: {0}")]
    Revocation(RevocationConfigError),
}

/// A key that verifies: its public half, as published.
#[derive(Clone)]
struct Verifier {
    jwk: Jwk,
    decoding: DecodingKey,
    algorithm: Algorithm,
}

#[derive(Clone)]
struct Signer {
    kid: String,
    encoding: EncodingKey,
    algorithm: Algorithm,
}

/// The service's signing keys: what mints signed keys and verifies them.
///
/// Built from configuration ([`SignedKeysConfig::load`]) or with
/// [`builder`](Self::builder). Cheap to share behind an `Arc`.
#[derive(Clone)]
pub struct SignedKeys {
    issuer: String,
    max_ttl: Duration,
    policy: KeyPolicy,
    signer: Signer,
    verifiers: HashMap<String, Verifier>,
    revocations: Option<Arc<RevocationList>>,
}

impl fmt::Debug for SignedKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut kids: Vec<&String> = self.verifiers.keys().collect();
        kids.sort();
        f.debug_struct("SignedKeys")
            .field("issuer", &self.issuer)
            .field("max_ttl", &self.max_ttl)
            .field("signing", &self.signer.kid)
            .field("verifying", &kids)
            .field("revocations", &self.revocations.is_some())
            .finish_non_exhaustive()
    }
}

/// Assembles [`SignedKeys`] from PEMs.
pub struct SignedKeysBuilder {
    issuer: String,
    max_ttl: Duration,
    policy: KeyPolicy,
    signers: Vec<Signer>,
    verifiers: HashMap<String, Verifier>,
    revocations: Option<Arc<RevocationList>>,
}

impl SignedKeys {
    /// Start with no keys, for keys whose issuer (`iss`) is `issuer`.
    pub fn builder(issuer: impl Into<String>) -> SignedKeysBuilder {
        SignedKeysBuilder {
            issuer: issuer.into(),
            max_ttl: DEFAULT_MAX_TTL,
            policy: KeyPolicy::default(),
            signers: Vec::new(),
            verifiers: HashMap::new(),
            revocations: None,
        }
    }

    /// The revocation list every [`verify`](Self::verify) checks, if one is configured.
    pub fn revocations(&self) -> Option<&Arc<RevocationList>> {
        self.revocations.as_ref()
    }

    /// Who mints these keys: the `iss` every key carries and verification requires.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The longest a key may live.
    pub fn max_ttl(&self) -> Duration {
        self.max_ttl
    }

    /// The `kid` that signs.
    pub fn signing_kid(&self) -> &str {
        &self.signer.kid
    }

    /// The public half of every key that verifies, with its `kid`, `alg` and `use:
    /// sig`: what other services verify this one's keys with. No private material.
    pub fn jwks(&self) -> JwkSet {
        let mut keys: Vec<Jwk> = self.verifiers.values().map(|v| v.jwk.clone()).collect();
        keys.sort_by(|a, b| a.common.key_id.cmp(&b.common.key_id));
        JwkSet { keys }
    }

    /// Mint a key. Fails when the request's lifetime is zero or longer than
    /// [`max_ttl`](Self::max_ttl), or names no owner.
    pub fn mint(&self, request: &MintRequest) -> Result<MintedKey, MintError> {
        if request.owner.trim().is_empty() {
            return Err(MintError::NoOwner);
        }
        if request.expires_in.is_zero() {
            return Err(MintError::NoLifetime);
        }
        if request.expires_in > self.max_ttl {
            return Err(MintError::TooLong {
                requested: request.expires_in,
                max: self.max_ttl,
            });
        }
        let issued_at = now();
        let claims = SignedKeyClaims {
            jti: uuid::Uuid::new_v4().to_string(),
            sub: request.owner.clone(),
            iss: self.issuer.clone(),
            iat: issued_at,
            exp: issued_at + request.expires_in.as_secs().max(1),
            nbf: None,
            scopes: request.scopes.clone(),
            actions: request.actions.clone(),
            attrs: request.attributes.clone(),
            resolved: request.resolved,
        };
        let mut header = Header::new(self.signer.algorithm);
        header.typ = Some(KEY_TYPE.to_string());
        header.kid = Some(self.signer.kid.clone());
        let key = jsonwebtoken::encode(&header, &claims, &self.signer.encoding)
            .map_err(MintError::Sign)?;
        Ok(MintedKey {
            key,
            id: claims.jti,
            issued_at: claims.iat,
            expires_at: claims.exp,
        })
    }

    /// The use case behind the mint endpoint: a key owned by `caller`, carrying its
    /// attributes as they are now, and its claimed values apart from them
    /// (`attrs.claimed`). A caller's attribute named `claimed` is not copied: the name
    /// is the claimed values'.
    ///
    /// Refused for a caller that authenticated with a signed key, so a leaked key cannot
    /// multiply itself (ADR-023, Decisions 3), for any caller whose credential is
    /// restricted to scopes or actions, which a new key could escape, for the
    /// service's own system principals, which a key would turn into a user of the same
    /// id, and for the same reason for a machine certificate
    /// ([`PrincipalKind::Certificate`]), which Cedar sees as a `Certificate`, never a
    /// `User`. A user who authenticated with a certificate a listed CA issued mints like
    /// any user (ADR-023 Decisions 6): the key is theirs.
    pub fn mint_for(
        &self,
        caller: &Principal,
        scopes: Option<Vec<String>>,
        actions: Option<Vec<String>>,
        expires_in: Duration,
    ) -> Result<MintedKey, MintError> {
        if caller.kind() == PrincipalKind::System {
            return Err(MintError::SystemCaller);
        }
        if caller.credential().is_some_and(|credential| {
            credential.kind() == CredentialKind::SignedKey || credential.is_restricted()
        }) {
            return Err(MintError::SignedKeyCaller);
        }
        if caller.kind() == PrincipalKind::Certificate {
            return Err(MintError::CertificateCaller);
        }
        let mut attributes: Map<String, Value> = caller
            .attributes()
            .iter()
            .filter(|(name, _)| name.as_str() != CLAIMED)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        if !caller.claimed().is_empty() {
            let claimed = caller.claimed().clone().into_iter().collect();
            attributes.insert(CLAIMED.to_string(), Value::Object(claimed));
        }
        let mut request = MintRequest::new(caller.id(), expires_in).with_attributes(attributes);
        // Only a caller the identity schema resolved has resolved attributes to snapshot;
        // anyone else's are raw claims, and stay subject to the sources' `if`s.
        if caller
            .credential()
            .is_some_and(CredentialDescriptor::has_resolved_attributes)
        {
            request = request.with_resolved_attributes();
        }
        request.scopes = scopes;
        request.actions = actions;
        self.mint(&request)
    }

    /// Verify a signed key: its signature under a known `kid`, its algorithm against
    /// the key policy, `typ`, `iss`, `exp`, `nbf` if present, `exp - iat` against
    /// [`max_ttl`](Self::max_ttl), and its `jti` against the
    /// [revocation list](Self::revocations) when there is one. No I/O.
    pub fn verify(&self, key: &str) -> Result<SignedKeyClaims, VerifyError> {
        let claims = self.verify_ignoring_revocation(key)?;
        if let Some(list) = &self.revocations {
            list.admit(&claims.jti)
                .map_err(|refused| VerifyError::new(refused.reason(), refused.to_string()))?;
        }
        Ok(claims)
    }

    /// [`verify`](Self::verify) without the revocation list: whether this service
    /// signed the key and it has not expired. What revoking a key presented in full
    /// checks, so a caller authenticated otherwise than with a signed key can revoke it
    /// while the list is stale.
    pub fn verify_ignoring_revocation(&self, key: &str) -> Result<SignedKeyClaims, VerifyError> {
        if !is_signed_key(key) {
            return Err(VerifyError::new(
                FailureReason::Malformed,
                "not a signed key (its `typ` is not `jenny-key+jwt`)",
            ));
        }
        let header = jsonwebtoken::decode_header(key)
            .map_err(|e| VerifyError::new(FailureReason::Malformed, e.to_string()))?;
        let kid = header.kid.unwrap_or_default();
        let Some(verifier) = self.verifiers.get(&kid) else {
            return Err(VerifyError::new(
                FailureReason::UnknownKey,
                format!("unknown signing key `{kid}`"),
            ));
        };
        if header.alg != verifier.algorithm {
            return Err(VerifyError::new(
                FailureReason::Other,
                format!(
                    "signed key refused: algorithm `{:?}` is not `{:?}`, which signing key `{kid}` uses",
                    header.alg, verifier.algorithm
                ),
            ));
        }
        self.policy
            .check_algorithm(&verifier.jwk, header.alg)
            .map_err(|refusal| {
                VerifyError::new(
                    FailureReason::Other,
                    format!("signed key refused: {refusal}"),
                )
            })?;

        let mut validation = Validation::new(header.alg);
        validation.validate_aud = false;
        validation.validate_nbf = true;
        validation.leeway = LEEWAY_SECONDS;
        validation.set_issuer(&[&self.issuer]);
        validation.set_required_spec_claims(&["exp", "iat", "iss", "sub", "jti"]);
        let claims = jsonwebtoken::decode::<SignedKeyClaims>(key, &verifier.decoding, &validation)
            .map_err(|e| {
                let reason = FailureReason::of_token_error(&anyhow::Error::from(e.clone()));
                VerifyError::new(reason, format!("signed key refused: {e}"))
            })?
            .claims;
        if claims.jti.is_empty() || claims.sub.is_empty() {
            return Err(VerifyError::new(
                FailureReason::Malformed,
                "signed key refused: `jti` and `sub` must not be empty",
            ));
        }
        if claims.exp.saturating_sub(claims.iat) > self.max_ttl.as_secs() {
            return Err(VerifyError::new(
                FailureReason::Other,
                "signed key refused: it lives longer than `max_ttl` allows",
            ));
        }
        Ok(claims)
    }
}

impl SignedKeysBuilder {
    /// Check keys against `policy` rather than the default one.
    pub fn with_policy(mut self, policy: KeyPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The longest a key may live. Default: [`DEFAULT_MAX_TTL`].
    pub fn with_max_ttl(mut self, max_ttl: Duration) -> Self {
        self.max_ttl = max_ttl;
        self
    }

    /// Refuse keys whose `jti` is on `list` (ADR-023). Whoever holds the list keeps it
    /// fresh, with [`RevocationList::keep_fresh`].
    pub fn with_revocations(mut self, list: Arc<RevocationList>) -> Self {
        self.revocations = Some(list);
        self
    }

    /// The key that signs, from a PEM private key, with its family's default
    /// algorithm.
    pub fn signing_key(self, kid: &str, pem: &[u8]) -> Result<Self, SignedKeyError> {
        self.key(kid, pem, false, None)
    }

    /// A key that only verifies: a PEM private or public key.
    pub fn verifying_key(self, kid: &str, pem: &[u8]) -> Result<Self, SignedKeyError> {
        self.key(kid, pem, true, None)
    }

    /// A key from a PEM, signing unless `verify_only`, with `algorithm` or its
    /// family's default. It must pass the key policy.
    pub fn key(
        mut self,
        kid: &str,
        pem: &[u8],
        verify_only: bool,
        algorithm: Option<Algorithm>,
    ) -> Result<Self, SignedKeyError> {
        if self.verifiers.contains_key(kid) {
            return Err(SignedKeyError::Duplicate(kid.to_string()));
        }
        let refused = |refusal| SignedKeyError::Refused {
            kid: kid.to_string(),
            refusal,
        };
        let (encoding, mut jwk) = public_half(kid, pem)?;
        let family = self.policy.check_key(&jwk).map_err(refused)?;
        let algorithm = algorithm.unwrap_or(default_algorithm(family));
        jwk.common.key_id = Some(kid.to_string());
        jwk.common.public_key_use = Some(PublicKeyUse::Signature);
        jwk.common.key_algorithm = Some(
            serde_json::from_value(Value::String(format!("{algorithm:?}")))
                .expect("every signing algorithm is a key algorithm"),
        );
        self.policy
            .check_algorithm(&jwk, algorithm)
            .map_err(refused)?;
        let decoding = DecodingKey::from_jwk(&jwk).map_err(|_| SignedKeyError::InvalidPem {
            kid: kid.to_string(),
        })?;
        if !verify_only {
            let Some(encoding) = encoding else {
                return Err(SignedKeyError::PublicOnly {
                    kid: kid.to_string(),
                });
            };
            self.signers.push(Signer {
                kid: kid.to_string(),
                encoding,
                algorithm,
            });
        }
        self.verifiers.insert(
            kid.to_string(),
            Verifier {
                jwk,
                decoding,
                algorithm,
            },
        );
        Ok(self)
    }

    /// Fails unless exactly one key signs, and `max_ttl` is longer than zero.
    pub fn build(mut self) -> Result<SignedKeys, SignedKeyError> {
        if self.max_ttl.is_zero() {
            return Err(SignedKeyError::MaxTtl);
        }
        if self.signers.len() != 1 {
            return Err(SignedKeyError::Signers(self.signers.len()));
        }
        Ok(SignedKeys {
            issuer: self.issuer,
            max_ttl: self.max_ttl,
            policy: self.policy,
            signer: self.signers.remove(0),
            verifiers: self.verifiers,
            revocations: self.revocations,
        })
    }
}

/// The private key, when the PEM holds one, and the public half as a JWK.
fn public_half(kid: &str, pem: &[u8]) -> Result<(Option<EncodingKey>, Jwk), SignedKeyError> {
    let invalid = || SignedKeyError::InvalidPem {
        kid: kid.to_string(),
    };
    let private = [
        EncodingKey::from_ed_pem(pem).map(|key| (key, &[Algorithm::EdDSA][..])),
        EncodingKey::from_ec_pem(pem).map(|key| (key, &[Algorithm::ES256, Algorithm::ES384][..])),
        EncodingKey::from_rsa_pem(pem).map(|key| (key, &[Algorithm::PS256][..])),
    ];
    for (key, algorithms) in private.into_iter().flatten() {
        // The algorithm only picks the curve to read an EC key on.
        if let Some(jwk) = algorithms
            .iter()
            .find_map(|alg| Jwk::from_encoding_key(&key, *alg).ok())
        {
            return Ok((Some(key), jwk));
        }
    }
    let public = [
        DecodingKey::from_ed_pem(pem),
        DecodingKey::from_ec_pem(pem),
        DecodingKey::from_rsa_pem(pem),
    ];
    public
        .into_iter()
        .flatten()
        .find_map(|key| Jwk::from_decoding_key(&key, None).ok())
        .map(|jwk| (None, jwk))
        .ok_or_else(invalid)
}

fn default_algorithm(family: KeyFamily) -> Algorithm {
    match family {
        KeyFamily::Ed25519 => Algorithm::EdDSA,
        KeyFamily::P256 => Algorithm::ES256,
        KeyFamily::P384 => Algorithm::ES384,
        KeyFamily::Rsa { .. } => Algorithm::PS256,
    }
}

/// Whether `key` is shaped like a signed key: a compact JWS whose header's `typ` is
/// [`KEY_TYPE`]. Says nothing about whether it verifies.
///
/// Reads the header without parsing its `alg`, so a key that names an algorithm
/// nobody knows (`none`) still counts as signed, and is refused rather than looked up
/// as a hashed key.
pub fn is_signed_key(key: &str) -> bool {
    let mut segments = key.split('.');
    let (Some(header), Some(_), Some(_), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    super::policy::base64url(header)
        .and_then(|json| serde_json::from_slice::<Value>(&json).ok())
        .and_then(|header| header.get("typ")?.as_str().map(str::to_owned))
        .is_some_and(|typ| typ.eq_ignore_ascii_case(KEY_TYPE))
}

/// The claims of a signed key. See the [module documentation](self).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SignedKeyClaims {
    pub jti: String,
    pub sub: String,
    pub iss: String,
    pub iat: u64,
    pub exp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nbf: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    #[serde(default)]
    pub attrs: Map<String, Value>,
    /// Whether `attrs` is the owner's principal as the identity schema resolved it when
    /// the key was minted, rather than raw values: what [`SignedKeys::mint_for`] writes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
}

impl SignedKeyClaims {
    /// The owner, with the attributes the key carries and a
    /// [`SignedKey`](CredentialKind::SignedKey) credential: its `jti`, scopes and
    /// actions. An `attrs.claimed` object becomes the principal's
    /// [claimed values](Principal::claimed), never attributes; a `claimed` that is not
    /// an object stays an attribute, as [`Principal`]'s own serde reads it.
    pub fn into_principal(mut self) -> Principal {
        let mut credential = CredentialDescriptor::new(CredentialKind::SignedKey)
            .with_id(self.jti)
            .with_expires_at_unix(self.exp);
        if let Some(scopes) = self.scopes {
            credential = credential.with_scopes(scopes);
        }
        if let Some(actions) = self.actions {
            credential = credential.with_actions(actions);
        }
        if self.resolved {
            credential = credential.with_resolved_attributes();
        }
        let claimed = match self.attrs.remove(CLAIMED) {
            Some(Value::Object(claimed)) => claimed,
            Some(other) => {
                self.attrs.insert(CLAIMED.to_string(), other);
                Map::new()
            }
            None => Map::new(),
        };
        let mut principal = Principal::builder(self.sub).with_attributes(self.attrs);
        for (name, value) in claimed {
            principal = principal.with_claimed(name, value);
        }
        principal.build().with_credential(credential)
    }
}

/// What to mint: for whom, for how long, restricted to what.
#[derive(Clone, Debug, PartialEq)]
pub struct MintRequest {
    owner: String,
    expires_in: Duration,
    scopes: Option<Vec<String>>,
    actions: Option<Vec<String>>,
    attributes: Map<String, Value>,
    resolved: bool,
}

impl MintRequest {
    /// A key for `owner`, expiring `expires_in` from now, unrestricted and without
    /// attributes.
    pub fn new(owner: impl Into<String>, expires_in: Duration) -> Self {
        Self {
            owner: owner.into(),
            expires_in,
            scopes: None,
            actions: None,
            attributes: Map::new(),
            resolved: false,
        }
    }

    /// The attributes are the owner's principal as the identity schema resolved it, so
    /// each stands under its declared name when the key is used (`on_api_key:
    /// snapshot`). [`SignedKeys::mint_for`] sets it for a caller the identity schema
    /// resolved; raw values, such as an operator's `keys mint --attr`, go through the
    /// attribute's sources instead.
    pub fn with_resolved_attributes(mut self) -> Self {
        self.resolved = true;
        self
    }

    /// Good for resources in these `Scope` entities only.
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }

    /// Good for these actions only.
    pub fn with_actions(mut self, actions: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.actions = Some(actions.into_iter().map(Into::into).collect());
        self
    }

    /// The owner's attributes, which the principal of the key will carry.
    pub fn with_attributes(
        mut self,
        attributes: impl IntoIterator<Item = (impl Into<String>, Value)>,
    ) -> Self {
        self.attributes
            .extend(attributes.into_iter().map(|(k, v)| (k.into(), v)));
        self
    }
}

/// A freshly minted key. The only time the key itself is available: it is not stored
/// anywhere. `Debug` shows its id, never the key.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedKey {
    key: String,
    id: String,
    issued_at: u64,
    expires_at: u64,
}

impl MintedKey {
    /// The key, to hand to its holder once.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Its `jti`: what to log.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Seconds since the Unix epoch.
    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }

    /// Seconds since the Unix epoch.
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

impl fmt::Debug for MintedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedKey")
            .field("id", &self.id)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Why a key was not minted.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MintError {
    #[error("a key needs an owner")]
    NoOwner,
    #[error("a key must live longer than zero seconds")]
    NoLifetime,
    #[error(
        "a key may live {}s at most (`max_ttl`), not {}s",
        max.as_secs(),
        requested.as_secs()
    )]
    TooLong { requested: Duration, max: Duration },
    /// The caller authenticated with a signed key, or another restricted credential.
    #[error("a signed key cannot mint keys: authenticate otherwise")]
    SignedKeyCaller,
    #[error("the service's own principals cannot mint keys")]
    SystemCaller,
    #[error("could not sign the key: {0}")]
    Sign(jsonwebtoken::errors::Error),
    /// The caller is a machine certificate: a key would make it a `User`
    /// of the same id, which its own entity type `Certificate` keeps it apart from.
    #[error("a machine client certificate cannot mint keys: authenticate otherwise")]
    CertificateCaller,
}

impl MintError {
    /// Whether the request is at fault, rather than the service.
    pub fn is_refusal(&self) -> bool {
        !matches!(self, Self::Sign(_))
    }
}

/// Why a signed key did not verify, and the reason `jenny.auth.failures` counts.
#[derive(Clone, Debug, Error)]
#[error("{message}")]
pub struct VerifyError {
    reason: FailureReason,
    message: String,
}

impl VerifyError {
    fn new(reason: FailureReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    pub fn reason(&self) -> FailureReason {
        self.reason
    }
}

/// Parse a duration: `30d`, `12h`, `90m`, `45s`, `1h30m`, or a number of seconds.
///
/// ```
/// use std::time::Duration;
/// use jenny_security::authentication::signed_key::parse_duration;
///
/// assert_eq!(parse_duration("1h30m"), Ok(Duration::from_secs(5400)));
/// assert_eq!(parse_duration("7d"), Ok(Duration::from_secs(7 * 86400)));
/// assert_eq!(parse_duration("600"), Ok(Duration::from_secs(600)));
/// assert!(parse_duration("soon").is_err());
/// ```
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let invalid = || format!("`{text}` is not a duration (`30d`, `12h`, `90m`, `45s` or seconds)");
    if text.is_empty() {
        return Err(invalid());
    }
    if let Ok(seconds) = text.parse::<u64>() {
        return Ok(Duration::from_secs(seconds));
    }
    let (mut total, mut number) = (0u64, None::<u64>);
    for c in text.chars() {
        if let Some(digit) = c.to_digit(10) {
            number = Some(
                number
                    .unwrap_or(0)
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(digit)))
                    .ok_or_else(invalid)?,
            );
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            'w' => 7 * 86400,
            _ => return Err(invalid()),
        };
        let value = number.take().ok_or_else(invalid)?;
        total = value
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(invalid)?;
    }
    if number.is_some() {
        return Err(invalid());
    }
    Ok(Duration::from_secs(total))
}

/// A duration as [`parse_duration`] reads it, or a number of seconds.
pub(crate) fn deserialize_duration<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Seconds(u64),
        Text(String),
    }
    match Option::<Raw>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Raw::Seconds(seconds)) => Ok(Some(Duration::from_secs(seconds))),
        Some(Raw::Text(text)) => parse_duration(&text)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn kids(keys: &SignedKeys) -> HashSet<String> {
        keys.verifiers.keys().cloned().collect()
    }

    const ED25519: &[u8] = include_bytes!("../../../../docs/data/test-keys/ed25519.pem");
    const P256: &[u8] = include_bytes!("../../../../docs/data/test-keys/p256.pem");
    const P384: &[u8] = include_bytes!("../../../../docs/data/test-keys/p384.pem");
    const RSA_2048: &[u8] = include_bytes!("../../../../docs/data/private_rsa_key.pem");
    const RSA_1024: &[u8] = include_bytes!("../../../../docs/data/test-keys/rsa1024.pem");

    fn keys() -> SignedKeys {
        SignedKeys::builder("my-notes")
            .signing_key("k1", ED25519)
            .unwrap()
            .build()
            .unwrap()
    }

    fn hour() -> Duration {
        Duration::from_secs(3600)
    }

    /// A key with these claims, signed by `key` under `kid`, with `typ`.
    fn forged(claims: Value, pem: &[u8], alg: Algorithm, kid: &str, typ: &str) -> String {
        let key = match alg {
            Algorithm::EdDSA => EncodingKey::from_ed_pem(pem),
            Algorithm::ES256 | Algorithm::ES384 => EncodingKey::from_ec_pem(pem),
            _ => EncodingKey::from_rsa_pem(pem),
        }
        .unwrap();
        let mut header = Header::new(alg);
        header.kid = Some(kid.to_string());
        header.typ = Some(typ.to_string());
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    fn claims(exp_from_now: i64) -> Value {
        let now = now() as i64;
        json!({ "jti": "j1", "sub": "u-1", "iss": "my-notes", "iat": now - 10, "exp": now + exp_from_now })
    }

    #[test]
    fn a_key_round_trips_with_its_claims() {
        let keys = keys();
        let minted = keys
            .mint(
                &MintRequest::new("u-1", hour())
                    .with_scopes(["p-1", "p-2"])
                    .with_actions(["GET"])
                    .with_attributes([("roles".to_string(), json!(["Writer"]))]),
            )
            .unwrap();
        assert!(is_signed_key(minted.key()));
        assert_eq!(minted.expires_at() - minted.issued_at(), 3600);
        assert!(!format!("{minted:?}").contains(minted.key()));

        let header = jsonwebtoken::decode_header(minted.key()).unwrap();
        assert_eq!(header.typ.as_deref(), Some(KEY_TYPE));
        assert_eq!(header.kid.as_deref(), Some("k1"));
        assert_eq!(header.alg, Algorithm::EdDSA);

        let claims = keys.verify(minted.key()).unwrap();
        assert_eq!(claims.jti, minted.id());
        assert_eq!(claims.iss, "my-notes");
        assert_eq!(claims.sub, "u-1");

        let principal = claims.into_principal();
        assert_eq!(principal.id(), "u-1");
        assert!(principal.has_role("Writer"));
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::SignedKey);
        assert_eq!(credential.id(), Some(minted.id()));
        assert_eq!(
            credential.scopes(),
            Some(&["p-1".to_string(), "p-2".to_string()][..])
        );
        assert_eq!(credential.actions(), Some(&["GET".to_string()][..]));
    }

    #[test]
    fn an_unscoped_key_carries_no_restriction() {
        let keys = keys();
        let minted = keys.mint(&MintRequest::new("u-1", hour())).unwrap();
        let payload = minted.key().split('.').nth(1).unwrap();
        let payload: Value =
            serde_json::from_slice(&super::super::policy::base64url(payload).unwrap()).unwrap();
        assert!(payload.get("scopes").is_none());
        let principal = keys.verify(minted.key()).unwrap().into_principal();
        assert!(!principal.credential().unwrap().is_restricted());
    }

    #[test]
    fn every_policy_family_signs_and_verifies() {
        for (pem, alg) in [
            (ED25519, Algorithm::EdDSA),
            (P256, Algorithm::ES256),
            (P384, Algorithm::ES384),
            (RSA_2048, Algorithm::PS256),
        ] {
            let keys = SignedKeys::builder("svc")
                .signing_key("k", pem)
                .unwrap()
                .build()
                .unwrap();
            let minted = keys.mint(&MintRequest::new("u", hour())).unwrap();
            assert_eq!(jsonwebtoken::decode_header(minted.key()).unwrap().alg, alg);
            assert!(keys.verify(minted.key()).is_ok(), "{alg:?}");
        }
        let rs = SignedKeys::builder("svc")
            .key("k", RSA_2048, false, Some(Algorithm::RS512))
            .unwrap()
            .build()
            .unwrap();
        let minted = rs.mint(&MintRequest::new("u", hour())).unwrap();
        assert!(rs.verify(minted.key()).is_ok());
    }

    #[test]
    fn a_policy_refused_signing_key_fails_at_startup() {
        let err = SignedKeys::builder("svc")
            .signing_key("weak", RSA_1024)
            .err()
            .unwrap();
        assert!(matches!(err, SignedKeyError::Refused { .. }), "{err}");
        assert!(err.to_string().contains("`weak`"), "{err}");

        let err = SignedKeys::builder("svc")
            .key("ed", ED25519, false, Some(Algorithm::ES256))
            .err()
            .unwrap();
        assert!(matches!(err, SignedKeyError::Refused { .. }), "{err}");
        let err = SignedKeys::builder("svc")
            .key("rsa", RSA_2048, false, Some(Algorithm::HS256))
            .err()
            .unwrap();
        assert!(matches!(err, SignedKeyError::Refused { .. }), "{err}");

        let err = SignedKeys::builder("svc")
            .signing_key("junk", b"not a pem")
            .err()
            .unwrap();
        assert!(matches!(err, SignedKeyError::InvalidPem { .. }), "{err}");
        assert!(err.to_string().contains("`junk`"));
    }

    #[test]
    fn exactly_one_key_signs() {
        let none = SignedKeys::builder("svc")
            .verifying_key("old", ED25519)
            .unwrap()
            .build();
        assert!(matches!(none, Err(SignedKeyError::Signers(0))));
        let two = SignedKeys::builder("svc")
            .signing_key("a", ED25519)
            .unwrap()
            .signing_key("b", P256)
            .unwrap()
            .build();
        assert!(matches!(two, Err(SignedKeyError::Signers(2))));
        let twice = SignedKeys::builder("svc")
            .signing_key("a", ED25519)
            .unwrap()
            .verifying_key("a", P256)
            .err()
            .unwrap();
        assert!(matches!(twice, SignedKeyError::Duplicate(_)));
    }

    #[test]
    fn a_public_key_verifies_but_cannot_sign() {
        // The public half of the P-256 test key, as a PEM.
        let jwk =
            Jwk::from_encoding_key(&EncodingKey::from_ec_pem(P256).unwrap(), Algorithm::ES256)
                .unwrap();
        let public = public_pem(&jwk);
        let err = SignedKeys::builder("svc")
            .signing_key("pub", public.as_bytes())
            .err()
            .unwrap();
        assert!(matches!(err, SignedKeyError::PublicOnly { .. }), "{err}");

        let keys = SignedKeys::builder("svc")
            .signing_key("new", ED25519)
            .unwrap()
            .verifying_key("old", public.as_bytes())
            .unwrap()
            .build()
            .unwrap();
        let old = forged(
            json!({ "jti": "j", "sub": "u", "iss": "svc", "iat": now(), "exp": now() + 60 }),
            P256,
            Algorithm::ES256,
            "old",
            KEY_TYPE,
        );
        assert!(keys.verify(&old).is_ok());
    }

    /// A SubjectPublicKeyInfo PEM for a P-256 JWK.
    fn public_pem(jwk: &Jwk) -> String {
        let jsonwebtoken::jwk::AlgorithmParameters::EllipticCurve(ec) = &jwk.algorithm else {
            unreachable!()
        };
        let mut der = vec![
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
        ];
        der.extend(super::super::policy::base64url(&ec.x).unwrap());
        der.extend(super::super::policy::base64url(&ec.y).unwrap());
        let body = standard_base64(&der);
        format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")
    }

    fn standard_base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn each_refusal_has_its_reason() {
        let keys = keys();
        let reason = |key: &str| keys.verify(key).unwrap_err().reason();

        let good = keys.mint(&MintRequest::new("u", hour())).unwrap();
        let other = keys.mint(&MintRequest::new("v", hour())).unwrap();
        let segments = |key: &str| key.split('.').map(str::to_owned).collect::<Vec<_>>();
        let (good_parts, other_parts) = (segments(good.key()), segments(other.key()));
        let signature_of_another =
            format!("{}.{}.{}", good_parts[0], other_parts[1], good_parts[2]);
        assert_eq!(reason(&signature_of_another), FailureReason::BadSignature);

        let expired = forged(claims(-120), ED25519, Algorithm::EdDSA, "k1", KEY_TYPE);
        assert_eq!(reason(&expired), FailureReason::Expired);

        let unknown = forged(claims(60), ED25519, Algorithm::EdDSA, "retired", KEY_TYPE);
        assert_eq!(reason(&unknown), FailureReason::UnknownKey);
        assert!(
            keys.verify(&unknown)
                .unwrap_err()
                .to_string()
                .contains("`retired`")
        );

        let mut wrong_issuer = claims(60);
        wrong_issuer["iss"] = json!("someone-else");
        let wrong_issuer = forged(wrong_issuer, ED25519, Algorithm::EdDSA, "k1", KEY_TYPE);
        assert_eq!(reason(&wrong_issuer), FailureReason::Other);

        let wrong_typ = forged(claims(60), ED25519, Algorithm::EdDSA, "k1", "JWT");
        assert!(!is_signed_key(&wrong_typ));
        assert_eq!(reason(&wrong_typ), FailureReason::Malformed);

        let mut not_yet = claims(600);
        not_yet["nbf"] = json!(now() + 300);
        let not_yet = forged(not_yet, ED25519, Algorithm::EdDSA, "k1", KEY_TYPE);
        assert!(keys.verify(&not_yet).is_err());

        let mut too_long = claims(0);
        too_long["exp"] = json!(now() + DEFAULT_MAX_TTL.as_secs() + 60);
        let too_long = forged(too_long, ED25519, Algorithm::EdDSA, "k1", KEY_TYPE);
        assert!(
            keys.verify(&too_long)
                .unwrap_err()
                .to_string()
                .contains("max_ttl")
        );

        let mut no_exp = claims(60);
        no_exp.as_object_mut().unwrap().remove("exp");
        let no_exp = forged(no_exp, ED25519, Algorithm::EdDSA, "k1", KEY_TYPE);
        assert!(keys.verify(&no_exp).is_err());

        // Signed by a key of another family under a known `kid`.
        let other_family = forged(claims(60), P256, Algorithm::ES256, "k1", KEY_TYPE);
        assert_eq!(reason(&other_family), FailureReason::Other);
    }

    #[test]
    fn a_retired_kid_revokes_every_key_it_signed() {
        let old = SignedKeys::builder("svc")
            .signing_key("old", ED25519)
            .unwrap()
            .build()
            .unwrap();
        let minted = old.mint(&MintRequest::new("u", hour())).unwrap();

        // Rotation: the new key signs, the old one still verifies...
        let rotated = SignedKeys::builder("svc")
            .signing_key("new", P256)
            .unwrap()
            .verifying_key("old", ED25519)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(rotated.signing_kid(), "new");
        assert_eq!(kids(&rotated), HashSet::from(["new".into(), "old".into()]));
        assert!(rotated.verify(minted.key()).is_ok());

        // ...until it is removed.
        let retired = SignedKeys::builder("svc")
            .signing_key("new", P256)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            retired.verify(minted.key()).unwrap_err().reason(),
            FailureReason::UnknownKey
        );
    }

    #[test]
    fn minting_is_capped_by_max_ttl() {
        let keys = SignedKeys::builder("svc")
            .with_max_ttl(Duration::from_secs(600))
            .signing_key("k", ED25519)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(keys.max_ttl(), Duration::from_secs(600));
        assert!(
            keys.mint(&MintRequest::new("u", Duration::from_secs(600)))
                .is_ok()
        );
        let err = keys
            .mint(&MintRequest::new("u", Duration::from_secs(601)))
            .unwrap_err();
        assert!(matches!(err, MintError::TooLong { .. }), "{err}");
        assert!(err.is_refusal());
        assert!(matches!(
            keys.mint(&MintRequest::new("u", Duration::ZERO)),
            Err(MintError::NoLifetime)
        ));
        assert!(matches!(
            keys.mint(&MintRequest::new(" ", hour())),
            Err(MintError::NoOwner)
        ));
        assert!(matches!(
            SignedKeys::builder("svc")
                .with_max_ttl(Duration::ZERO)
                .signing_key("k", ED25519)
                .unwrap()
                .build(),
            Err(SignedKeyError::MaxTtl)
        ));
    }

    #[test]
    fn minting_keeps_claimed_values_apart_and_verifying_restores_them_as_claimed() {
        let keys = keys();
        let caller = Principal::builder("u-1")
            .with_attribute("department", "Ops")
            // A trusted attribute under the reserved name is not copied.
            .with_attribute("claimed", json!({ "department": "smuggled" }))
            .with_claimed("display_name", "Ada")
            .with_claimed("department", "Sales")
            .build()
            // Resolved through an identity schema, as `IdentityAuthenticator` marks it.
            .with_credential(
                CredentialDescriptor::new(CredentialKind::JsonWebToken).with_resolved_attributes(),
            );
        let minted = keys.mint_for(&caller, None, None, hour()).unwrap();
        let claims = keys.verify(minted.key()).unwrap();
        assert!(claims.resolved);
        assert_eq!(
            claims.attrs,
            json!({
                "department": "Ops",
                "claimed": { "display_name": "Ada", "department": "Sales" },
            })
            .as_object()
            .unwrap()
            .clone()
        );
        let principal = claims.into_principal();
        assert!(principal.credential().unwrap().has_resolved_attributes());
        assert_eq!(
            principal.attribute::<String>("department").as_deref(),
            Some("Ops")
        );
        assert!(!principal.has_attribute("display_name"));
        assert!(!principal.has_attribute("claimed"));
        assert_eq!(principal.claimed().get("display_name"), Some(&json!("Ada")));
        assert_eq!(principal.claimed().get("department"), Some(&json!("Sales")));

        // Without claimed values there is no `attrs.claimed`; one that is not an object
        // (an operator's `--attr claimed=x`) stays the attribute it was.
        let plain = Principal::builder("u-2").build();
        let minted = keys.mint_for(&plain, None, None, hour()).unwrap();
        assert!(keys.verify(minted.key()).unwrap().attrs.is_empty());
        let odd = keys
            .mint(&MintRequest::new("u-3", hour()).with_attributes([("claimed", json!("x"))]))
            .unwrap();
        let claims = keys.verify(odd.key()).unwrap();
        // Raw values, as an operator's: not marked resolved.
        assert!(!claims.resolved);
        let principal = claims.into_principal();
        assert!(!principal.credential().unwrap().has_resolved_attributes());
        assert_eq!(principal.raw_attribute("claimed"), Some(&json!("x")));
        assert!(principal.claimed().is_empty());
    }

    #[test]
    fn a_caller_no_schema_resolved_mints_raw_values_that_still_pass_their_ifs() {
        let keys = keys();
        // Raw JWT claims: no identity schema resolved this caller.
        let caller = Principal::builder("u-1")
            .with_attribute("email", "a@x")
            .with_attribute("email_verified", false)
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken));
        let minted = keys.mint_for(&caller, None, None, hour()).unwrap();
        let claims = keys.verify(minted.key()).unwrap();
        assert!(!claims.resolved);
        let principal = claims.into_principal();
        assert!(!principal.credential().unwrap().has_resolved_attributes());
        // A schema added later still applies its `if` to the key's raw values.
        let schema: crate::identity::IdentitySchema = serde_json::from_value(json!({
            "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
        }))
        .unwrap();
        assert!(!schema.resolve(principal).has_attribute("email"));
    }

    #[test]
    fn mint_for_copies_the_caller_and_refuses_signed_keys_and_the_service() {
        let keys = keys();
        let caller = Principal::builder("u-1")
            .with_attribute("roles", ["Admin"])
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken));
        let minted = keys
            .mint_for(&caller, Some(vec!["p".into()]), None, hour())
            .unwrap();
        let principal = keys.verify(minted.key()).unwrap().into_principal();
        assert_eq!(principal.id(), "u-1");
        assert!(principal.has_role("Admin"));

        assert!(matches!(
            keys.mint_for(&principal, None, None, hour()),
            Err(MintError::SignedKeyCaller)
        ));
        assert!(matches!(
            keys.mint_for(&Principal::system("svc", "tasks"), None, None, hour()),
            Err(MintError::SystemCaller)
        ));
        let restricted = Principal::builder("u-1")
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey).with_scopes(["p"]));
        assert!(matches!(
            keys.mint_for(&restricted, None, None, hour()),
            Err(MintError::SignedKeyCaller)
        ));
    }

    #[test]
    fn mint_for_refuses_a_certificate_caller() {
        let keys = keys();
        // A certificate whose name is `admin` is `Certificate::"admin"`; a key it minted
        // would authenticate as `User::"admin"`.
        let certificate = Principal::builder("admin")
            .with_attribute("roles", ["Admin"])
            .with_attribute("subject", "CN=admin")
            .build_certificate()
            .with_credential(
                CredentialDescriptor::new(CredentialKind::Certificate).with_id("CN=ca/01"),
            );
        let refused = keys.mint_for(&certificate, None, None, hour());
        assert!(
            matches!(refused, Err(MintError::CertificateCaller)),
            "{refused:?}"
        );
        let error = refused.unwrap_err();
        assert!(error.is_refusal());
        assert!(error.to_string().contains("client certificate"), "{error}");

        // The same caller with a token mints.
        let token = Principal::builder("admin")
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken));
        assert!(keys.mint_for(&token, None, None, hour()).is_ok());

        // So does the user admin with a certificate a listed CA issued (ADR-023
        // Decisions 6), and the key is the user's.
        let users_certificate = Principal::builder("admin")
            .with_attribute("subject", "CN=Admin,O=People")
            .build()
            .with_credential(
                CredentialDescriptor::new(CredentialKind::Certificate).with_id("CN=people/02"),
            );
        let minted = keys
            .mint_for(&users_certificate, None, None, hour())
            .unwrap();
        let principal = keys.verify(minted.key()).unwrap().into_principal();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert_eq!(principal.id(), "admin");
    }

    #[test]
    fn the_jwks_has_every_verifying_key_and_nothing_private() {
        let keys = SignedKeys::builder("svc")
            .signing_key("ed", ED25519)
            .unwrap()
            .verifying_key("ec", P256)
            .unwrap()
            .verifying_key("rsa", RSA_2048)
            .unwrap()
            .build()
            .unwrap();
        let jwks = serde_json::to_value(keys.jwks()).unwrap();
        let published = jwks["keys"].as_array().unwrap();
        let kids: Vec<&str> = published
            .iter()
            .map(|k| k["kid"].as_str().unwrap())
            .collect();
        assert_eq!(kids, ["ec", "ed", "rsa"]);
        for key in published {
            assert_eq!(key["use"], "sig");
            assert!(key["alg"].is_string());
            for private in ["d", "p", "q", "dp", "dq", "qi", "k", "oth"] {
                assert!(key.get(private).is_none(), "{private} in {key}");
            }
        }
        // And what is published verifies what is minted.
        let set: JwkSet = serde_json::from_value(jwks).unwrap();
        let minted = keys.mint(&MintRequest::new("u", hour())).unwrap();
        let jwk = set.find("ed").unwrap();
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.validate_aud = false;
        assert!(
            jsonwebtoken::decode::<Value>(
                minted.key(),
                &DecodingKey::from_jwk(jwk).unwrap(),
                &validation
            )
            .is_ok()
        );
    }

    #[test]
    fn signed_keys_are_told_apart_by_their_typ_alone() {
        assert!(!is_signed_key("a-hashed-key"));
        assert!(!is_signed_key("a.b"));
        assert!(!is_signed_key("a.b.c.d"));
        // `{"alg":"none","typ":"jenny-key+jwt"}`: signed-looking, so never a hashed key.
        let none = "eyJhbGciOiJub25lIiwidHlwIjoiamVubnkta2V5K2p3dCJ9.e30.";
        assert!(is_signed_key(none));
        assert_eq!(
            keys().verify(none).unwrap_err().reason(),
            FailureReason::Malformed
        );
    }

    #[test]
    fn configuration_loads_keys_and_names_the_one_at_fault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.pem");
        std::fs::write(&path, ED25519).unwrap();
        let yaml = |extra: &str| -> SignedKeysConfig {
            serde_json::from_value(serde_json::from_str::<Value>(extra).unwrap()).unwrap()
        };
        let config = yaml(&format!(
            r#"{{ "max_ttl": "1d", "keys": [{{ "kid": "k", "path": {:?} }}] }}"#,
            path.display().to_string()
        ));
        assert_eq!(config.max_ttl, Some(Duration::from_secs(86400)));
        let keys = config.load("svc").unwrap();
        assert_eq!(keys.issuer(), "svc");
        assert_eq!(keys.max_ttl(), Duration::from_secs(86400));
        let seconds = yaml(r#"{ "max_ttl": 60 }"#);
        assert_eq!(seconds.max_ttl, Some(Duration::from_secs(60)));

        let missing = yaml(r#"{ "keys": [{ "kid": "gone", "path": "/nonexistent/k.pem" }] }"#);
        let err = missing.load("svc").unwrap_err();
        assert!(err.to_string().contains("`gone`"), "{err}");

        let bad_alg = yaml(&format!(
            r#"{{ "keys": [{{ "kid": "k", "path": {:?}, "algorithm": "HS999" }}] }}"#,
            path.display().to_string()
        ));
        assert!(matches!(
            bad_alg.load("svc"),
            Err(SignedKeyError::Algorithm { .. })
        ));
        assert!(serde_json::from_value::<SignedKeysConfig>(json!({ "max_ttl": "soon" })).is_err());
        assert!(matches!(
            yaml("{}").load("svc"),
            Err(SignedKeyError::Signers(0))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_revoked_key_is_refused_and_still_verifies_ignoring_revocation() {
        use super::super::revocation::{RevocationSettings, RevokeRequest, RevokedKey, revoke};
        let store = jenny_core::memory::Memory::<RevokedKey>::new();
        let list = Arc::new(RevocationList::new(RevocationSettings::default()));
        let keys = SignedKeys::builder("svc")
            .signing_key("k", ED25519)
            .unwrap()
            .with_revocations(list.clone())
            .build()
            .unwrap();
        assert!(keys.revocations().is_some());
        let minted = keys.mint(&MintRequest::new("u", hour())).unwrap();

        // Closed, and not loaded yet.
        let err = keys.verify(minted.key()).unwrap_err();
        assert_eq!(err.reason(), FailureReason::RevocationStale, "{err}");
        assert!(keys.verify_ignoring_revocation(minted.key()).is_ok());

        list.refresh(&store).await.unwrap();
        assert!(keys.verify(minted.key()).is_ok());
        revoke(
            &store,
            &list,
            RevokeRequest::new(minted.id(), minted.expires_at()),
        )
        .await
        .unwrap();
        let err = keys.verify(minted.key()).unwrap_err();
        assert_eq!(err.reason(), FailureReason::Revoked);
        assert!(err.to_string().contains(minted.id()), "{err}");
        let claims = keys.verify_ignoring_revocation(minted.key()).unwrap();
        assert_eq!(claims.jti, minted.id());

        // Another key is unaffected.
        let other = keys.mint(&MintRequest::new("u", hour())).unwrap();
        assert!(keys.verify(other.key()).is_ok());
    }

    #[test]
    fn configuration_attaches_a_revocation_list_only_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.pem");
        std::fs::write(&path, ED25519).unwrap();
        let config = |revocation: Value| -> SignedKeysConfig {
            let mut config =
                json!({ "keys": [{ "kid": "k", "path": path.display().to_string() }] });
            if !revocation.is_null() {
                config["revocation"] = revocation;
            }
            serde_json::from_value(config).unwrap()
        };
        assert!(
            config(Value::Null)
                .load("svc")
                .unwrap()
                .revocations()
                .is_none()
        );
        let keys = config(json!({ "store": "nats", "refresh_interval": "10s" }))
            .load("svc")
            .unwrap();
        let list = keys.revocations().unwrap();
        assert_eq!(list.settings().refresh_interval(), Duration::from_secs(10));
        let err = config(json!({ "store": "nats", "refresh_interval": "10m" }))
            .load("svc")
            .unwrap_err();
        assert!(matches!(err, SignedKeyError::Revocation(_)), "{err}");
        assert!(err.to_string().contains("max_staleness"), "{err}");
    }

    #[test]
    fn durations_parse() {
        let secs = Duration::from_secs;
        assert_eq!(parse_duration("45s"), Ok(secs(45)));
        assert_eq!(parse_duration("90m"), Ok(secs(5400)));
        assert_eq!(parse_duration("2w"), Ok(secs(14 * 86400)));
        assert_eq!(parse_duration(" 1d12h "), Ok(secs(129_600)));
        for bad in ["", "h", "1x", "1h30", "-1h", "1.5h"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }
}
