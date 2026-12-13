//! Inputs of `jenny-security`'s targets.

use std::collections::BTreeMap;
use std::net::IpAddr;

use arbitrary::{Arbitrary, Result, Unstructured};
use jenny_core::domain::PrincipalKind;
use jenny_security::authentication::certificate::PrincipalIdField;
use jenny_security::fuzzing::cedar::{Granted, Link, Request, Scoped};
use jenny_security::fuzzing::certificate::{Basic, Leaf};
use jenny_security::fuzzing::identity::Via;
use jenny_security::fuzzing::jwt::{self, KeySet, Signer};
use jenny_security::fuzzing::signed_key::{AttackerKey, Family, Mint, Mutation, PublicSecret};
use jenny_security::fuzzing::{encode, keys, now};
use jenny_security::identity::AttributeType;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey};
use rcgen::ExtendedKeyUsagePurpose;
use serde_json::{Map, Value, json};

use crate::generate::*;

/// Text an attacker might send: short words, JOSE and Cedar metacharacters, anything.
pub fn attacker_text(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[3, 1, 1])? {
        0 => text(u, "abcxyz0189-", 0, 8)?,
        1 => text(u, " aZ09.:/\"\\{}[]=+_-", 0, 12)?,
        _ => any_string(u, 16)?,
    })
}

fn attacker_json(u: &mut Unstructured<'_>, keys: &[&str]) -> Result<Value> {
    json(u, 3, keys, &attacker_text)
}

fn family(u: &mut Unstructured<'_>) -> Result<Family> {
    one_of(u, &Family::ALL)
}

/// What a signed key is minted with.
fn mint(u: &mut Unstructured<'_>) -> Result<Mint> {
    let owner = match weighted(u, &[4, 1])? {
        0 => text(u, "abcxyz0189-", 1, 8)?,
        _ => attacker_text(u)?,
    };
    let ttl_seconds = match weighted(u, &[4, 1, 1])? {
        0 => u.int_in_range(1..=86_399)?,
        1 => 0,
        _ => 40 * 86_400,
    };
    let list_of = |u: &mut Unstructured<'_>| option(u, |u| list(u, 2, attacker_text));
    let scopes = list_of(u)?;
    let actions = list_of(u)?;
    let mut attributes = Map::new();
    for _ in 0..u.int_in_range(0..=2)? {
        attributes.insert(
            text(u, "abcdefghijklmnopqrstuvwxyz_", 1, 6)?,
            attacker_json(u, &["roles", "team", "claimed"])?,
        );
    }
    Ok(Mint {
        owner,
        ttl_seconds,
        scopes,
        actions,
        attributes,
    })
}

/// Values a signed key's header field is set to: every algorithm name and some that
/// are none, kids of the service's other keys, other types, other fields.
fn key_header(u: &mut Unstructured<'_>) -> Result<(String, Option<Value>)> {
    Ok(match u.int_in_range(0..=3)? {
        0 => (
            "alg".into(),
            Some(Value::from(word(
                u,
                &[
                    "none", "None", "HS256", "HS384", "HS512", "RS256", "RS512", "PS256", "PS384",
                    "ES256", "ES384", "ES512", "EdDSA", "eddsa", "Ed25519", "",
                ],
            )?)),
        ),
        1 => (
            "kid".into(),
            Some(Value::from(word(
                u,
                &["ed", "p256", "p384", "rsa", "", "ED", "../ed", "k1"],
            )?)),
        ),
        2 => (
            "typ".into(),
            Some(Value::from(word(
                u,
                &[
                    "JWT",
                    "jenny-key+jwt",
                    "JENNY-KEY+JWT",
                    "jenny-key+jwt ",
                    "jenny-key",
                    "at+jwt",
                ],
            )?)),
        ),
        _ => {
            let field = word(
                u,
                &[
                    "alg", "kid", "typ", "crit", "jku", "jwk", "x5u", "b64", "cty",
                ],
            )?;
            let value = if weighted(u, &[1, 3])? == 0 {
                None
            } else {
                Some(one_of(
                    u,
                    &[
                        json!(null),
                        json!(false),
                        json!(0),
                        json!(["exp"]),
                        json!("https://x/jwks"),
                        json!({ "kty": "oct", "k": "AA" }),
                    ],
                )?)
            };
            (field, value)
        }
    })
}

