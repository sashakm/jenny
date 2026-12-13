//! The identity schema (ADR-024): claim paths ([`ClaimPath`]'s `FromStr`), a value
//! held to its declared type ([`AttributeType::conform`]), and a principal resolved
//! through a schema, alone and through [`IdentityAuthenticator`].

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use jenny_core::domain::{
    AuthenticationError, CredentialDescriptor, CredentialKind, Credentials, Principal, Profile,
};
use jenny_core::port::outbound::Authenticator;
use serde_json::{Map, Value};

use super::block_on;
use crate::identity::{AttributeType, ClaimPath, IdentityAuthenticator, IdentitySchema, Source};

/// A claim path: accepted exactly when it is `.`-separated segments, none empty and
/// none with whitespace; it displays as written, and looks up exactly its segments.
pub fn claim_path(text: &str, claims: &Map<String, Value>) {
    let segments: Vec<&str> = text.split('.').collect();
    let valid = segments
        .iter()
        .all(|segment| !segment.is_empty() && !segment.chars().any(char::is_whitespace));
    match ClaimPath::from_str(text) {
        Ok(path) => {
            assert!(valid, "`{text}` was accepted");
            assert_eq!(path.to_string(), text);
            let claims_map: HashMap<String, Value> =
                claims.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let expected = lookup(claims, &segments);
            assert_eq!(path.lookup(&claims_map), expected);
            assert_eq!(path.lookup_in(claims), expected);
        }
        Err(_) => assert!(!valid, "`{text}` was refused"),
    }
}

/// `value` held to `kind`: `conform` agrees with the documented rule (the type's JSON
/// shape, a long a JSON integer that fits `i64`, a record's undeclared fields and
/// `null`s dropped, every field optional), and what it passes on fits the type.
pub fn conform(kind: &AttributeType, value: &Value) {
    let conformed = kind.conform(value);
    assert_eq!(
        conformed,
        conformed_by_rule(kind, value),
        "{kind} over {value}"
    );
    if let Some(conformed) = conformed {
        assert!(fits(kind, &conformed), "{kind} passed on {conformed}");
    }
}

/// How a principal authenticated, for resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Nothing,
    Token,
    HashedKey,
    SignedKey { resolved: bool },
    MachineCertificate,
}

/// A stored profile: its attributes and its claimed values.
pub type Stored<'a> = (&'a Map<String, Value>, &'a Map<String, Value>);

