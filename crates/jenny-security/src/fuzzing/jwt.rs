//! JWT verification ([`JwtAuthContextConfig::verify_token`]) against a key set the
//! [`JwksCache`] fetched and filtered through the [`KeyPolicy`](crate::authentication::policy::KeyPolicy)
//! (ADR-023).
//!
//! The cache only fetches over HTTP, so the identity provider is a listener on
//! `127.0.0.1` of the target's own, serving each case's key set under a path of its
//! own: no production seam, and the fetch and the filter run as they do in a service.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use jenny_core::domain::Credentials;
use jenny_core::port::outbound::Authenticator;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::signed_key::{Family, service};
use super::{base64url, block_on, encode, keys, now};
use crate::authentication::AuthenticationConfig;
use crate::authentication::jwk::JwksCache;
use crate::authentication::jwt::JwtAuthContextConfig;
use crate::authentication::signed_key::MintRequest;

/// The issuer the tokens name and the verifier expects.
pub const ISSUER: &str = "https://idp.example";

/// The identity provider: one listener on a thread of its own, serving each key set
/// under the path it was registered with.
struct Provider {
    base: String,
    sets: Arc<Mutex<HashMap<String, String>>>,
    next: AtomicU64,
}

impl Provider {
    fn get() -> &'static Provider {
        static PROVIDER: LazyLock<Provider> = LazyLock::new(Provider::start);
        &PROVIDER
    }

    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port");
        listener.set_nonblocking(true).expect("non-blocking");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        let sets: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let served = sets.clone();
        std::thread::spawn(move || {
            block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("a listener");
                while let Ok((mut socket, _)) = listener.accept().await {
                    let served = served.clone();
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 1024];
                        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                            match socket.read(&mut buffer).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => request.extend_from_slice(&buffer[..n]),
                            }
                        }
                        let path = String::from_utf8_lossy(&request)
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let body = served.lock().expect("sets").get(&path).cloned();
                        let (status, body) = match body {
                            Some(body) => ("200 OK", body),
                            None => ("404 Not Found", "{}".to_string()),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
        });
        Self {
            base,
            sets,
            next: AtomicU64::new(0),
        }
    }

    /// Serve `keys` as a JWKS, at a URL of its own.
    fn serve(&self, keys: &[Value]) -> String {
        let path = format!("/{}/certs", self.next.fetch_add(1, Ordering::Relaxed));
        let body = json!({ "keys": keys }).to_string();
        self.sets.lock().expect("sets").insert(path.clone(), body);
        format!("{}{path}", self.base)
    }
}

/// A key the provider signs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signer {
    Ed25519,
    P256,
    P384,
    /// RSA, with the algorithm the token is signed with.
    Rsa(Algorithm),
}

impl Signer {
    fn kid(self) -> &'static str {
        match self {
            Self::Ed25519 => "idp-ed",
            Self::P256 => "idp-p256",
            Self::P384 => "idp-p384",
            Self::Rsa(_) => "idp-rsa",
        }
    }

    fn alg(self) -> Algorithm {
        match self {
            Self::Ed25519 => Algorithm::EdDSA,
            Self::P256 => Algorithm::ES256,
            Self::P384 => Algorithm::ES384,
            Self::Rsa(alg) => alg,
        }
    }

    fn private(self) -> &'static EncodingKey {
        static KEYS: LazyLock<[EncodingKey; 4]> = LazyLock::new(|| {
            [
                EncodingKey::from_ed_pem(keys::ED25519).expect("Ed25519"),
                EncodingKey::from_ec_pem(keys::P256).expect("P-256"),
                EncodingKey::from_ec_pem(keys::P384).expect("P-384"),
                EncodingKey::from_rsa_pem(keys::RSA_2048).expect("RSA"),
            ]
        });
        &KEYS[match self {
            Self::Ed25519 => 0,
            Self::P256 => 1,
            Self::P384 => 2,
            Self::Rsa(_) => 3,
        }]
    }

    /// The public half as the provider publishes it, with `declared` as its `alg`.
    fn jwk(self, declared: Option<&str>) -> Value {
        let mut jwk = serde_json::to_value(
            Jwk::from_encoding_key(self.private(), self.alg()).expect("a public JWK"),
        )
        .expect("a JWK serialises");
        let fields = jwk.as_object_mut().expect("a JWK is an object");
        fields.insert("kid".into(), Value::from(self.kid()));
        fields.remove("alg");
        if let Some(declared) = declared {
            fields.insert("alg".into(), Value::from(declared));
        }
        jwk
    }
}

