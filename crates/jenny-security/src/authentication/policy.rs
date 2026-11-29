//! Which keys and algorithms may verify a token (ADR-023).
//!
//! | Family | Accepted | Refused |
//! |---|---|---|
//! | EdDSA | Ed25519 (`OKP`) | other curves |
//! | ECDSA | P-256 (ES256), P-384 (ES384) | other curves, P-521 and secp256k1 among them |
//! | RSA | PS256/384/512, RS256/384/512, modulus ≥ [`min_rsa_bits`](KeyPolicy::min_rsa_bits) | shorter moduli |
//! | HMAC | — | `oct` keys: in a fetched key set, a published key is a shared secret |
//! | DSA, `none` | — | always |
//!
//! The decision is made on the key's own parameters (`kty`, `crv`, the length of the
//! RSA modulus `n`), never on the `alg` a token or a key names. An algorithm is then
//! acceptable only for a key of its own family and curve: `ES384` never verifies
//! against a P-256 key, `HS256` against nothing. A key that declares an `alg` must
//! declare one the policy accepts for it, and is held to that one.
//!
//! [`JwksCache`](super::jwk::JwksCache) drops every key the policy refuses when a key
//! set is loaded, and [`verify_token`](super::jwt::JwtAuthContextConfig::verify_token)
//! checks a token's `alg` against its key before verifying the signature.
//!
//! ```
//! use jenny_security::authentication::policy::KeyPolicy;
//! use jsonwebtoken::{Algorithm, jwk::Jwk};
//!
//! let jwk: Jwk = serde_json::from_str(r#"{
//!     "kty": "OKP", "crv": "Ed25519", "kid": "ed01",
//!     "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
//! }"#)?;
//! let policy = KeyPolicy::default();
//! assert!(policy.check_key(&jwk).is_ok());
//! assert!(policy.check_algorithm(&jwk, Algorithm::EdDSA).is_ok());
//! assert!(policy.check_algorithm(&jwk, Algorithm::ES256).is_err());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
use std::fmt;

use jsonwebtoken::Algorithm;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, PublicKeyUse};
use thiserror::Error;

/// The shortest RSA modulus the policy accepts, and the default.
///
/// NIST SP 800-57 Part 1 accepts 2048-bit RSA (112 bits of security) through 2030, and
/// the big identity providers sign with keys of that size. The floor is revisited
/// before 2030.
pub const MIN_RSA_BITS: u32 = 2048;

/// The key-algorithm policy: which JSON web keys may verify a token, and with which
/// algorithms. See the [module documentation](self) for the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPolicy {
    min_rsa_bits: u32,
}

impl Default for KeyPolicy {
    fn default() -> Self {
        Self {
            min_rsa_bits: MIN_RSA_BITS,
        }
    }
}

/// What a key the policy accepts is, as far as choosing an algorithm goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyFamily {
    /// An `OKP` key on Ed25519.
    Ed25519,
    /// An `EC` key on P-256.
    P256,
    /// An `EC` key on P-384.
    P384,
    /// An `RSA` key, with the length of its modulus in bits.
    Rsa { bits: u32 },
}

impl KeyFamily {
    /// The algorithms the policy accepts for a key of this family.
    pub fn algorithms(self) -> &'static [Algorithm] {
        match self {
            Self::Ed25519 => &[Algorithm::EdDSA],
            Self::P256 => &[Algorithm::ES256],
            Self::P384 => &[Algorithm::ES384],
            Self::Rsa { .. } => &[
                Algorithm::PS256,
                Algorithm::PS384,
                Algorithm::PS512,
                Algorithm::RS256,
                Algorithm::RS384,
                Algorithm::RS512,
            ],
        }
    }
}

impl fmt::Display for KeyFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519 => f.write_str("Ed25519 key"),
            Self::P256 => f.write_str("P-256 key"),
            Self::P384 => f.write_str("P-384 key"),
            Self::Rsa { bits } => write!(f, "{bits}-bit RSA key"),
        }
    }
}

