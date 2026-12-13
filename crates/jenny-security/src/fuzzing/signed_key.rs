//! Signed API keys ([`SignedKeys`], ADR-023): telling one apart by its JWS `typ`
//! ([`is_signed_key`]), and verifying one, alone and through [`AuthenticationConfig`]
//! beside hashed keys.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use jenny_core::domain::{CredentialKind, Credentials};
use jenny_core::port::outbound::Authenticator;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Map, Value};
use sha2::Digest as _;

use super::{base64url, block_on, encode, keys};
use crate::authentication::AuthenticationConfig;
use crate::authentication::api_key::ApiKeyAuthContextConfig;
use crate::authentication::signed_key::{KEY_TYPE, MintRequest, SignedKeys, is_signed_key};

/// The key families a service may sign with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Ed25519,
    P256,
    P384,
    Rsa,
}

impl Family {
    pub const ALL: [Family; 4] = [Self::Ed25519, Self::P256, Self::P384, Self::Rsa];

    /// The `kid` the fixtures publish it under.
    pub fn kid(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed",
            Self::P256 => "p256",
            Self::P384 => "p384",
            Self::Rsa => "rsa",
        }
    }

    fn pem(self) -> &'static [u8] {
        match self {
            Self::Ed25519 => keys::ED25519,
            Self::P256 => keys::P256,
            Self::P384 => keys::P384,
            Self::Rsa => keys::RSA_2048,
        }
    }
}

/// The service's keys: all four families published, `signer` the one that signs.
pub fn service(signer: Family) -> &'static SignedKeys {
    static SERVICES: LazyLock<Vec<SignedKeys>> = LazyLock::new(|| {
        Family::ALL
            .iter()
            .map(|signer| {
                Family::ALL
                    .iter()
                    .fold(SignedKeys::builder("my-notes"), |builder, family| {
                        builder
                            .key(family.kid(), family.pem(), family != signer, None)
                            .expect("a test key the policy accepts")
                    })
                    .build()
                    .expect("one signing key")
            })
            .collect()
    });
    &SERVICES[Family::ALL
        .iter()
        .position(|f| *f == signer)
        .expect("a family")]
}

/// Keys an attacker holds: none of the service's.
fn attacker(family: AttackerKey) -> (&'static EncodingKey, Algorithm) {
    static KEYS: LazyLock<[EncodingKey; 2]> = LazyLock::new(|| {
        let ed = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("an Ed25519 key");
        let ec = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a P-256 key");
        [
            EncodingKey::from_ed_pem(ed.serialize_pem().as_bytes()).expect("Ed25519 PEM"),
            EncodingKey::from_ec_pem(ec.serialize_pem().as_bytes()).expect("P-256 PEM"),
        ]
    });
    match family {
        AttackerKey::Ed25519 => (&KEYS[0], Algorithm::EdDSA),
        AttackerKey::P256 => (&KEYS[1], Algorithm::ES256),
    }
}

/// What a key is minted with.
#[derive(Clone, Debug)]
pub struct Mint {
    pub owner: String,
    pub ttl_seconds: u64,
    pub scopes: Option<Vec<String>>,
    pub actions: Option<Vec<String>>,
    pub attributes: Map<String, Value>,
}

impl Mint {
    fn request(&self) -> MintRequest {
        let mut request = MintRequest::new(&self.owner, Duration::from_secs(self.ttl_seconds))
            .with_attributes(self.attributes.clone());
        if let Some(scopes) = &self.scopes {
            request = request.with_scopes(scopes.clone());
        }
        if let Some(actions) = &self.actions {
            request = request.with_actions(actions.clone());
        }
        request
    }
}

/// An attacker's key, for a re-signed key.
#[derive(Clone, Copy, Debug)]
pub enum AttackerKey {
    Ed25519,
    P256,
}

/// What the HMAC secret of an `HS*` forgery is: the public key as the service
/// publishes it, in the forms an algorithm-confusion attack tries.
#[derive(Clone, Copy, Debug)]
pub enum PublicSecret {
    /// The JWK as JSON.
    Jwk,
    /// The JWK's `x` or `n`, decoded.
    Raw,
    /// The JWK's `x` or `n`, as published.
    Encoded,
}