/// The key set a case serves: the signer's key, its `alg` declared or not, and keys the
/// policy refuses or that are not keys at all.
#[derive(Clone, Debug)]
pub struct KeySet {
    /// Whether the signer's key is published, and the `alg` it declares.
    pub signer: Option<Option<String>>,
    /// Other entries, as JSON.
    pub others: Vec<Value>,
}

/// One change to a token the provider signed.
#[derive(Clone, Debug)]
pub enum Mutation {
    Unchanged,
    /// A header field set or removed, the rest kept.
    Header(String, Option<Value>),
    /// A claim set or removed, the rest kept.
    Claim(String, Option<Value>),
    /// The token's byte at an index replaced.
    Byte(usize, u8),
    /// `alg: none`, no signature.
    None,
    /// Signed again with HMAC over the signer's public key (its JWK, or `x`/`n`).
    Hmac(Algorithm, bool),
    /// Signed again by an attacker's key of the same family under the same `kid`.
    Attacker,
}

/// A token `signer` issued with `claims`, changed by `mutation`, verified against
/// `set`:
///
/// - never a panic;
/// - it verifies only unchanged, and then exactly when the signer's key is published
///   and its declared `alg`, if any, is the token's: a refused key published under the
///   same `kid` is dropped, so it neither verifies nor hides the signer's;
/// - every key the cache hands out is one the policy accepts: `OKP` Ed25519, `EC` P-256
///   or P-384 with coordinates of their size, RSA of at least 2048 bits, never `oct`,
///   never for encryption, and with a declared `alg` of its own family;
/// - a signed API key is never accepted as a token, even with the service's keys
///   published.
pub fn verify_token(
    signer: Signer,
    claims: &Map<String, Value>,
    set: &KeySet,
    mutation: &Mutation,
) {
    let mut header = Header::new(signer.alg());
    header.kid = Some(signer.kid().to_string());
    let token = jsonwebtoken::encode(&header, claims, signer.private()).expect("signed");
    let candidate = mutate(&token, signer, mutation);
    let unchanged = candidate == token;

    let mut served = set.others.clone();
    if let Some(declared) = &set.signer {
        served.push(signer.jwk(declared.as_deref()));
    }
    let url = Provider::get().serve(&served);

    block_on(async {
        let config = JwtAuthContextConfig::new(
            JwksCache::new(&url, 3600).with_unknown_key_refetch(Duration::from_secs(3600)),
            vec![ISSUER.to_string()],
            vec![],
            vec![],
        );
        let verified = config.verify_token(&candidate).await;

        // Every key the cache hands out passes the policy.
        for entry in &served {
            let Some(kid) = entry.get("kid").and_then(Value::as_str) else {
                continue;
            };
            if let Ok(jwk) = config.lookup_jwk(kid).await {
                let jwk = serde_json::to_value(&jwk).expect("a JWK serialises");
                assert!(
                    acceptable(&jwk),
                    "the cache handed out a refused key: {jwk}"
                );
            }
        }

        let expected = unchanged
            && claims_valid(claims)
            && match &set.signer {
                None => false,
                Some(None) => true,
                Some(Some(declared)) => *declared == format!("{:?}", signer.alg()),
            };
        // A future `nbf` is not documented either way, so the outcome of such a token,
        // as issued, is left open; a changed one must still be refused.
        let open = not_yet_valid(claims);
        match verified {
            Ok(data) => {
                assert!(unchanged, "a changed token verified: {mutation:?}");
                assert!(expected || open, "verified against {served:?}");
                assert_eq!(Some(&Value::from(data.claims.user_id)), claims.get("sub"));
            }
            Err(e) => assert!(!expected || open, "the token as issued was refused: {e}"),
        }
    });
}