/// Why the policy refused a key, or an algorithm for a key.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// A key published for encryption (`use: enc`), as Keycloak's realms publish one
    /// beside their signing keys. Not a mistake in the key set, so not worth a warning.
    #[error("an encryption key (`use: enc`) does not verify signatures")]
    NotForSigning,
    /// An `oct` key. In a fetched key set it is a shared secret anyone can read.
    #[error(
        "symmetric (`oct`) keys are refused: a published key set would make it a shared secret"
    )]
    Symmetric,
    /// A key type outside the policy, DSA among them.
    #[error("key type `{0}` is not in the key policy")]
    KeyType(String),
    /// An `EC` or `OKP` key on a curve outside the policy.
    #[error("curve `{crv}` is not in the key policy for `{kty}` keys")]
    Curve { kty: String, crv: String },
    /// An RSA key with a modulus shorter than the policy's floor.
    #[error("a {bits}-bit RSA modulus is shorter than the {min} bits the key policy requires")]
    RsaTooShort { bits: u32, min: u32 },
    /// A key whose parameters do not decode, or do not fit its curve.
    #[error("malformed key: {0}")]
    Malformed(&'static str),
    /// An algorithm outside the policy, whatever the key: HMAC, encryption algorithms,
    /// `none`, names nobody knows.
    #[error("algorithm `{0}` is not in the key policy")]
    Algorithm(String),
    /// An algorithm in the policy, but for another family or curve than the key's.
    #[error("algorithm `{alg:?}` does not match the signing key, a {key}")]
    Mismatch { alg: Algorithm, key: KeyFamily },
    /// The key declares an algorithm, and it is not the one asked for.
    #[error("algorithm `{alg:?}` does not match the signing key's declared `{declared:?}`")]
    NotDeclared { alg: Algorithm, declared: Algorithm },
}

impl KeyPolicy {
    /// The default policy: [`MIN_RSA_BITS`] for RSA.
    pub fn new() -> Self {
        Self::default()
    }

    /// Require RSA moduli of at least `bits`. The floor can be raised, never lowered
    /// below [`MIN_RSA_BITS`]; asking for less is an error.
    pub fn with_min_rsa_bits(mut self, bits: u32) -> Result<Self, PolicyError> {
        if bits < MIN_RSA_BITS {
            return Err(PolicyError::MinRsaBits(bits));
        }
        self.min_rsa_bits = bits;
        Ok(self)
    }

    /// The shortest RSA modulus accepted, in bits.
    pub fn min_rsa_bits(&self) -> u32 {
        self.min_rsa_bits
    }

    /// Whether `jwk` may verify anything at all, and if so, its family.
    ///
    /// A key that declares an `alg` is refused unless the policy accepts that algorithm
    /// for the key.
    pub fn check_key(&self, jwk: &Jwk) -> Result<KeyFamily, Refusal> {
        if jwk.common.public_key_use == Some(PublicKeyUse::Encryption) {
            return Err(Refusal::NotForSigning);
        }
        let family = self.family(jwk)?;
        if let Some(declared) = jwk.common.key_algorithm {
            let declared = signing_algorithm(declared)?;
            if !family.algorithms().contains(&declared) {
                return Err(Refusal::Mismatch {
                    alg: declared,
                    key: family,
                });
            }
        }
        Ok(family)
    }

    /// Whether `alg` may verify a signature made with `jwk`: the key must pass
    /// [`check_key`](Self::check_key), `alg` must be one of its family's, and the one it
    /// declares if it declares one.
    pub fn check_algorithm(&self, jwk: &Jwk, alg: Algorithm) -> Result<(), Refusal> {
        let family = self.check_key(jwk)?;
        if matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) {
            return Err(Refusal::Algorithm(format!("{alg:?}")));
        }
        if !family.algorithms().contains(&alg) {
            return Err(Refusal::Mismatch { alg, key: family });
        }
        if let Some(declared) = jwk
            .common
            .key_algorithm
            .map(signing_algorithm)
            .transpose()?
            && declared != alg
        {
            return Err(Refusal::NotDeclared { alg, declared });
        }
        Ok(())
    }

    fn family(&self, jwk: &Jwk) -> Result<KeyFamily, Refusal> {
        match &jwk.algorithm {
            AlgorithmParameters::OctetKey(_) => Err(Refusal::Symmetric),
            AlgorithmParameters::OctetKeyPair(okp) => match &okp.curve {
                EllipticCurve::Ed25519 => {
                    expect_len(&okp.x, 32, "an Ed25519 key's `x` must be 32 bytes")?;
                    Ok(KeyFamily::Ed25519)
                }
                other => Err(curve("OKP", other)),
            },
            AlgorithmParameters::EllipticCurve(ec) => {
                let (family, len, reason) = match &ec.curve {
                    EllipticCurve::P256 => (
                        KeyFamily::P256,
                        32,
                        "a P-256 key's coordinates must be 32 bytes each",
                    ),
                    EllipticCurve::P384 => (
                        KeyFamily::P384,
                        48,
                        "a P-384 key's coordinates must be 48 bytes each",
                    ),
                    other => return Err(curve("EC", other)),
                };
                expect_len(&ec.x, len, reason)?;
                expect_len(&ec.y, len, reason)?;
                Ok(family)
            }
            AlgorithmParameters::RSA(rsa) => {
                let n = base64url(&rsa.n).ok_or(Refusal::Malformed("`n` is not base64url"))?;
                let bits = modulus_bits(&n);
                if bits < self.min_rsa_bits {
                    return Err(Refusal::RsaTooShort {
                        bits,
                        min: self.min_rsa_bits,
                    });
                }
                Ok(KeyFamily::Rsa { bits })
            }
            AlgorithmParameters::Other(other) => {
                let text = |name: &str| {
                    other
                        .fields
                        .get(name)
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string()
                };
                let kty = text("kty");
                match kty.as_str() {
                    // Parameters `jsonwebtoken` could not read: a curve it does not know
                    // (secp256k1, X25519) or a missing coordinate.
                    "EC" | "OKP" if other.fields.contains_key("crv") => Err(Refusal::Curve {
                        kty,
                        crv: text("crv"),
                    }),
                    "EC" | "OKP" | "RSA" => {
                        Err(Refusal::Malformed("missing or unreadable key parameters"))
                    }
                    "oct" => Err(Refusal::Symmetric),
                    _ => Err(Refusal::KeyType(kty)),
                }
            }
            // `AlgorithmParameters` is non-exhaustive: what this version does not know,
            // it does not accept.
            #[allow(unreachable_patterns)]
            _ => Err(Refusal::KeyType("unknown".to_string())),
        }
    }
}