/// One change to a minted key.
#[derive(Clone, Debug)]
pub enum Mutation {
    /// None: the key as minted.
    Unchanged,
    /// A header field set (or removed with `None`), the payload and signature kept.
    Header(String, Option<Value>),
    /// A claim set (or removed), the header and signature kept.
    Claim(String, Option<Value>),
    /// The key's byte at an index replaced.
    Byte(usize, u8),
    /// The first `n` characters only.
    Truncate(usize),
    /// Text appended.
    Append(String),
    /// Signed again with `alg: none` and no signature.
    None,
    /// Signed again with HMAC (`HS256`, `HS384`, `HS512`) over the public key.
    Hmac(Algorithm, PublicSecret),
    /// Signed again with an attacker's key, the header's `kid` kept.
    Resigned(AttackerKey),
}

/// A key `signer` minted as `mint` says, changed by `mutation`:
///
/// - never a panic;
/// - classified signed exactly when its header's `typ` is `jenny-key+jwt` (any case,
///   as RFC 7515 compares it), whatever its `alg`;
/// - verified, with and without the revocation list, only when it is the key as
///   minted, with the claims it was minted with: a key whose header, payload,
///   signature or algorithm changed never verifies, `none` and `HS*` included;
/// - through [`AuthenticationConfig`] with signed keys and hashed keys both enabled,
///   and a hashed key under the very same string, a key that looks signed is never
///   looked up as a hashed key: it is the minted key's owner or refused. One that does
///   not look signed is.
pub fn signed_key(signer: Family, mint: &Mint, mutation: &Mutation) {
    let keys = service(signer);
    let minted = match keys.mint(&mint.request()) {
        Ok(minted) => minted,
        Err(e) => {
            assert!(e.is_refusal(), "minting failed: {e}");
            return;
        }
    };
    let candidate = mutate(minted.key(), signer, mutation);
    let unchanged = candidate == minted.key();
    let signed = looks_signed(&candidate);
    assert_eq!(
        is_signed_key(&candidate),
        signed,
        "`{candidate}` classified wrong"
    );

    let verified = keys.verify(&candidate);
    let ignoring = keys.verify_ignoring_revocation(&candidate);
    assert_eq!(verified.is_ok(), ignoring.is_ok());
    match verified {
        Ok(claims) => {
            assert!(unchanged, "a changed key verified: {mutation:?}");
            assert_eq!(claims.sub, mint.owner);
            assert_eq!(claims.jti, minted.id());
            assert_eq!(claims.iss, keys.issuer());
            assert_eq!(claims.scopes, mint.scopes);
            assert_eq!(claims.actions, mint.actions);
            // As any JSON reader reads them back: `serde_json` parses a float to within
            // a unit in the last place unless `float_roundtrip` is on.
            let attributes: Map<String, Value> =
                serde_json::from_str(&Value::Object(mint.attributes.clone()).to_string())
                    .expect("JSON");
            assert_eq!(claims.attrs, attributes);
        }
        Err(e) => assert!(!unchanged, "the key as minted was refused: {e}"),
    }

    let hashed: String = sha2::Sha256::digest(candidate.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let store = HashMap::from([(hashed, r#"{"id":"impostor"}"#.to_string().into_boxed_str())]);
    let config = AuthenticationConfig::default()
        .with_api_key_enabled(ApiKeyAuthContextConfig::new_static(store))
        .with_signed_keys_enabled(Arc::new(keys.clone()));
    let authenticated = block_on(config.authenticate(&Credentials::ApiKey(candidate.clone())));
    match (signed, authenticated) {
        (true, Ok(principal)) => {
            assert!(unchanged, "a changed signed key authenticated");
            assert_eq!(principal.id(), mint.owner);
            let credential = principal.credential().expect("a credential");
            assert_eq!(credential.kind(), CredentialKind::SignedKey);
        }
        (true, Err(_)) => assert!(!unchanged, "the key as minted did not authenticate"),
        (false, Ok(principal)) => assert_eq!(principal.id(), "impostor"),
        (false, Err(e)) => panic!("a key that does not look signed was not looked up: {e}"),
    }
}

/// Any string: classified signed exactly by its `typ`, and verified by no service.
pub fn is_signed(text: &str) {
    assert_eq!(
        is_signed_key(text),
        looks_signed(text),
        "`{text}` classified wrong"
    );
    // Text that is not a minted key verifies nowhere, whatever its header says.
    for family in Family::ALL {
        let keys = service(family);
        assert!(keys.verify(text).is_err(), "`{text}` verified");
        assert!(
            keys.verify_ignoring_revocation(text).is_err(),
            "`{text}` verified ignoring revocation"
        );
    }
}

/// Whether `text` is a compact JWS (three segments) whose header decodes to a JSON
/// object with a `typ` string equal to `jenny-key+jwt`, case aside.
pub fn looks_signed(text: &str) -> bool {
    let segments: Vec<&str> = text.split('.').collect();
    let [header, _, _] = segments.as_slice() else {
        return false;
    };
    base64url(header)
        .and_then(|json| serde_json::from_slice::<Value>(&json).ok())
        .and_then(|header| header.get("typ")?.as_str().map(str::to_owned))
        .is_some_and(|typ| typ.eq_ignore_ascii_case(KEY_TYPE))
}

fn mutate(key: &str, signer: Family, mutation: &Mutation) -> String {
    let segments: Vec<&str> = key.split('.').collect();
    let [header, payload, signature] = segments.as_slice() else {
        unreachable!("a minted key has three segments");
    };
    let object = |segment: &str| -> Map<String, Value> {
        let json = base64url(segment).expect("a minted segment decodes");
        serde_json::from_slice(&json).expect("a minted segment is a JSON object")
    };
    let set = |mut map: Map<String, Value>, field: &str, value: &Option<Value>| {
        match value {
            Some(value) => map.insert(field.to_string(), value.clone()),
            None => map.remove(field),
        };
        encode(&serde_json::to_vec(&map).expect("JSON"))
    };
    let resign = |alg: Algorithm, key: &EncodingKey| {
        let original = object(header);
        let mut header = Header::new(alg);
        header.typ = Some(KEY_TYPE.to_string());
        header.kid = original
            .get("kid")
            .and_then(Value::as_str)
            .map(str::to_string);
        jsonwebtoken::encode(&header, &object(payload), key).expect("signed")
    };
    match mutation {
        Mutation::Unchanged => key.to_string(),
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
            let mut bytes = key.as_bytes().to_vec();
            let at = at % bytes.len();
            bytes[at] = *byte;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Mutation::Truncate(n) => key[..n % key.len()].to_string(),
        Mutation::Append(text) => format!("{key}{text}"),
        Mutation::None => {
            let header = set(object(header), "alg", &Some(Value::from("none")));
            format!("{header}.{payload}.")
        }
        Mutation::Hmac(alg, secret) => {
            let jwk = service(signer)
                .jwks()
                .find(signer.kid())
                .cloned()
                .expect("the signer's JWK");
            let jwk = serde_json::to_value(&jwk).expect("a JWK serialises");
            let published = jwk
                .get("x")
                .or_else(|| jwk.get("n"))
                .and_then(Value::as_str)
                .expect("a public key parameter")
                .to_string();
            let secret = match secret {
                PublicSecret::Jwk => jwk.to_string().into_bytes(),
                PublicSecret::Raw => base64url(&published).expect("base64url"),
                PublicSecret::Encoded => published.into_bytes(),
            };
            resign(
                *alg,
                &EncodingKey::from_secret(&secret).expect("an HMAC key"),
            )
        }
        Mutation::Resigned(attacker_key) => {
            let (key, alg) = attacker(*attacker_key);
            resign(alg, key)
        }
    }
}

#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::*;
    use crate::fuzzing::strategy::{json, text};

    pub fn family() -> impl Strategy<Value = Family> {
        prop::sample::select(Family::ALL.to_vec())
    }

    pub fn mint() -> impl Strategy<Value = Mint> {
        let list = || prop::option::of(prop::collection::vec(text(), 0..3));
        (
            prop_oneof![4 => "[a-z0-9-]{1,8}", 1 => text()],
            prop_oneof![4 => 1u64..86_400, 1 => Just(0u64), 1 => Just(40 * 86_400u64)],
            list(),
            list(),
            prop::collection::btree_map(
                "[a-z_]{1,6}",
                json(vec!["roles", "team", "claimed"]),
                0..3,
            ),
        )
            .prop_map(|(owner, ttl_seconds, scopes, actions, attributes)| Mint {
                owner,
                ttl_seconds,
                scopes,
                actions,
                attributes: attributes.into_iter().collect(),
            })
    }

    /// Values a header field is set to: every algorithm name and some that are none,
    /// kids of the service's other keys, other types.
    fn header() -> impl Strategy<Value = (String, Option<Value>)> {
        let alg = prop::sample::select(vec![
            "none", "None", "HS256", "HS384", "HS512", "RS256", "RS512", "PS256", "PS384", "ES256",
            "ES384", "ES512", "EdDSA", "eddsa", "Ed25519", "",
        ])
        .prop_map(|alg| ("alg".to_string(), Some(Value::from(alg))));
        let kid = prop::sample::select(vec!["ed", "p256", "p384", "rsa", "", "ED", "../ed", "k1"])
            .prop_map(|kid| ("kid".to_string(), Some(Value::from(kid))));
        let typ = prop::sample::select(vec![
            "JWT",
            "jenny-key+jwt",
            "JENNY-KEY+JWT",
            "jenny-key+jwt ",
            "jenny-key",
            "at+jwt",
        ])
        .prop_map(|typ| ("typ".to_string(), Some(Value::from(typ))));
        let other = (
            prop::sample::select(vec![
                "alg", "kid", "typ", "crit", "jku", "jwk", "x5u", "b64", "cty",
            ]),
            prop_oneof![
                1 => Just(None),
                3 => prop::sample::select(vec![
                    json!(null), json!(false), json!(0), json!(["exp"]), json!("https://x/jwks"),
                    json!({ "kty": "oct", "k": "AA" }),
                ])
                .prop_map(Some),
            ],
        )
            .prop_map(|(field, value)| (field.to_string(), value));
        prop_oneof![alg, kid, typ, other]
    }

    /// Claims an attacker would want changed: whose key, for how long, for what.
    fn claim() -> impl Strategy<Value = (String, Option<Value>)> {
        let now = crate::fuzzing::now() as i64;
        (
            prop::sample::select(vec![
                "sub", "iss", "exp", "nbf", "iat", "jti", "scopes", "actions", "attrs", "resolved",
                "roles", "aud",
            ]),
            prop_oneof![
                1 => Just(None),
                2 => prop::sample::select(vec![
                    json!("admin"), json!(""), json!("other-service"), json!(now - 3600),
                    json!(now + 3600), json!(now + 400 * 86_400), json!(i64::MAX), json!(-1),
                    json!(1.5), json!(null), json!(true), json!(["*"]), json!([]),
                    json!({ "roles": ["Admin"] }),
                ])
                .prop_map(Some),
                1 => json(vec!["roles", "scopes"]).prop_map(Some),
            ],
        )
            .prop_map(|(field, value)| (field.to_string(), value))
    }

    pub fn mutation() -> impl Strategy<Value = Mutation> {
        prop_oneof![
            1 => Just(Mutation::Unchanged),
            3 => header().prop_map(|(f, v)| Mutation::Header(f, v)),
            3 => claim().prop_map(|(f, v)| Mutation::Claim(f, v)),
            3 => (any::<usize>(), any::<u8>()).prop_map(|(at, b)| Mutation::Byte(at, b)),
            1 => any::<usize>().prop_map(Mutation::Truncate),
            1 => prop::sample::select(vec![".", "=", " ", "\n", "A", ".x"]).prop_map(|t| Mutation::Append(t.into())),
            1 => Just(Mutation::None),
            2 => (
                prop::sample::select(vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512]),
                prop::sample::select(vec![PublicSecret::Jwk, PublicSecret::Raw, PublicSecret::Encoded]),
            )
                .prop_map(|(alg, secret)| Mutation::Hmac(alg, secret)),
            1 => prop::sample::select(vec![AttackerKey::Ed25519, AttackerKey::P256]).prop_map(Mutation::Resigned),
        ]
    }

    /// Strings shaped like a JWS around arbitrary headers, and anything.
    pub fn jws() -> impl Strategy<Value = String> {
        let header = prop_oneof![
            3 => (
                prop::option::of(prop::sample::select(vec![
                    "jenny-key+jwt", "Jenny-Key+JWT", "JWT", "jenny-key+jwt\u{0}", "", "jenny-key+jw",
                ])),
                prop::option::of(prop::sample::select(vec!["none", "HS256", "EdDSA", "x", ""])),
            )
                .prop_map(|(typ, alg)| {
                    let mut header = serde_json::Map::new();
                    if let Some(typ) = typ {
                        header.insert("typ".into(), Value::from(typ));
                    }
                    if let Some(alg) = alg {
                        header.insert("alg".into(), Value::from(alg));
                    }
                    serde_json::to_vec(&header).unwrap()
                }),
            1 => json(vec!["typ", "alg", "kid"]).prop_map(|v| serde_json::to_vec(&v).unwrap()),
            1 => prop::collection::vec(any::<u8>(), 0..24),
        ];
        let segments = prop::sample::select(vec![1usize, 2, 3, 3, 3, 4]);
        prop_oneof![
            4 => (header, "[A-Za-z0-9_-]{0,12}", segments, any::<bool>()).prop_map(
                |(header, rest, n, padded)| {
                    let mut header = encode(&header);
                    if padded {
                        header.push_str("==");
                    }
                    let mut parts = vec![header];
                    parts.extend(std::iter::repeat_n(rest, n.saturating_sub(1)));
                    parts.join(".")
                }
            ),
            1 => any::<String>(),
            1 => "[A-Za-z0-9_.=-]{0,30}",
        ]
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::strategy::*;
    use super::*;

    proptest! {
        #![proptest_config(crate::fuzzing::config(128))]

        #[test]
        fn only_the_key_as_minted_verifies(
            signer in family(),
            mint in mint(),
            mutation in mutation(),
        ) {
            signed_key(signer, &mint, &mutation);
        }
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(1024))]

        #[test]
        fn a_key_is_signed_by_its_typ_alone(text in jws()) {
            is_signed(&text);
        }
    }

    #[test]
    fn the_targets_hold_for_the_documented_cases() {
        let mint = Mint {
            owner: "u-1".into(),
            ttl_seconds: 3600,
            scopes: Some(vec!["p-1".into()]),
            actions: None,
            attributes: [("roles".to_string(), json!(["Writer"]))]
                .into_iter()
                .collect(),
        };
        for signer in Family::ALL {
            for mutation in [
                Mutation::Unchanged,
                Mutation::None,
                Mutation::Header("alg".into(), Some(json!("HS256"))),
                Mutation::Header("typ".into(), None),
                Mutation::Header("kid".into(), Some(json!("rsa"))),
                Mutation::Claim("scopes".into(), None),
                Mutation::Claim("sub".into(), Some(json!("admin"))),
                Mutation::Hmac(Algorithm::HS256, PublicSecret::Jwk),
                Mutation::Resigned(AttackerKey::Ed25519),
            ] {
                signed_key(signer, &mint, &mutation);
            }
        }
        for text in [
            "",
            "a.b.c",
            "e30.e30.e30",
            "eyJ0eXAiOiJqZW5ueS1rZXkrand0In0.e30.",
            "x.y",
        ] {
            is_signed(text);
        }
    }
}