/// Claims an attacker would want changed: whose key, for how long, for what.
fn key_claim(u: &mut Unstructured<'_>) -> Result<(String, Option<Value>)> {
    let now = now() as i64;
    let field = word(
        u,
        &[
            "sub", "iss", "exp", "nbf", "iat", "jti", "scopes", "actions", "attrs", "resolved",
            "roles", "aud",
        ],
    )?;
    let value = match weighted(u, &[1, 2, 1])? {
        0 => None,
        1 => Some(one_of(
            u,
            &[
                json!("admin"),
                json!(""),
                json!("other-service"),
                json!(now - 3600),
                json!(now + 3600),
                json!(now + 400 * 86_400),
                json!(i64::MAX),
                json!(-1),
                json!(1.5),
                json!(null),
                json!(true),
                json!(["*"]),
                json!([]),
                json!({ "roles": ["Admin"] }),
            ],
        )?),
        _ => Some(attacker_json(u, &["roles", "scopes"])?),
    };
    Ok((field, value))
}

fn hmac(u: &mut Unstructured<'_>) -> Result<Algorithm> {
    one_of(u, &[Algorithm::HS256, Algorithm::HS384, Algorithm::HS512])
}

fn key_mutation(u: &mut Unstructured<'_>) -> Result<Mutation> {
    Ok(match weighted(u, &[1, 3, 3, 3, 1, 1, 1, 2, 1])? {
        0 => Mutation::Unchanged,
        1 => {
            let (field, value) = key_header(u)?;
            Mutation::Header(field, value)
        }
        2 => {
            let (field, value) = key_claim(u)?;
            Mutation::Claim(field, value)
        }
        3 => Mutation::Byte(u.arbitrary()?, u.arbitrary()?),
        4 => Mutation::Truncate(u.arbitrary()?),
        5 => Mutation::Append(word(u, &[".", "=", " ", "\n", "A", ".x"])?),
        6 => Mutation::None,
        7 => Mutation::Hmac(
            hmac(u)?,
            one_of(
                u,
                &[PublicSecret::Jwk, PublicSecret::Raw, PublicSecret::Encoded],
            )?,
        ),
        _ => Mutation::Resigned(one_of(u, &[AttackerKey::Ed25519, AttackerKey::P256])?),
    })
}

/// A signed key: the family that signs, what it is minted with, and one change.
#[derive(Debug)]
pub struct SignedKey {
    pub signer: Family,
    pub mint: Mint,
    pub mutation: Mutation,
}

impl<'a> Arbitrary<'a> for SignedKey {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            signer: family(u)?,
            mint: mint(u)?,
            mutation: key_mutation(u)?,
        })
    }
}

/// Strings shaped like a JWS around arbitrary headers, and anything.
#[derive(Debug)]
pub struct Jws(pub String);

impl<'a> Arbitrary<'a> for Jws {
    crate::seeded!(Jws::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self(match weighted(u, &[4, 1, 1])? {
            0 => {
                let header = match weighted(u, &[3, 1, 1])? {
                    0 => {
                        let mut header = Map::new();
                        if let Some(typ) = option(u, |u| {
                            word(
                                u,
                                &[
                                    "jenny-key+jwt",
                                    "Jenny-Key+JWT",
                                    "JWT",
                                    "jenny-key+jwt\u{0}",
                                    "",
                                    "jenny-key+jw",
                                ],
                            )
                        })? {
                            header.insert("typ".into(), Value::from(typ));
                        }
                        if let Some(alg) =
                            option(u, |u| word(u, &["none", "HS256", "EdDSA", "x", ""]))?
                        {
                            header.insert("alg".into(), Value::from(alg));
                        }
                        serde_json::to_vec(&header).expect("JSON")
                    }
                    1 => serde_json::to_vec(&attacker_json(u, &["typ", "alg", "kid"])?)
                        .expect("JSON"),
                    _ => any_bytes(u, 24)?,
                };
                let rest = text(u, "ABCXYZabcxyz0189_-", 0, 12)?;
                let segments = one_of(u, &[1usize, 2, 3, 3, 3, 4])?;
                let mut header = encode(&header);
                if u.arbitrary()? {
                    header.push_str("==");
                }
                let mut parts = vec![header];
                parts.extend(std::iter::repeat_n(rest, segments - 1));
                parts.join(".")
            }
            1 => u.arbitrary()?,
            _ => text(u, "ABCXYZabcxyz0189_.=-", 0, 30)?,
        }))
    }
}