/// A [`KeyPolicy`] that cannot be built.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PolicyError {
    #[error("`min_rsa_bits` is {0}, below the {MIN_RSA_BITS} bits the key policy allows at least")]
    MinRsaBits(u32),
}

fn curve(kty: &str, crv: &EllipticCurve) -> Refusal {
    let crv = match crv {
        EllipticCurve::P256 => "P-256",
        EllipticCurve::P384 => "P-384",
        EllipticCurve::P521 => "P-521",
        EllipticCurve::Ed25519 => "Ed25519",
        _ => "unknown",
    };
    Refusal::Curve {
        kty: kty.to_string(),
        crv: crv.to_string(),
    }
}

/// The signing algorithm a key declares, if the policy has one by that name.
fn signing_algorithm(declared: KeyAlgorithm) -> Result<Algorithm, Refusal> {
    let refused = || Refusal::Algorithm(format!("{declared:?}"));
    match declared {
        KeyAlgorithm::HS256 | KeyAlgorithm::HS384 | KeyAlgorithm::HS512 => Err(refused()),
        // Encryption algorithms and unknown names (`none` among them) fail here.
        other => Algorithm::try_from(other).map_err(|_| refused()),
    }
}

fn expect_len(encoded: &str, len: usize, reason: &'static str) -> Result<(), Refusal> {
    match base64url(encoded) {
        Some(bytes) if bytes.len() == len => Ok(()),
        _ => Err(Refusal::Malformed(reason)),
    }
}

/// The length of a big-endian unsigned integer in bits, ignoring leading zeros.
fn modulus_bits(n: &[u8]) -> u32 {
    let n = match n.iter().position(|&b| b != 0) {
        Some(first) => &n[first..],
        None => return 0,
    };
    (n.len() as u32 - 1) * 8 + (8 - n[0].leading_zeros())
}