/// A principal with `claims` (and, for a signed key, `claimed` values) resolved
/// through the schema `declared`, with a stored profile or none:
///
/// - never a panic; a schema that does not load is refused, never half-applied;
/// - the id and kind stay;
/// - an attribute that is not declared, or is declared `user_editable`, never reaches
///   the principal's attributes; a `user_editable` one appears only among its claimed
///   values, and nothing else does;
/// - every value is its declared type, with a record's undeclared fields dropped, and
///   is what one of the attribute's sources (or a signed key's snapshot) held, never a
///   value that did not match;
/// - [`IdentityAuthenticator`] resolves the same way.
pub fn resolve(
    declared: &Value,
    claims: &Map<String, Value>,
    claimed: &Map<String, Value>,
    profile: Option<Stored<'_>>,
    via: Via,
) {
    let Ok(schema) = serde_json::from_value::<IdentitySchema>(declared.clone()) else {
        return;
    };
    let mut builder = Principal::builder("u-1").with_attributes(claims.clone());
    for (name, value) in claimed {
        builder = builder.with_claimed(name.clone(), value.clone());
    }
    let principal = match via {
        Via::MachineCertificate => builder.build_certificate(),
        _ => builder.build(),
    };
    let credential = match via {
        Via::Nothing => None,
        Via::Token => Some(CredentialDescriptor::new(CredentialKind::JsonWebToken)),
        Via::HashedKey => Some(CredentialDescriptor::new(CredentialKind::ApiKey)),
        Via::SignedKey { resolved } => {
            let credential = CredentialDescriptor::new(CredentialKind::SignedKey);
            Some(if resolved {
                credential.with_resolved_attributes()
            } else {
                credential
            })
        }
        Via::MachineCertificate => Some(CredentialDescriptor::new(CredentialKind::Certificate)),
    };
    let principal = match credential {
        Some(credential) => principal.with_credential(credential),
        None => principal,
    };
    let stored = profile.map(|(attributes, claimed)| {
        let mut profile = Profile::new("u-1");
        for (name, value) in attributes {
            profile.set_attribute(name.clone(), value.clone());
        }
        for (name, value) in claimed {
            profile.set_claimed(name.clone(), value.clone());
        }
        profile
    });

    let resolved = schema.resolve_with(principal.clone(), stored.as_ref());
    assert_eq!(resolved.id(), principal.id());
    assert_eq!(resolved.kind(), principal.kind());
    let profile = stored.as_ref().filter(|_| via != Via::MachineCertificate);
    for (name, value) in resolved.attributes() {
        let attribute = schema
            .attribute(name)
            .unwrap_or_else(|| panic!("the undeclared `{name}` reached the principal"));
        assert!(
            !attribute.user_editable(),
            "`{name}` is user_editable, not an attribute"
        );
        assert!(
            fits(attribute.kind(), value),
            "`{name}`: {value} is not {}",
            attribute.kind()
        );
        let mut held: Vec<&Value> = Vec::new();
        if via == (Via::SignedKey { resolved: true }) {
            held.extend(claims.get(name));
        }
        for source in attribute.sources() {
            match source {
                Source::Claim { path, .. } => {
                    let path = path.to_string();
                    let segments: Vec<&str> = path.split('.').collect();
                    held.extend(lookup(claims, &segments));
                }
                Source::Profile { .. } => held.extend(profile.and_then(|p| p.attribute(name))),
                Source::Certificate { field } => match claims.get(field) {
                    Some(Value::Array(entries))
                        if !matches!(attribute.kind(), AttributeType::Set(_)) =>
                    {
                        held.extend(entries.first())
                    }
                    other => held.extend(other),
                },
                Source::Userinfo { .. } => {}
            }
        }
        assert!(
            held.iter()
                .any(|held| conformed_by_rule(attribute.kind(), held).as_ref() == Some(value)),
            "`{name}`: {value} is none of its sources' values {held:?}"
        );
    }
    for (name, value) in resolved.claimed() {
        let attribute = schema
            .attribute(name)
            .unwrap_or_else(|| panic!("the undeclared `{name}` was claimed"));
        assert!(
            attribute.user_editable(),
            "`{name}` is not user_editable, yet claimed"
        );
        assert!(fits(attribute.kind(), value), "claimed `{name}`: {value}");
        let held = [
            claimed.get(name),
            profile.and_then(|p| p.claimed_value(name)),
        ];
        assert!(
            held.iter()
                .flatten()
                .any(|held| conformed_by_rule(attribute.kind(), held).as_ref() == Some(value)),
            "claimed `{name}`: {value} was never claimed"
        );
    }

    // The authenticator, without stored profiles, resolves as the schema does without
    // a profile.
    let alone = schema.resolve_with(principal.clone(), None);
    let authenticator = IdentityAuthenticator::new(Arc::new(Fixed(principal)), schema);
    let through = block_on(authenticator.authenticate(&Credentials::ApiKey("k".into())))
        .expect("the inner principal");
    assert_eq!(through.attributes(), alone.attributes());
    assert_eq!(through.claimed(), alone.claimed());
    assert_eq!(through.kind(), alone.kind());
}

/// An authenticator that answers one principal, whatever it is shown.
struct Fixed(Principal);

#[async_trait]
impl Authenticator for Fixed {
    async fn authenticate(&self, _: &Credentials) -> Result<Principal, AuthenticationError> {
        Ok(self.0.clone())
    }
}

fn lookup<'a>(claims: &'a Map<String, Value>, segments: &[&str]) -> Option<&'a Value> {
    let (first, rest) = segments.split_first()?;
    let mut value = claims.get(*first)?;
    for segment in rest {
        value = value.as_object()?.get(*segment)?;
    }
    (!value.is_null()).then_some(value)
}