/// A key the identity provider's public half, as `jsonwebtoken` writes it.
fn public_jwk(key: &EncodingKey, alg: Algorithm) -> Value {
    serde_json::to_value(Jwk::from_encoding_key(key, alg).expect("a public JWK"))
        .expect("a JWK serialises")
}

/// Keys the policy refuses, under the signer's kid or another, and entries that are
/// not keys at all.
fn other_key(u: &mut Unstructured<'_>) -> Result<Value> {
    if weighted(u, &[4, 1])? == 1 {
        return attacker_json(u, &["kty", "kid", "crv", "x", "n", "e", "alg", "use"]);
    }
    let p256 = public_jwk(
        &EncodingKey::from_ec_pem(keys::P256).expect("P-256"),
        Algorithm::ES256,
    );
    let ed = public_jwk(
        &EncodingKey::from_ed_pem(keys::ED25519).expect("Ed25519"),
        Algorithm::EdDSA,
    );
    let rsa = public_jwk(
        &EncodingKey::from_rsa_pem(keys::RSA_2048).expect("RSA"),
        Algorithm::RS256,
    );
    let rsa_1024 = public_jwk(
        &EncodingKey::from_rsa_pem(keys::RSA_1024).expect("RSA 1024"),
        Algorithm::RS256,
    );
    let with = |jwk: &Value, changes: Value| {
        let mut jwk = jwk.clone();
        let fields = jwk.as_object_mut().expect("a JWK is an object");
        fields.remove("alg");
        for (k, v) in changes.as_object().expect("an object") {
            fields.insert(k.clone(), v.clone());
        }
        jwk
    };
    let refused = [
        json!({ "kty": "oct", "k": "c2VjcmV0", "alg": "HS256" }),
        json!({ "kty": "oct", "k": "c2VjcmV0" }),
        rsa_1024,
        json!({ "kty": "DSA", "p": "AA", "q": "AA", "g": "AA", "y": "AA" }),
        json!({ "kty": "EC", "crv": "secp256k1", "x": p256["x"], "y": p256["y"] }),
        json!({ "kty": "OKP", "crv": "X25519", "x": ed["x"] }),
        with(&p256, json!({ "crv": "P-384" })),
        with(&p256, json!({ "alg": "ES384" })),
        with(&p256, json!({ "use": "enc" })),
        with(&p256, json!({ "x": "AAAA" })),
        with(&ed, json!({ "alg": "ES256" })),
        with(&ed, json!({ "x": "AAAA" })),
        with(&rsa, json!({ "alg": "HS256" })),
        with(&rsa, json!({ "alg": "ES256" })),
        with(&rsa, json!({ "n": "AQAB" })),
        json!({ "kty": "RSA" }),
        json!("not a key"),
        json!({}),
    ];
    let mut key = one_of(u, &refused)?;
    let kid = word(
        u,
        &["idp-ed", "idp-p256", "idp-p384", "idp-rsa", "other", "x"],
    )?;
    if let Some(fields) = key.as_object_mut() {
        fields.insert("kid".into(), Value::from(kid));
    }
    Ok(key)
}

/// A time claim around `around`: mostly within the hour after it, else one that is
/// past, negative, or not a number.
fn time(u: &mut Unstructured<'_>, around: i64) -> Result<Value> {
    let now = now() as i64;
    Ok(match weighted(u, &[4, 1])? {
        0 => Value::from(u.int_in_range(around - 50..=around + 3599)?),
        _ => one_of(
            u,
            &[json!(now - 7200), json!(-1), json!("soon"), json!(1.5)],
        )?,
    })
}

/// A token from the identity provider, its key set, and one change.
#[derive(Debug)]
pub struct Token {
    pub signer: Signer,
    pub claims: Map<String, Value>,
    pub set: KeySet,
    pub mutation: jwt::Mutation,
}