/// A signed API key of the service's, presented as a bearer token to a verifier that
/// trusts the service's own key set: refused before any key is looked up.
pub fn signed_key_as_token(signer: Family, owner: &str) {
    let keys = service(signer);
    let Ok(minted) = keys.mint(&MintRequest::new(owner, Duration::from_secs(600))) else {
        return;
    };
    let published: Vec<Value> = keys
        .jwks()
        .keys
        .iter()
        .map(|jwk| serde_json::to_value(jwk).expect("a JWK serialises"))
        .collect();
    let url = Provider::get().serve(&published);
    block_on(async {
        let jwt = JwtAuthContextConfig::new(JwksCache::new(&url, 3600), vec![], vec![], vec![]);
        assert!(jwt.verify_token(minted.key()).await.is_err());
        let config = AuthenticationConfig::default()
            .with_jwt_enabled(jwt)
            .with_signed_keys_enabled(Arc::new(keys.clone()));
        let result = config
            .authenticate(&Credentials::JsonWebToken(minted.key().to_string()))
            .await;
        assert!(result.is_err(), "a signed key authenticated as a token");
    });
}

/// Whether the token's `nbf` lies beyond the leeway, a reading `verify_token` does not
/// document.
fn not_yet_valid(claims: &Map<String, Value>) -> bool {
    claims
        .get("nbf")
        .and_then(Value::as_u64)
        .is_some_and(|nbf| nbf > now() + 60)
}

/// Whether the claims make a token the verifier accepts, signature aside, by
/// `verify_token`'s documentation ("signature, expiration and issuer") and the claims'
/// types: a string `sub`, `iat`, `exp` and any `nbf` as unsigned integers, `exp` not
/// past (60 s of leeway), `iss` the issuer, any `aud` a string or list of strings. A
/// future `nbf` is not documented as checked, so the target holds no reading of it
/// (`not_yet_valid`).
fn claims_valid(claims: &Map<String, Value>) -> bool {
    let time = |name: &str| claims.get(name).and_then(Value::as_u64);
    let leeway = 60;
    claims.get("sub").is_some_and(Value::is_string)
        && time("iat").is_some()
        && time("exp").is_some_and(|exp| exp + leeway >= now())
        && claims.get("nbf").is_none_or(|nbf| nbf.as_u64().is_some())
        && claims.get("iss").and_then(Value::as_str) == Some(ISSUER)
        && claims.get("aud").is_none_or(|aud| {
            aud.is_string()
                || aud
                    .as_array()
                    .is_some_and(|values| values.iter().all(Value::is_string))
        })
}

/// The key policy, restated: which published keys may verify anything.
fn acceptable(jwk: &Value) -> bool {
    let text = |name: &str| jwk.get(name).and_then(Value::as_str);
    let bytes = |name: &str| text(name).and_then(base64url).map(|b| b.len());
    if text("use") == Some("enc") {
        return false;
    }
    let (family, ok): (&[&str], bool) = match (text("kty"), text("crv")) {
        (Some("OKP"), Some("Ed25519")) => (&["EdDSA"], bytes("x") == Some(32)),
        (Some("EC"), Some("P-256")) => {
            (&["ES256"], bytes("x") == Some(32) && bytes("y") == Some(32))
        }
        (Some("EC"), Some("P-384")) => {
            (&["ES384"], bytes("x") == Some(48) && bytes("y") == Some(48))
        }
        (Some("RSA"), _) => (
            &["RS256", "RS384", "RS512", "PS256", "PS384", "PS512"],
            text("n")
                .and_then(base64url)
                .is_some_and(|n| modulus_bits(&n) >= 2048),
        ),
        _ => return false,
    };
    ok && text("alg").is_none_or(|alg| family.contains(&alg))
}