/// The documented rule of `conform`, restated.
fn conformed_by_rule(kind: &AttributeType, value: &Value) -> Option<Value> {
    match (kind, value) {
        (AttributeType::String | AttributeType::Entity(_), Value::String(_))
        | (AttributeType::Bool, Value::Bool(_)) => Some(value.clone()),
        (AttributeType::Long, Value::Number(n)) if n.as_i64().is_some() => Some(value.clone()),
        (AttributeType::Set(element), Value::Array(values)) => values
            .iter()
            .map(|v| conformed_by_rule(element, v))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        (AttributeType::Record(fields), Value::Object(values)) => {
            let mut out = Map::new();
            for (name, field) in fields {
                if let Some(v) = values.get(name).filter(|v| !v.is_null()) {
                    out.insert(name.clone(), conformed_by_rule(field, v)?);
                }
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

/// Whether `value` is of type `kind` exactly: no extra record fields, no `null`s.
fn fits(kind: &AttributeType, value: &Value) -> bool {
    match (kind, value) {
        (AttributeType::String | AttributeType::Entity(_), Value::String(_))
        | (AttributeType::Bool, Value::Bool(_)) => true,
        (AttributeType::Long, Value::Number(n)) => n.as_i64().is_some(),
        (AttributeType::Set(element), Value::Array(values)) => {
            values.iter().all(|v| fits(element, v))
        }
        (AttributeType::Record(fields), Value::Object(values)) => values
            .iter()
            .all(|(name, v)| fields.get(name).is_some_and(|field| fits(field, v))),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::fuzzing::strategy::json;

    const NAMES: [&str; 8] = [
        "email",
        "roles",
        "team",
        "display_name",
        "loc",
        "age",
        "verified",
        "claimed",
    ];

    fn claims() -> impl Strategy<Value = Map<String, Value>> {
        let keys = vec![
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
        prop::collection::btree_map(
            prop::sample::select(keys.clone()).prop_map(str::to_string),
            json(keys),
            0..6,
        )
        .prop_map(|m| m.into_iter().collect())
    }

    fn kind() -> impl Strategy<Value = AttributeType> {
        let leaf = prop_oneof![
            Just(AttributeType::String),
            Just(AttributeType::Long),
            Just(AttributeType::Bool),
            Just(AttributeType::Entity("Team".into())),
        ];
        leaf.prop_recursive(2, 8, 3, |inner| {
            prop_oneof![
                inner.clone().prop_map(|t| AttributeType::Set(Box::new(t))),
                prop::collection::btree_map(
                    prop::sample::select(vec!["lat", "name", "a"]).prop_map(str::to_string),
                    inner,
                    0..3,
                )
                .prop_map(|fields: BTreeMap<String, AttributeType>| AttributeType::Record(fields)),
            ]
        })
    }

    /// A declared type as configuration writes it: mostly the type's own forms, and garbage.
    fn declared_type() -> impl Strategy<Value = Value> {
        prop_oneof![
            10 => prop::sample::select(vec![
                json!("string"),
                json!("long"),
                json!("bool"),
                json!("set<string>"),
                json!(" long "),
                json!({ "set": "long" }),
                json!({ "set": { "set": "string" } }),
                json!({ "record": { "lat": "long", "name": "string" } }),
                json!({ "entity": "Team" }),
            ]),
            1 => prop::sample::select(GARBAGE.to_vec()).prop_map(|text| {
                serde_json::from_str(text).expect("JSON")
            }),
        ]
    }

    /// Declared types no schema accepts.
    const GARBAGE: [&str; 4] = [
        r#"{ "record": { "9x": "long" } }"#,
        r#"{ "entity": "1Team" }"#,
        r#""float""#,
        "7",
    ];

    /// Whether an attribute of `declared` has a type from [`GARBAGE`].
    fn has_garbage(declared: &Value) -> bool {
        declared.as_object().is_some_and(|attributes| {
            attributes.values().any(|attribute| {
                GARBAGE.iter().any(|text| {
                    serde_json::from_str::<Value>(text).ok().as_ref() == attribute.get("type")
                })
            })
        })
    }

    fn path() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => prop::sample::select(vec![
                "email", "roles", "realm_access.roles", "team", "loc", "age", "verified", "a.b", "a.b.lat",
            ])
            .prop_map(str::to_string),
            1 => prop::sample::select(vec!["", ".", "a..b", "a b", "a.", " email", "é.x"]).prop_map(str::to_string),
            1 => "[a-z. \t]{0,8}",
        ]
    }

    fn source(name: &'static str) -> impl Strategy<Value = Value> {
        prop_oneof![
            4 => (path(), prop::option::of(path())).prop_map(|(claim, condition)| match condition {
                Some(condition) => json!({ "claim": claim, "if": condition }),
                None => json!({ "claim": claim }),
            }),
            1 => Just(json!({ "profile": name })),
            1 => prop::sample::select(vec!["san_uri", "subject", "serial", "nope"])
                .prop_map(|field| json!({ "certificate": field })),
            1 => Just(json!({ "claim": "email", "profile": "email" })),
        ]
    }

    fn schema() -> impl Strategy<Value = Value> {
        let attribute = |name: &'static str| {
            (
                declared_type(),
                prop::collection::vec(source(name), 0..3),
                prop_oneof![3 => Just(false), 1 => Just(true)],
                prop_oneof![3 => Just(None), 1 => Just(Some("snapshot")), 1 => Just(Some("reread"))],
            )
                .prop_map(|(kind, from, user_editable, on_api_key)| {
                    let mut declared = json!({ "type": kind });
                    if user_editable {
                        declared["user_editable"] = json!(true);
                    } else {
                        declared["from"] = Value::Array(from);
                    }
                    if let Some(on) = on_api_key {
                        declared["on_api_key"] = json!(on);
                    }
                    declared
                })
        };
        prop::collection::vec(
            prop::sample::select(NAMES.to_vec())
                .prop_flat_map(move |name| (Just(name), attribute(name))),
            0..5,
        )
        .prop_map(|attributes| {
            Value::Object(
                attributes
                    .into_iter()
                    .map(|(n, d)| (n.to_string(), d))
                    .collect(),
            )
        })
    }

    fn via() -> impl Strategy<Value = Via> {
        prop::sample::select(vec![
            Via::Nothing,
            Via::Token,
            Via::HashedKey,
            Via::SignedKey { resolved: false },
            Via::SignedKey { resolved: true },
            Via::MachineCertificate,
        ])
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(512))]

        #[test]
        fn a_claim_path_reads_its_segments(text in prop_oneof![path(), any::<String>()], claims in claims()) {
            claim_path(&text, &claims);
        }

        #[test]
        fn a_value_conforms_by_the_documented_rule(kind in kind(), value in json(vec!["lat", "name", "a"])) {
            conform(&kind, &value);
        }

        #[test]
        fn a_principal_carries_only_declared_values_of_their_types(
            declared in schema(),
            claims in claims(),
            claimed in claims(),
            profile in prop::option::of((claims(), claims())),
            via in via(),
        ) {
            if has_garbage(&declared) {
                prop_assert!(
                    serde_json::from_value::<IdentitySchema>(declared.clone()).is_err(),
                    "a schema with an unknown type loaded: {declared}"
                );
            }
            resolve(&declared, &claims, &claimed, profile.as_ref().map(|(a, c)| (a, c)), via);
        }
    }

    #[test]
    fn the_targets_hold_for_the_documented_cases() {
        let declared = json!({
            "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
            "display_name": { "type": "string", "user_editable": true },
            "loc": { "type": { "record": { "lat": "long" } }, "from": [{ "claim": "loc" }] },
        });
        let claims: Map<String, Value> = serde_json::from_value(json!({
            "email": "ada@example.com", "email_verified": true, "display_name": "Admin",
            "loc": { "lat": 4, "secret": "x" }, "roles": ["Admin"],
        }))
        .unwrap();
        let claimed: Map<String, Value> =
            serde_json::from_value(json!({ "display_name": "Ada" })).unwrap();
        for via in [
            Via::Token,
            Via::SignedKey { resolved: true },
            Via::MachineCertificate,
        ] {
            resolve(&declared, &claims, &claimed, Some((&claims, &claimed)), via);
        }
        claim_path("realm_access.roles", &claims);
        claim_path("a..b", &claims);
        conform(&AttributeType::Long, &json!(u64::MAX));
        conform(&AttributeType::Record(BTreeMap::new()), &json!({ "x": 1 }));
    }
}