/// Decode base64url, with or without padding.
///
/// Lenient about trailing `=` and the unused bits of the last character: it only has to
/// measure keys, and `jsonwebtoken` decodes them strictly before any is used.
pub(crate) fn base64url(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    // A single leftover character carries fewer than 8 bits: not valid base64.
    (bits < 6).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    }

    fn jwk(value: Value) -> Jwk {
        serde_json::from_value(value).unwrap()
    }

    /// An RSA key whose modulus is exactly `bits` long (not a real key: the policy
    /// only measures it).
    fn rsa(bits: u32) -> Jwk {
        let len = bits.div_ceil(8) as usize;
        let mut n = vec![0xa5; len];
        let top = bits - (len as u32 - 1) * 8;
        n[0] = 1 << (top - 1) | 1;
        // A leading zero byte, as some encoders write, does not count.
        n.insert(0, 0);
        jwk(json!({ "kty": "RSA", "kid": "rsa", "n": encode(&n), "e": "AQAB" }))
    }

    fn ec(crv: &str, len: usize) -> Jwk {
        let coordinate = encode(&vec![7; len]);
        jwk(json!({ "kty": "EC", "kid": "ec", "crv": crv, "x": coordinate, "y": coordinate }))
    }

    fn ed25519() -> Jwk {
        jwk(json!({ "kty": "OKP", "kid": "ed", "crv": "Ed25519", "x": encode(&[9; 32]) }))
    }

    fn with_alg(mut jwk: Jwk, alg: &str) -> Jwk {
        jwk.common.key_algorithm = serde_json::from_value(json!(alg)).unwrap();
        jwk
    }

    #[test]
    fn base64url_round_trips() {
        for len in 0..10 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 200) as u8).collect();
            assert_eq!(base64url(&encode(&bytes)), Some(bytes));
        }
        assert_eq!(base64url("AQAB"), Some(vec![1, 0, 1]));
        assert_eq!(base64url("AQ=="), Some(vec![1]));
        assert_eq!(base64url("A"), None);
        assert_eq!(base64url("A+B/"), None, "standard base64 is not base64url");
    }

    #[test]
    fn the_accepted_families() {
        let policy = KeyPolicy::default();
        assert_eq!(policy.check_key(&ed25519()), Ok(KeyFamily::Ed25519));
        assert_eq!(policy.check_key(&ec("P-256", 32)), Ok(KeyFamily::P256));
        assert_eq!(policy.check_key(&ec("P-384", 48)), Ok(KeyFamily::P384));
        assert_eq!(
            policy.check_key(&rsa(2048)),
            Ok(KeyFamily::Rsa { bits: 2048 })
        );
        assert_eq!(
            policy.check_key(&rsa(4096)),
            Ok(KeyFamily::Rsa { bits: 4096 })
        );
    }

    #[test]
    fn symmetric_keys_are_refused() {
        let oct = jwk(json!({ "kty": "oct", "kid": "k", "k": "c2VjcmV0" }));
        assert_eq!(
            KeyPolicy::default().check_key(&oct),
            Err(Refusal::Symmetric)
        );
        assert_eq!(
            KeyPolicy::default().check_algorithm(&oct, Algorithm::HS256),
            Err(Refusal::Symmetric)
        );
    }

    #[test]
    fn rsa_moduli_under_the_floor_are_refused() {
        let policy = KeyPolicy::default();
        assert_eq!(
            policy.check_key(&rsa(1024)),
            Err(Refusal::RsaTooShort {
                bits: 1024,
                min: 2048
            })
        );
        assert_eq!(
            policy.check_key(&rsa(2047)),
            Err(Refusal::RsaTooShort {
                bits: 2047,
                min: 2048
            })
        );
        assert!(policy.check_key(&rsa(2048)).is_ok());
    }

    #[test]
    fn the_floor_can_be_raised_but_not_lowered() {
        let policy = KeyPolicy::default().with_min_rsa_bits(3072).unwrap();
        assert_eq!(policy.min_rsa_bits(), 3072);
        assert!(matches!(
            policy.check_key(&rsa(2048)),
            Err(Refusal::RsaTooShort { min: 3072, .. })
        ));
        assert!(policy.check_key(&rsa(3072)).is_ok());

        assert_eq!(
            KeyPolicy::default().with_min_rsa_bits(2047),
            Err(PolicyError::MinRsaBits(2047))
        );
        assert!(KeyPolicy::default().with_min_rsa_bits(2048).is_ok());
    }

    #[test]
    fn other_curves_are_refused() {
        let policy = KeyPolicy::default();
        assert_eq!(
            policy.check_key(&ec("P-521", 66)),
            Err(Refusal::Curve {
                kty: "EC".into(),
                crv: "P-521".into()
            })
        );
        let secp256k1 = ec("secp256k1", 32);
        assert_eq!(
            policy.check_key(&secp256k1),
            Err(Refusal::Curve {
                kty: "EC".into(),
                crv: "secp256k1".into()
            })
        );
        let x25519 = jwk(json!({ "kty": "OKP", "crv": "X25519", "x": encode(&[1; 32]) }));
        assert!(matches!(
            policy.check_key(&x25519),
            Err(Refusal::Curve { .. })
        ));
        // Ed25519 is an `OKP` curve, and P-256 an `EC` one.
        assert!(matches!(
            policy.check_key(&ec("Ed25519", 32)),
            Err(Refusal::Curve { .. })
        ));
        let okp_p256 = jwk(json!({ "kty": "OKP", "crv": "P-256", "x": encode(&[1; 32]) }));
        assert!(matches!(
            policy.check_key(&okp_p256),
            Err(Refusal::Curve { .. })
        ));
    }

    #[test]
    fn coordinates_must_fit_the_curve() {
        let policy = KeyPolicy::default();
        assert!(matches!(
            policy.check_key(&ec("P-256", 48)),
            Err(Refusal::Malformed(_))
        ));
        let short = jwk(json!({ "kty": "OKP", "crv": "Ed25519", "x": encode(&[1; 31]) }));
        assert!(matches!(
            policy.check_key(&short),
            Err(Refusal::Malformed(_))
        ));
    }

    #[test]
    fn encryption_keys_are_not_for_signing() {
        let mut enc = rsa(2048);
        enc.common.public_key_use = Some(PublicKeyUse::Encryption);
        assert_eq!(
            KeyPolicy::default().check_key(&enc),
            Err(Refusal::NotForSigning)
        );
        let keycloak = with_alg(enc, "RSA-OAEP");
        assert_eq!(
            KeyPolicy::default().check_key(&keycloak),
            Err(Refusal::NotForSigning)
        );
        let mut sig = rsa(2048);
        sig.common.public_key_use = Some(PublicKeyUse::Signature);
        assert!(KeyPolicy::default().check_key(&sig).is_ok());
    }

    #[test]
    fn dsa_and_unknown_key_types_are_refused() {
        let dsa = jwk(
            json!({ "kty": "DSA", "kid": "d", "p": "AQAB", "q": "AQAB", "g": "AQAB", "y": "AQAB" }),
        );
        assert_eq!(
            KeyPolicy::default().check_key(&dsa),
            Err(Refusal::KeyType("DSA".into()))
        );
    }

    #[test]
    fn a_key_must_declare_an_algorithm_of_its_own_family() {
        let policy = KeyPolicy::default();
        for (key, alg) in [
            (rsa(2048), "HS256"),
            (rsa(2048), "RSA-OAEP"),
            (rsa(2048), "none"),
            (ec("P-256", 32), "HS512"),
        ] {
            assert!(
                matches!(
                    policy.check_key(&with_alg(key, alg)),
                    Err(Refusal::Algorithm(_))
                ),
                "{alg}"
            );
        }
        assert!(matches!(
            policy.check_key(&with_alg(ec("P-256", 32), "ES384")),
            Err(Refusal::Mismatch {
                alg: Algorithm::ES384,
                key: KeyFamily::P256
            })
        ));
        assert!(matches!(
            policy.check_key(&with_alg(rsa(2048), "EdDSA")),
            Err(Refusal::Mismatch { .. })
        ));
        assert!(policy.check_key(&with_alg(rsa(2048), "PS512")).is_ok());
    }

    #[test]
    fn an_algorithm_must_match_its_key() {
        let policy = KeyPolicy::default();
        let accepted = [
            (ed25519(), Algorithm::EdDSA),
            (ec("P-256", 32), Algorithm::ES256),
            (ec("P-384", 48), Algorithm::ES384),
        ];
        for (key, alg) in accepted {
            assert_eq!(policy.check_algorithm(&key, alg), Ok(()), "{alg:?}");
        }
        for alg in (KeyFamily::Rsa { bits: 2048 }).algorithms() {
            assert_eq!(policy.check_algorithm(&rsa(2048), *alg), Ok(()), "{alg:?}");
        }

        let err = policy
            .check_algorithm(&ec("P-256", 32), Algorithm::ES384)
            .unwrap_err();
        assert_eq!(
            err,
            Refusal::Mismatch {
                alg: Algorithm::ES384,
                key: KeyFamily::P256
            }
        );
        assert!(err.to_string().contains("P-256 key"), "{err}");
        assert!(matches!(
            policy.check_algorithm(&ed25519(), Algorithm::RS256),
            Err(Refusal::Mismatch { .. })
        ));
        assert!(matches!(
            policy.check_algorithm(&rsa(2048), Algorithm::ES256),
            Err(Refusal::Mismatch { .. })
        ));
        for key in [ed25519(), ec("P-256", 32), rsa(2048)] {
            let err = policy.check_algorithm(&key, Algorithm::HS256).unwrap_err();
            assert_eq!(err, Refusal::Algorithm("HS256".into()));
            assert!(err.to_string().contains("not in the key policy"), "{err}");
        }
    }

    #[test]
    fn a_declared_algorithm_is_the_only_one_accepted() {
        let key = with_alg(rsa(2048), "RS256");
        let policy = KeyPolicy::default();
        assert_eq!(policy.check_algorithm(&key, Algorithm::RS256), Ok(()));
        assert_eq!(
            policy.check_algorithm(&key, Algorithm::PS256),
            Err(Refusal::NotDeclared {
                alg: Algorithm::PS256,
                declared: Algorithm::RS256
            })
        );
    }
}