fn modulus_bits(n: &[u8]) -> usize {
    let n: Vec<u8> = n.iter().copied().skip_while(|b| *b == 0).collect();
    n.first()
        .map_or(0, |first| n.len() * 8 - first.leading_zeros() as usize)
}

fn mutate(token: &str, signer: Signer, mutation: &Mutation) -> String {
    let segments: Vec<&str> = token.split('.').collect();
    let [header, payload, signature] = segments.as_slice() else {
        unreachable!("a JWS has three segments");
    };
    let object = |segment: &str| -> Map<String, Value> {
        serde_json::from_slice(&base64url(segment).expect("base64url")).expect("a JSON object")
    };
    let set = |mut map: Map<String, Value>, field: &str, value: &Option<Value>| {
        match value {
            Some(value) => map.insert(field.to_string(), value.clone()),
            None => map.remove(field),
        };
        encode(&serde_json::to_vec(&map).expect("JSON"))
    };
    let resign = |alg: Algorithm, key: &EncodingKey| {
        let mut header = Header::new(alg);
        header.kid = Some(signer.kid().to_string());
        jsonwebtoken::encode(&header, &object(payload), key).expect("signed")
    };
    match mutation {
        Mutation::Unchanged => token.to_string(),
        Mutation::Header(field, value) => {
            format!(
                "{}.{payload}.{signature}",
                set(object(header), field, value)
            )
        }
        Mutation::Claim(field, value) => {
            format!(
                "{header}.{}.{signature}",
                set(object(payload), field, value)
            )
        }
        Mutation::Byte(at, byte) => {
            let mut bytes = token.as_bytes().to_vec();
            let at = at % bytes.len();
            bytes[at] = *byte;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Mutation::None => {
            let header = set(object(header), "alg", &Some(Value::from("none")));
            format!("{header}.{payload}.")
        }
        Mutation::Hmac(alg, whole) => {
            let jwk = signer.jwk(None);
            let secret = if *whole {
                jwk.to_string().into_bytes()
            } else {
                jwk.get("x")
                    .or_else(|| jwk.get("n"))
                    .and_then(Value::as_str)
                    .expect("a public parameter")
                    .as_bytes()
                    .to_vec()
            };
            resign(
                *alg,
                &EncodingKey::from_secret(&secret).expect("an HMAC key"),
            )
        }
        Mutation::Attacker => {
            static ATTACKER: LazyLock<[EncodingKey; 2]> = LazyLock::new(|| {
                let ed = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("Ed25519");
                let ec =
                    rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("P-256");
                [
                    EncodingKey::from_ed_pem(ed.serialize_pem().as_bytes()).expect("PEM"),
                    EncodingKey::from_ec_pem(ec.serialize_pem().as_bytes()).expect("PEM"),
                ]
            });
            match signer {
                Signer::Ed25519 => resign(Algorithm::EdDSA, &ATTACKER[0]),
                _ => resign(Algorithm::ES256, &ATTACKER[1]),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::fuzzing::strategy::{json, text};

    fn signer() -> impl Strategy<Value = Signer> {
        prop::sample::select(vec![
            Signer::Ed25519,
            Signer::P256,
            Signer::P384,
            Signer::Rsa(Algorithm::RS256),
            Signer::Rsa(Algorithm::PS256),
            Signer::Rsa(Algorithm::RS512),
        ])
    }

    fn claims() -> impl Strategy<Value = Map<String, Value>> {
        let now = now() as i64;
        let time = |around: i64| {
            prop_oneof![
                4 => (around - 50..around + 3600).prop_map(Value::from),
                1 => prop::sample::select(vec![json!(now - 7200), json!(-1), json!("soon"), json!(1.5)]),
            ]
        };
        (
            prop_oneof![5 => "[a-z0-9-]{1,8}".prop_map(Value::from), 1 => json(vec!["sub"])],
            prop_oneof![5 => Just(Value::from(ISSUER)), 1 => text().prop_map(Value::from)],
            time(now),
            time(now + 600),
            prop::option::of(prop_oneof![time(now - 10), time(now + 7200)]),
            prop::option::of(prop_oneof![
                Just(json!("api")),
                Just(json!(["api", "web"])),
                Just(json!([1])),
            ]),
        )
            .prop_map(|(sub, iss, iat, exp, nbf, aud)| {
                let mut claims = Map::new();
                claims.insert("sub".into(), sub);
                claims.insert("iss".into(), iss);
                claims.insert("iat".into(), iat);
                claims.insert("exp".into(), exp);
                if let Some(nbf) = nbf {
                    claims.insert("nbf".into(), nbf);
                }
                if let Some(aud) = aud {
                    claims.insert("aud".into(), aud);
                }
                claims
            })
    }

    /// Keys the policy refuses, under the signer's kid or another, and entries that are
    /// not keys at all; each kid of every family's key types and curves.
    fn other() -> impl Strategy<Value = Value> {
        let rsa_1024 = {
            let key = EncodingKey::from_rsa_pem(keys::RSA_1024).expect("RSA 1024");
            serde_json::to_value(Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap()).unwrap()
        };
        let p256 = Signer::P256.jwk(None);
        let ed = Signer::Ed25519.jwk(None);
        let rsa = Signer::Rsa(Algorithm::RS256).jwk(None);
        let with = |mut jwk: Value, changes: Value| {
            for (k, v) in changes.as_object().unwrap() {
                jwk.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            jwk
        };
        let refused = vec![
            json!({ "kty": "oct", "k": "c2VjcmV0", "alg": "HS256" }),
            json!({ "kty": "oct", "k": "c2VjcmV0" }),
            with(rsa_1024, json!({})),
            json!({ "kty": "DSA", "p": "AA", "q": "AA", "g": "AA", "y": "AA" }),
            json!({ "kty": "EC", "crv": "secp256k1", "x": p256["x"], "y": p256["y"] }),
            json!({ "kty": "OKP", "crv": "X25519", "x": ed["x"] }),
            with(p256.clone(), json!({ "crv": "P-384" })),
            with(p256.clone(), json!({ "alg": "ES384" })),
            with(p256.clone(), json!({ "use": "enc" })),
            with(p256.clone(), json!({ "x": "AAAA" })),
            with(ed.clone(), json!({ "alg": "ES256" })),
            with(ed, json!({ "x": "AAAA" })),
            with(rsa.clone(), json!({ "alg": "HS256" })),
            with(rsa.clone(), json!({ "alg": "ES256" })),
            with(rsa, json!({ "n": "AQAB" })),
            json!({ "kty": "RSA" }),
            json!("not a key"),
            json!({}),
        ];
        let kid = prop::sample::select(vec![
            "idp-ed", "idp-p256", "idp-p384", "idp-rsa", "other", "x",
        ]);
        prop_oneof![
            4 => (prop::sample::select(refused), kid).prop_map(|(mut key, kid)| {
                if let Some(fields) = key.as_object_mut() {
                    fields.insert("kid".into(), Value::from(kid));
                }
                key
            }),
            1 => json(vec!["kty", "kid", "crv", "x", "n", "e", "alg", "use"]),
        ]
    }

    fn set() -> impl Strategy<Value = KeySet> {
        (
            prop_oneof![
                1 => Just(None),
                4 => Just(Some(None)),
                2 => prop::sample::select(vec!["EdDSA", "ES256", "ES384", "RS256", "PS256", "RS512", "HS256", "none"])
                    .prop_map(|alg| Some(Some(alg.to_string()))),
            ],
            prop::collection::vec(other(), 0..4),
        )
            .prop_map(|(signer, others)| KeySet { signer, others })
    }

    fn mutation() -> impl Strategy<Value = Mutation> {
        let alg = prop::sample::select(vec![
            "none", "HS256", "RS256", "PS256", "RS512", "ES256", "ES384", "ES512", "EdDSA", "",
        ])
        .prop_map(|alg| ("alg".to_string(), Some(Value::from(alg))));
        let kid = prop::sample::select(vec![
            "idp-ed", "idp-p256", "idp-p384", "idp-rsa", "other", "",
        ])
        .prop_map(|kid| ("kid".to_string(), Some(Value::from(kid))));
        let typ = prop::sample::select(vec!["jenny-key+jwt", "JWT", "at+jwt"])
            .prop_map(|typ| ("typ".to_string(), Some(Value::from(typ))));
        let claim = (
            prop::sample::select(vec!["sub", "iss", "exp", "nbf", "aud", "roles"]),
            prop::option::of(prop::sample::select(vec![
                json!("admin"),
                json!("https://evil.example"),
                json!(now() + 86_400),
                json!(["Admin"]),
            ])),
        )
            .prop_map(|(field, value)| Mutation::Claim(field.to_string(), value));
        prop_oneof![
            2 => Just(Mutation::Unchanged),
            3 => prop_oneof![alg, kid, typ].prop_map(|(f, v)| Mutation::Header(f, v)),
            2 => claim,
            2 => (any::<usize>(), any::<u8>()).prop_map(|(at, b)| Mutation::Byte(at, b)),
            1 => Just(Mutation::None),
            2 => (
                prop::sample::select(vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512]),
                any::<bool>(),
            )
                .prop_map(|(alg, whole)| Mutation::Hmac(alg, whole)),
            1 => Just(Mutation::Attacker),
        ]
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(96))]

        #[test]
        fn only_the_token_as_issued_verifies_against_an_accepted_key(
            signer in signer(),
            claims in claims(),
            set in set(),
            mutation in mutation(),
        ) {
            verify_token(signer, &claims, &set, &mutation);
        }
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(16))]

        #[test]
        fn a_signed_key_is_never_a_token(
            signer in crate::fuzzing::signed_key::strategy::family(),
            owner in "[a-z0-9-]{1,8}",
        ) {
            signed_key_as_token(signer, &owner);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        let now = now();
        let claims: Map<String, Value> = serde_json::from_value(json!({
            "sub": "ada", "iss": ISSUER, "iat": now, "exp": now + 600,
        }))
        .unwrap();
        let published = KeySet {
            signer: Some(None),
            others: vec![],
        };
        for signer in [Signer::Ed25519, Signer::P256, Signer::Rsa(Algorithm::PS256)] {
            for mutation in [
                Mutation::Unchanged,
                Mutation::None,
                Mutation::Hmac(Algorithm::HS256, true),
                Mutation::Header("alg".into(), Some(json!("HS256"))),
                Mutation::Attacker,
            ] {
                verify_token(signer, &claims, &published, &mutation);
            }
        }
        // RS256 and PS256 on one key: each verifies only as declared.
        let declared = KeySet {
            signer: Some(Some("RS256".into())),
            others: vec![],
        };
        verify_token(
            Signer::Rsa(Algorithm::PS256),
            &claims,
            &declared,
            &Mutation::Unchanged,
        );
        verify_token(
            Signer::Rsa(Algorithm::RS256),
            &claims,
            &declared,
            &Mutation::Unchanged,
        );
        signed_key_as_token(Family::Ed25519, "u-1");
        assert!(acceptable(&Signer::P384.jwk(Some("ES384"))));
        assert!(!acceptable(&Signer::P384.jwk(Some("ES256"))));
    }
}