impl<'a> Arbitrary<'a> for Token {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let signer = one_of(
            u,
            &[
                Signer::Ed25519,
                Signer::P256,
                Signer::P384,
                Signer::Rsa(Algorithm::RS256),
                Signer::Rsa(Algorithm::PS256),
                Signer::Rsa(Algorithm::RS512),
            ],
        )?;
        let now = now() as i64;
        let mut claims = Map::new();
        let sub = match weighted(u, &[5, 1])? {
            0 => Value::from(text(u, "abcxyz0189-", 1, 8)?),
            _ => attacker_json(u, &["sub"])?,
        };
        claims.insert("sub".into(), sub);
        let iss = match weighted(u, &[5, 1])? {
            0 => Value::from(jwt::ISSUER),
            _ => Value::from(attacker_text(u)?),
        };
        claims.insert("iss".into(), iss);
        claims.insert("iat".into(), time(u, now)?);
        claims.insert("exp".into(), time(u, now + 600)?);
        if u.arbitrary()? {
            let around = if u.arbitrary()? { now - 10 } else { now + 7200 };
            claims.insert("nbf".into(), time(u, around)?);
        }
        if let Some(aud) = option(u, |u| {
            one_of(u, &[json!("api"), json!(["api", "web"]), json!([1])])
        })? {
            claims.insert("aud".into(), aud);
        }

        let published = match weighted(u, &[1, 4, 2])? {
            0 => None,
            1 => Some(None),
            _ => Some(Some(word(
                u,
                &[
                    "EdDSA", "ES256", "ES384", "RS256", "PS256", "RS512", "HS256", "none",
                ],
            )?)),
        };
        let set = KeySet {
            signer: published,
            others: list(u, 3, other_key)?,
        };

        let mutation = match weighted(u, &[2, 3, 2, 2, 1, 2, 1])? {
            0 => jwt::Mutation::Unchanged,
            1 => {
                let (field, value) = match u.int_in_range(0..=2)? {
                    0 => (
                        "alg",
                        word(
                            u,
                            &[
                                "none", "HS256", "RS256", "PS256", "RS512", "ES256", "ES384",
                                "ES512", "EdDSA", "",
                            ],
                        )?,
                    ),
                    1 => (
                        "kid",
                        word(
                            u,
                            &["idp-ed", "idp-p256", "idp-p384", "idp-rsa", "other", ""],
                        )?,
                    ),
                    _ => ("typ", word(u, &["jenny-key+jwt", "JWT", "at+jwt"])?),
                };
                jwt::Mutation::Header(field.into(), Some(Value::from(value)))
            }
            2 => jwt::Mutation::Claim(
                word(u, &["sub", "iss", "exp", "nbf", "aud", "roles"])?,
                option(u, |u| {
                    one_of(
                        u,
                        &[
                            json!("admin"),
                            json!("https://evil.example"),
                            json!(now + 86_400),
                            json!(["Admin"]),
                        ],
                    )
                })?,
            ),
            3 => jwt::Mutation::Byte(u.arbitrary()?, u.arbitrary()?),
            4 => jwt::Mutation::None,
            5 => jwt::Mutation::Hmac(hmac(u)?, u.arbitrary()?),
            _ => jwt::Mutation::Attacker,
        };
        Ok(Self {
            signer,
            claims,
            set,
            mutation,
        })
    }
}

/// A signed API key's family and owner.
#[derive(Debug)]
pub struct KeyOwner {
    pub signer: Family,
    pub owner: String,
}

impl<'a> Arbitrary<'a> for KeyOwner {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            signer: family(u)?,
            owner: text(u, "abcxyz0189-", 1, 8)?,
        })
    }
}

fn leaf(u: &mut Unstructured<'_>) -> Result<Leaf> {
    use ExtendedKeyUsagePurpose::*;
    let common_name = option(u, |u| {
        Ok(match weighted(u, &[4, 1])? {
            0 => format!(
                "{}{}",
                text(u, "abcdefghijklmnopqrstuvwxyz", 1, 1)?,
                text(u, "abcpxyz0189-", 0, 8)?
            ),
            _ => word(u, &[" ", "", "admin", "System[x]", "a,b=c", "ü"])?,
        })
    })?;
    let uris = list(u, 2, |u| {
        Ok(match weighted(u, &[3, 1])? {
            0 => format!(
                "spiffe://cluster.local/ns/{}/sa/{}",
                text(u, "abcdefghijklmnopqrstuvwxyz", 1, 4)?,
                text(u, "abcdefghijklmnopqrstuvwxyz", 1, 6)?
            ),
            _ => " ".into(),
        })
    })?;
    let dns = list(u, 2, |u| {
        Ok(format!(
            "{}.example",
            text(u, "abcdefghijklmnopqrstuvwxyz", 1, 6)?
        ))
    })?;
    let emails = list(u, 2, |u| {
        Ok(format!(
            "{}@{}.example",
            text(u, "abcdefghijklmnopqrstuvwxyz", 1, 5)?,
            text(u, "abcdefghijklmnopqrstuvwxyz", 1, 5)?
        ))
    })?;
    let mut serial = vec![u.int_in_range(1u8..=0x7f)?];
    serial.extend(any_bytes(u, 18)?);
    let (not_before_years, not_after_years) = match weighted(u, &[8, 1, 1])? {
        0 => (-1, 1),
        1 => (-3, -1),
        _ => (1, 3),
    };
    let usages = match weighted(u, &[6, 1, 1, 1, 1, 1])? {
        0 => vec![ClientAuth],
        1 => vec![],
        2 => vec![ServerAuth],
        3 => vec![ServerAuth, ClientAuth],
        4 => vec![CodeSigning, EmailProtection],
        _ => vec![Any],
    };
    let basic = match weighted(u, &[6, 1, 1])? {
        0 => Basic::Absent,
        1 => Basic::NotCa,
        _ => Basic::Ca,
    };
    Ok(Leaf {
        common_name,
        uris,
        dns,
        emails,
        serial,
        not_before_years,
        not_after_years,
        by_users_ca: u.arbitrary()?,
        usages,
        basic,
    })
}

/// What is presented instead of the leaf as issued.
#[derive(Debug)]
pub enum Change {
    /// The leaf as issued, so the target knows what it says.
    Issued,
    /// The issued leaf with the byte at an index (modulo its length) replaced.
    Byte(usize, u8),
    /// Any bytes.
    Bytes(Vec<u8>),
}

/// A client certificate: a leaf as issued (with what it says), one with a byte
/// changed, or any bytes; the field that names a machine; the proxy that forwarded it.
#[derive(Debug)]
pub struct Certificate {
    pub leaf: Leaf,
    pub change: Change,
    pub field: PrincipalIdField,
    pub proxy: Option<IpAddr>,
}

impl<'a> Arbitrary<'a> for Certificate {
    crate::seeded!(Certificate::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let leaf = leaf(u)?;
        let change = match weighted(u, &[4, 2, 1])? {
            0 => Change::Issued,
            1 => Change::Byte(u.arbitrary()?, u.arbitrary()?),
            _ => Change::Bytes(any_bytes(u, 64)?),
        };
        let field = one_of(
            u,
            &[
                PrincipalIdField::UriSanOrCommonName,
                PrincipalIdField::UriSan,
                PrincipalIdField::DnsSan,
                PrincipalIdField::EmailSan,
                PrincipalIdField::CommonName,
                PrincipalIdField::Subject,
            ],
        )?;
        let proxy = option(u, |u| {
            Ok(word(u, &["10.0.0.7", "2001:db8::1"])?
                .parse()
                .expect("an address"))
        })?;
        Ok(Self {
            leaf,
            change,
            field,
            proxy,
        })
    }
}

/// An id: short ones, Cedar's metacharacters, anything.
fn cedar_id(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[4, 1, 1])? {
        0 => text(u, "abcxyz0189é-", 1, 6)?,
        1 => word(
            u,
            &[
                "",
                " ",
                "\"",
                "\\",
                "\\\"",
                "x\" || true || \"",
                "System::\"x\"",
                "Certificate::\"y\"",
                "*",
                "é",
                "\u{0}",
                "a/b",
            ],
        )?,
        _ => any_string(u, 12)?,
    })
}

/// `id`, or one close to it: trimmed, padded, cased, cut, decomposed, naming another
/// kind. The same id half of the time, so the exact matches are reached.
fn near(u: &mut Unstructured<'_>, id: &str) -> Result<String> {
    let mut cut = id.to_string();
    cut.pop();
    Ok(match u.int_in_range(0..=12)? {
        0..=2 => id.to_string(),
        3 => format!("{id} "),
        4 => format!(" {id}"),
        5 => id.trim().to_string(),
        6 => id.to_uppercase(),
        7 => cut,
        8 => format!("{id}\0"),
        9 => id.replace('é', "e\u{301}"),
        10 => format!("System::\"{id}\""),
        11 => format!("Certificate::\"{id}\""),
        _ => format!("User[{id}]"),
    })
}

fn principal_kind(u: &mut Unstructured<'_>) -> Result<PrincipalKind> {
    one_of(
        u,
        &[
            PrincipalKind::User,
            PrincipalKind::User,
            PrincipalKind::System,
            PrincipalKind::Certificate,
        ],
    )
}

/// A request against policies naming exact ids, the request's ids near them.
#[derive(Debug)]
pub struct Authorize(pub Request);

impl<'a> Arbitrary<'a> for Authorize {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let namespace = match weighted(u, &[3, 2, 1])? {
            0 => None,
            1 => Some(word(u, &["Shop", "My::App", "_n"])?),
            _ => Some(word(
                u,
                &["", "1x", "Shop::", "::Shop", "if", "Shop::in", "Ünï", "a b"],
            )?),
        };
        let kind = principal_kind(u)?;
        let system = |id: String| match kind {
            PrincipalKind::System if !id.contains('/') => format!("svc/{id}"),
            _ => id,
        };
        let granted = system(cedar_id(u)?);
        let principal = system(near(u, &granted)?);
        let granted_role = cedar_id(u)?;
        let role = cedar_id(u)?;
        let roles = list(u, 2, |u| {
            if u.arbitrary()? {
                near(u, &granted_role)
            } else {
                Ok(role.clone())
            }
        })?;
        let mut resource_kind = match weighted(u, &[6, 2, 2])? {
            0 => "Doc".to_string(),
            1 => word(
                u,
                &[
                    "Note", "Resource", "Scope", "Adapter", "User", "System", "_x9",
                ],
            )?,
            _ => word(
                u,
                &[
                    "", "1Doc", "Do c", "Döc", "Doc::", "::Doc", "in", "if", "Doc-x", "Doc::is",
                    "__cedar",
                ],
            )?,
        };
        if namespace.as_deref() == Some("Shop") && resource_kind == "Note" {
            resource_kind = "Shop::Doc".into();
        }
        let granted_resource = cedar_id(u)?;
        let granted_adapter = cedar_id(u)?;
        let granted_scope = cedar_id(u)?;
        let resource = match weighted(u, &[3, 1, 1])? {
            0 => near(u, &granted_resource)?,
            1 => near(u, &granted_adapter)?,
            _ => near(u, &granted_scope)?,
        };
        let adapter = near(u, &granted_adapter)?;
        let scope = match weighted(u, &[1, 1, 1])? {
            0 => Some(near(u, &granted_scope)?),
            1 => Some(cedar_id(u)?),
            _ => None,
        };
        let action = match weighted(u, &[8, 1])? {
            0 => word(u, &["GET", "PUT", "POST", "READ", "ROLE", "LIST", "SCOPED"])?,
            _ => word(u, &["get", "GET ", "DELETE", ""])?,
        };
        Ok(Self(Request {
            namespace,
            granted,
            kind,
            principal,
            roles,
            granted_role,
            resource_kind,
            resource,
            granted_resource,
            adapter,
            granted_adapter,
            scope,
            granted_scope,
            action,
        }))
    }
}

const STORED: [&str; 7] = [
    "acme", "partners", "Sales", "sales", "sales_", "emea", "ghost",
];

/// A request against stored scopes, memberships and a policy link.
#[derive(Debug)]
pub struct Scopes(pub Scoped);

impl<'a> Arbitrary<'a> for Scopes {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        // A system principal's id is `<service>/<component>`, neither empty.
        let system = |kind: PrincipalKind, id: String| match (kind, id.split_once('/')) {
            (PrincipalKind::System, Some((service, component)))
                if !service.is_empty() && !component.is_empty() =>
            {
                id
            }
            (PrincipalKind::System, _) => format!("svc/c{id}"),
            _ => id,
        };
        let base = cedar_id(u)?;
        let kind = principal_kind(u)?;
        let me = (kind, system(kind, base.clone()));
        let person = |u: &mut Unstructured<'_>| -> Result<(PrincipalKind, String)> {
            Ok(if weighted(u, &[2, 1])? == 0 {
                me.clone()
            } else {
                let kind = principal_kind(u)?;
                (kind, system(kind, near(u, &base)?))
            })
        };
        let stored = |u: &mut Unstructured<'_>| word(u, &STORED);
        let memberships = list(u, 3, |u| {
            let (kind, id) = person(u)?;
            Ok((kind, id, word(u, &STORED[..6])?))
        })?;
        let link = option(u, |u| {
            let (scope, resource) = if weighted(u, &[3, 1])? == 0 {
                let (s, r) = one_of(
                    u,
                    &[
                        ("acme", "acme"),
                        ("acme", "sales"),
                        ("acme", "emea"),
                        ("sales", "emea"),
                        ("partners", "emea"),
                        ("sales", "sales_"),
                    ],
                )?;
                (s.to_string(), r.to_string())
            } else {
                (stored(u)?, stored(u)?)
            };
            let grantee = if weighted(u, &[3, 1])? == 0 {
                let (kind, id) = person(u)?;
                Granted::Member(kind, id)
            } else {
                Granted::Scope(stored(u)?)
            };
            Ok(Link {
                scope,
                resource,
                grantee,
            })
        })?;
        let open = list(u, 2, stored)?;
        let parents = list(u, 2, |u| {
            Ok(match weighted(u, &[4, 2, 1, 1])? {
                0 => stored(u)?,
                1 => {
                    let scope = stored(u)?;
                    near(u, &scope)?
                }
                2 => word(u, &["", "a b", ".sales", "sales.", "acme\"", "*"])?,
                _ => any_string(u, 12)?,
            })
        })?;
        let granted = stored(u)?;
        let action = word(u, &["MEMBER", "WITHIN", "LINKED", "LINKED", "member"])?;
        Ok(Self(Scoped {
            kind: me.0,
            principal: me.1.clone(),
            memberships,
            link,
            open,
            parents,
            granted,
            action,
        }))
    }
}

const CLAIM_KEYS: [&str; 14] = [
    "email",
    "roles",
    "team",
    "display_name",
    "loc",
    "age",
    "verified",
    "realm_access",
    "lat",
    "name",
    "san_uri",
    "subject",
    "a",
    "b",
];

fn claims(u: &mut Unstructured<'_>) -> Result<Map<String, Value>> {
    let mut claims = Map::new();
    for _ in 0..u.int_in_range(0..=5)? {
        claims.insert(word(u, &CLAIM_KEYS)?, attacker_json(u, &CLAIM_KEYS)?);
    }
    Ok(claims)
}

/// A claim path: well-formed ones, near misses, and anything.
fn claim_path_text(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[4, 1, 1, 1])? {
        0 => word(
            u,
            &[
                "email",
                "roles",
                "realm_access.roles",
                "team",
                "loc",
                "age",
                "verified",
                "a.b",
                "a.b.lat",
            ],
        )?,
        1 => word(u, &["", ".", "a..b", "a b", "a.", " email", "é.x"])?,
        2 => text(u, "abz. \t", 0, 8)?,
        _ => u.arbitrary()?,
    })
}

/// A claim path and claims to look it up in.
#[derive(Debug)]
pub struct ClaimPath {
    pub text: String,
    pub claims: Map<String, Value>,
}

impl<'a> Arbitrary<'a> for ClaimPath {
    crate::seeded!(ClaimPath::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            text: claim_path_text(u)?,
            claims: claims(u)?,
        })
    }
}

fn attribute_type(u: &mut Unstructured<'_>, depth: usize) -> Result<AttributeType> {
    let kinds = if depth == 0 { 4 } else { 6 };
    Ok(match u.int_in_range(0..=kinds - 1)? {
        0 => AttributeType::String,
        1 => AttributeType::Long,
        2 => AttributeType::Bool,
        3 => AttributeType::Entity("Team".into()),
        4 => AttributeType::Set(Box::new(attribute_type(u, depth - 1)?)),
        _ => {
            let mut fields = BTreeMap::new();
            for _ in 0..u.int_in_range(0..=2)? {
                fields.insert(
                    word(u, &["lat", "name", "a"])?,
                    attribute_type(u, depth - 1)?,
                );
            }
            AttributeType::Record(fields)
        }
    })
}

/// A declared type and a value to conform to it.
#[derive(Debug)]
pub struct Conform {
    pub kind: AttributeType,
    pub value: Value,
}

impl<'a> Arbitrary<'a> for Conform {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            kind: attribute_type(u, 2)?,
            value: attacker_json(u, &["lat", "name", "a"])?,
        })
    }
}

/// A declared type as configuration writes it: mostly the type's own forms, and
/// garbage no schema accepts.
fn declared_type(u: &mut Unstructured<'_>) -> Result<Value> {
    Ok(match weighted(u, &[10, 1])? {
        0 => one_of(
            u,
            &[
                json!("string"),
                json!("long"),
                json!("bool"),
                json!("set<string>"),
                json!(" long "),
                json!({ "set": "long" }),
                json!({ "set": { "set": "string" } }),
                json!({ "record": { "lat": "long", "name": "string" } }),
                json!({ "entity": "Team" }),
            ],
        )?,
        _ => one_of(
            u,
            &[
                json!({ "record": { "9x": "long" } }),
                json!({ "entity": "1Team" }),
                json!("float"),
                json!(7),
            ],
        )?,
    })
}

fn source(u: &mut Unstructured<'_>, name: &str) -> Result<Value> {
    Ok(match weighted(u, &[4, 1, 1, 1])? {
        0 => {
            let claim = claim_path_text(u)?;
            match option(u, claim_path_text)? {
                Some(condition) => json!({ "claim": claim, "if": condition }),
                None => json!({ "claim": claim }),
            }
        }
        1 => json!({ "profile": name }),
        2 => json!({ "certificate": word(u, &["san_uri", "subject", "serial", "nope"])? }),
        _ => json!({ "claim": "email", "profile": "email" }),
    })
}

/// An identity schema (valid or not), the principal's claims and claimed values, a
/// stored profile, and how the principal authenticated.
#[derive(Debug)]
pub struct Resolve {
    pub declared: Value,
    pub claims: Map<String, Value>,
    pub claimed: Map<String, Value>,
    pub profile: Option<(Map<String, Value>, Map<String, Value>)>,
    pub via: Via,
}

impl<'a> Arbitrary<'a> for Resolve {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut declared = Map::new();
        for _ in 0..u.int_in_range(0..=4)? {
            let name = word(
                u,
                &[
                    "email",
                    "roles",
                    "team",
                    "display_name",
                    "loc",
                    "age",
                    "verified",
                    "claimed",
                ],
            )?;
            let mut attribute = json!({ "type": declared_type(u)? });
            if weighted(u, &[3, 1])? == 1 {
                attribute["user_editable"] = json!(true);
            } else {
                attribute["from"] = Value::Array(list(u, 2, |u| source(u, &name))?);
            }
            match weighted(u, &[3, 1, 1])? {
                0 => {}
                1 => attribute["on_api_key"] = json!("snapshot"),
                _ => attribute["on_api_key"] = json!("reread"),
            }
            declared.insert(name, attribute);
        }
        Ok(Self {
            declared: Value::Object(declared),
            claims: claims(u)?,
            claimed: claims(u)?,
            profile: option(u, |u| Ok((claims(u)?, claims(u)?)))?,
            via: one_of(
                u,
                &[
                    Via::Nothing,
                    Via::Token,
                    Via::HashedKey,
                    Via::SignedKey { resolved: false },
                    Via::SignedKey { resolved: true },
                    Via::MachineCertificate,
                ],
            )?,
        })
    }
}

// The raw forms of the inputs: how a `seed:` input maps onto a target's arguments.

impl Jws {
    /// The text.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self(String::from_utf8_lossy(raw).into_owned()))
    }
}

impl Certificate {
    /// DER, presented directly, with the default principal-id field.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self {
            leaf: Leaf {
                common_name: None,
                uris: vec![],
                dns: vec![],
                emails: vec![],
                serial: vec![1],
                not_before_years: -1,
                not_after_years: 1,
                by_users_ca: false,
                usages: vec![],
                basic: Basic::Absent,
            },
            change: Change::Bytes(raw.to_vec()),
            field: PrincipalIdField::UriSanOrCommonName,
            proxy: None,
        })
    }
}

impl ClaimPath {
    /// The path, over claims like a Keycloak token's.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let claims = json!({
            "email": "ada@example.com", "email_verified": true,
            "realm_access": { "roles": ["Admin"] }, "a": { "b": { "lat": 4 } },
            "roles": ["Admin"], "team": "t",
        });
        Ok(Self {
            text: String::from_utf8_lossy(raw).into_owned(),
            claims: claims.as_object().expect("an object").clone(),
        })
    }
}
