//! The identity attribute schema (ADR-024): which attributes a [`Principal`] may carry,
//! their types, and where each comes from.
//!
//! Without a schema nothing changes: an authenticator puts every claim it found into
//! the principal, and every one of them reaches Cedar (or, with a Cedar schema, every
//! one that `User` declares). It is opt-in, under `security.identity.attributes` in a
//! jenny-server configuration:
//!
//! ```yaml
//! security:
//!   identity:
//!     attributes:
//!       roles:
//!         type: { set: string }
//!         from: [{ claim: realm_access.roles }, { claim: groups }]
//!       email:
//!         type: string
//!         from: [{ claim: email, if: email_verified }]
//!       team:
//!         type: { entity: Team }
//!         from: [{ claim: team_id }]
//!         cedar: true             # the default; false keeps it from policies
//!       department:
//!         type: string
//!         from: [{ claim: dept }, { profile: department }]   # the token's, else the stored one
//!       display_name:
//!         type: string
//!         user_editable: true     # only ever principal.claimed.display_name
//! ```
//!
//! With a schema, [`IdentityAuthenticator`] wraps the service's authenticator and turns
//! the principal it returns into one that carries the declared attributes and nothing
//! else. `id`, the kind and the [credential](jenny_core::domain::CredentialDescriptor)
//! stay as the inner authenticator set them.
//!
//! ### Precedence
//!
//! An attribute's sources are tried in the order written (for a principal that
//! authenticated with an API key, see [API keys](#api-keys)). The first one that applies
//! supplies the value, and the rest are not looked at. A `claim` source applies when:
//!
//! 1. its dotted path names a value in the inner principal's attributes
//!    (`realm_access.roles` is `roles` inside the `realm_access` object). A JWT's
//!    registered claims are there as `issuer`, `audience`, `expiration`, `not_before`,
//!    `issued_at`, `token_id` and `authorizing_party`; `null` counts as absent;
//! 2. its `if`, when it has one, names a value that is JSON `true` (a missing value,
//!    `false` or the string `"true"` all fail it);
//! 3. the value matches the declared type.
//!
//! A `profile` source applies when the principal's stored
//! [`Profile`] has a value under the attribute's name in
//! its `attributes`, what admins and sync jobs wrote, and it matches the declared type.
//! It names the attribute itself (`department: { from: [{ profile: department }] }`),
//! so the key an admin writes is the key the source reads. Profiles are loaded through
//! the [`profiles`](crate::profiles) cache, and only when the schema
//! [needs them](IdentitySchema::needs_profiles).
//!
//! A caller that authenticated with a client certificate has no stored profile: the
//! profile stored under its id is the same-id user's (ADR-023). So neither `profile`
//! sources nor `user_editable` attributes apply to it, and none is loaded for it; its
//! attributes come from its `certificate` sources.
//!
//! Types match as follows: `string`, `bool`; `long`, a JSON integer; `{ entity: <Type> }`,
//! a string, the entity's id; `{ set: <type> }`, an array whose elements all match;
//! `{ record: { <field>: <type> } }`, an object whose declared fields match where
//! present. A record's undeclared fields are dropped.
//!
//! A value of the wrong type is logged at `warn`, naming the attribute and the source
//! but never the value, and the next source is tried. An attribute no source supplies is
//! absent, so a policy that reads it denies. Every undeclared claim is dropped, the
//! registered ones included.
//!
//! A `userinfo` source (`{ userinfo: email }`) applies when the identity provider's
//! `userinfo` endpoint answered for the token the request presented with a value at its
//! dotted path that matches the declared type. It is asked only for a bearer token, and
//! only when the schema has a `userinfo` source; see [`userinfo`](crate::userinfo) for
//! the configuration, the cache and what happens when it fails. A `userinfo` source
//! takes no `if`.
//!
//! An opaque token authenticated through [introspection](crate::authentication::introspection)
//! has the introspection answer's fields as its claims, so `claim` sources read them.
//!
//! ### The `claimed` namespace
//!
//! A `user_editable` attribute is what the user says about themselves. It has no
//! trusted value: it never appears as `principal.<name>`, only as
//! `principal.claimed.<name>` (and [`Principal::claimed`] in code), so that no policy
//! trusts what a user typed by accident. Its value is the one the user set in their
//! stored profile's `claimed` map, type-checked like any other, and absent until they
//! set one. So it takes no sources: nothing else may fill it.
//!
//! ### Cedar
//!
//! The same declaration generates Cedar's `User` entity type
//! ([`cedar_schema`](IdentitySchema::cedar_schema)), which
//! [`CedarAuthorizer::with_identity_schema`](crate::CedarAuthorizer::with_identity_schema)
//! merges into the service's schema. Types are Cedar's, so `{ set: string }` is
//! `Set<String>` and `{ entity: Team }` is `Team`, in the authorizer's namespace.
//!
//! ### Certificates
//!
//! A `certificate` source (`{ certificate: san_email }`) applies when the principal
//! authenticated with a client certificate (its credential's kind is
//! [`Certificate`](jenny_core::domain::CredentialKind::Certificate)), a machine's or a
//! user's (ADR-023 Decisions 6), and the
//! [field](crate::authentication::certificate) it names has a value that matches the
//! declared type. The fields are `subject`, `issuer`, `serial` (strings), `san_dns`,
//! `san_email`, `san_uri` (lists) and `not_before`, `not_after` (`long`s, seconds
//! since the Unix epoch). A list fills a `set` attribute whole, and any other type with
//! its first entry; an empty list is absent. A token's claim of the same name is never
//! read as a certificate field. A `certificate` source takes no `if`.
//!
//! ### API keys
//!
//! A principal that authenticated with an API key carries what was recorded for the
//! key, not a token's claims. Per attribute, `on_api_key` says what stands:
//!
//! ```yaml
//! department:
//!   type: string
//!   from: [{ claim: dept }, { profile: department }]
//!   on_api_key: reread     # the owner's stored profile at use; the default is snapshot
//! ```
//!
//! - `snapshot`, the default. For a
//!   [signed key](crate::authentication::signed_key) minted for an authenticated caller
//!   ([`mint_for`](crate::authentication::signed_key::SignedKeys::mint_for), marked
//!   [resolved](jenny_core::domain::CredentialDescriptor::has_resolved_attributes)), the
//!   value its snapshot carries under the attribute's own name, which is what the
//!   attribute resolved to for the owner when the key was minted; failing that, and for
//!   a key of raw values (an operator's `keys mint --attr`), its `claim` sources read
//!   the snapshot, `if` and all. No other source is read, so a signed key still
//!   verifies without any store. A `user_editable` attribute's claimed value is the
//!   snapshot's too: minting keeps claimed values apart (`attrs.claimed`), and they
//!   come back only as claimed values. For a hashed key, its stored record acts as a
//!   token's claims do, and every source but `userinfo` and `certificate` is read as for
//!   a token.
//! - `reread`: the snapshot or record is ignored for this attribute, and only its
//!   `profile` sources are read, from the key owner's stored profile at use (for a
//!   `user_editable` one, the profile's claimed value). A profile that cannot be loaded
//!   leaves it absent. So withdrawing it from the profile reaches keys already minted,
//!   within the profile cache's `cache_ttl`. It needs a `profile` source, or
//!   `user_editable`.
//!
//! `userinfo` is never asked for an API key.
//!
//! A snapshot outlives changes to the schema too: an attribute that later gains an
//! `if`, or other sources, keeps its minted value in keys already minted until they
//! expire. Only `reread`, or revoking the key, reaches them.
//!
//! A principal this schema resolved has its credential
//! [marked resolved](jenny_core::domain::CredentialDescriptor::with_resolved_attributes),
//! and only such a caller's key is minted as a resolved snapshot; a key minted for a
//! caller that was not resolved (no schema, or an unwrapped authenticator) holds raw
//! values, which go through the `claim` sources like an operator's.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Display, Write};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;
use tracing::warn;

use jenny_core::domain::{AuthenticationError, CredentialKind, Credentials, Principal, Profile};
use jenny_core::port::outbound::Authenticator;

use crate::authorization::{CERTIFICATE_TYPE, PRINCIPAL_TYPE as USER_TYPE};
use crate::profiles::CachedProfiles;
use crate::userinfo::Userinfo;

/// The attribute names a schema may not declare: the principal's id, and the record its
/// claimed values are shown to Cedar as.
pub const RESERVED: [&str; 2] = ["id", "claimed"];

/// A declaration that does not load, naming the attribute.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("identity attribute `{attribute}`: {reason}")]
pub struct IdentitySchemaError {
    attribute: String,
    reason: String,
}

impl IdentitySchemaError {
    fn new(attribute: &str, reason: impl Into<String>) -> Self {
        Self {
            attribute: attribute.to_string(),
            reason: reason.into(),
        }
    }

    /// The attribute whose declaration was refused.
    pub fn attribute(&self) -> &str {
        &self.attribute
    }
}

/// The attributes a principal may carry: `security.identity.attributes`. See the
/// [module](self).
///
/// It deserialises from the map of attribute declarations, and validates while it
/// does, so a configuration that loads is one that resolves.
///
/// ```
/// use jenny_security::identity::IdentitySchema;
///
/// let schema: IdentitySchema = serde_json::from_value(serde_json::json!({
///     "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
///     "display_name": { "type": "string", "user_editable": true },
/// })).unwrap();
/// assert!(schema.attribute("email").is_some());
///
/// let refused = serde_json::from_value::<IdentitySchema>(serde_json::json!({
///     "id": { "type": "string", "from": [{ "claim": "sub" }] },
/// }));
/// assert!(refused.unwrap_err().to_string().contains("`id`"));
/// ```
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(try_from = "BTreeMap<String, RawAttribute>")]
pub struct IdentitySchema {
    attributes: BTreeMap<String, Attribute>,
    /// Worked out once, when the schema loads: it is asked on every authentication.
    needs_profiles: bool,
    /// The same, for `userinfo` sources.
    needs_userinfo: bool,
    /// The same, for `on_api_key: reread` attributes.
    rereads: bool,
}

/// One declared attribute.
#[derive(Clone, Debug, PartialEq)]
pub struct Attribute {
    kind: AttributeType,
    from: Vec<Source>,
    user_editable: bool,
    cedar: bool,
    on_api_key: OnApiKey,
}

impl Attribute {
    /// Its type.
    pub fn kind(&self) -> &AttributeType {
        &self.kind
    }

    /// Where it comes from, in order of precedence.
    pub fn sources(&self) -> &[Source] {
        &self.from
    }

    /// Whether the user sets it, so that it only ever appears as a claimed value.
    pub fn user_editable(&self) -> bool {
        self.user_editable
    }

    /// Whether Cedar sees it.
    pub fn cedar(&self) -> bool {
        self.cedar
    }

    /// What stands for a principal that authenticated with an API key.
    pub fn on_api_key(&self) -> OnApiKey {
        self.on_api_key
    }
}

/// `on_api_key`: what an attribute is for a principal that authenticated with an API
/// key. See [API keys](self#api-keys).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OnApiKey {
    /// What the key carries stands: a signed key's snapshot from minting, a hashed
    /// key's stored record.
    #[default]
    Snapshot,
    /// The key owner's stored profile is read at use, and what the key carries is
    /// ignored.
    Reread,
}

/// An attribute's type: one of Cedar's.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttributeType {
    /// `string`
    String,
    /// `long`: a JSON integer.
    Long,
    /// `bool`
    Bool,
    /// `{ set: <type> }`, or `set<type>`.
    Set(Box<AttributeType>),
    /// `{ record: { <field>: <type> } }`. Every field is optional.
    Record(BTreeMap<String, AttributeType>),
    /// `{ entity: <EntityType> }`: a string id, an entity of that type to Cedar.
    Entity(String),
}

impl AttributeType {
    /// `value` as this type, with a record's undeclared fields dropped; `None` when it
    /// does not match.
    pub fn conform(&self, value: &Value) -> Option<Value> {
        match (self, value) {
            (Self::String, Value::String(_))
            | (Self::Bool, Value::Bool(_))
            | (Self::Entity(_), Value::String(_)) => Some(value.clone()),
            (Self::Long, Value::Number(number)) if number.is_i64() => Some(value.clone()),
            (Self::Set(element), Value::Array(values)) => values
                .iter()
                .map(|value| element.conform(value))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array),
            (Self::Record(fields), Value::Object(values)) => {
                let mut record = Map::new();
                for (name, kind) in fields {
                    match values.get(name) {
                        None | Some(Value::Null) => {}
                        Some(value) => {
                            record.insert(name.clone(), kind.conform(value)?);
                        }
                    }
                }
                Some(Value::Object(record))
            }
            _ => None,
        }
    }

    /// How Cedar's schema syntax writes it.
    pub(crate) fn render(&self, out: &mut String) {
        match self {
            Self::String => out.push_str("String"),
            Self::Long => out.push_str("Long"),
            Self::Bool => out.push_str("Bool"),
            Self::Entity(name) => out.push_str(name),
            Self::Set(element) => {
                out.push_str("Set<");
                element.render(out);
                out.push('>');
            }
            Self::Record(fields) => {
                out.push('{');
                for (index, (name, kind)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, " \"{name}\"?: ");
                    kind.render(out);
                }
                out.push_str(if fields.is_empty() { "}" } else { " }" });
            }
        }
    }

    fn parse(value: &Value) -> Result<Self, String> {
        match value {
            Value::String(name) => match name.trim() {
                "string" => Ok(Self::String),
                "long" => Ok(Self::Long),
                "bool" => Ok(Self::Bool),
                other => match other
                    .strip_prefix("set<")
                    .and_then(|rest| rest.strip_suffix('>'))
                {
                    Some(element) => Ok(Self::Set(Box::new(Self::parse(&Value::String(
                        element.to_string(),
                    ))?))),
                    None => Err(format!(
                        "unknown type `{other}`: expected string, long, bool, {{ set: <type> }}, \
                         {{ record: {{ <field>: <type> }} }} or {{ entity: <EntityType> }}"
                    )),
                },
            },
            Value::Object(fields) if fields.len() == 1 => {
                let (key, inner) = fields.iter().next().expect("one field");
                match key.as_str() {
                    "set" => Ok(Self::Set(Box::new(Self::parse(inner)?))),
                    "record" => {
                        let Value::Object(declared) = inner else {
                            return Err("a record's fields must be a map of name to type".into());
                        };
                        declared
                            .iter()
                            .map(|(name, kind)| {
                                if !is_identifier(name) {
                                    return Err(format!(
                                        "record field `{name}` is not a name Cedar can read \
                                         (letters, digits and `_`, not starting with a digit)"
                                    ));
                                }
                                Ok((name.clone(), Self::parse(kind)?))
                            })
                            .collect::<Result<_, _>>()
                            .map(Self::Record)
                    }
                    "entity" => {
                        let Value::String(name) = inner else {
                            return Err("an entity type must be a name, such as `Team`".into());
                        };
                        cedar_policy::EntityTypeName::from_str(name)
                            .map_err(|_| format!("`{name}` is not a Cedar entity type name"))?;
                        Ok(Self::Entity(name.clone()))
                    }
                    other => Err(format!("unknown type `{other}`")),
                }
            }
            other => Err(format!("unknown type `{other}`")),
        }
    }
}

impl Display for AttributeType {
    /// As Cedar's schema syntax writes it: `String`, `Set<Long>`, `{ "lat"?: Long }`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        self.render(&mut out);
        f.write_str(&out)
    }
}

/// Where an attribute may come from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// `{ claim: <path>, if: <path> }`: a value among the inner principal's attributes,
    /// applying only when the `if` path, if any, holds JSON `true`.
    Claim {
        path: ClaimPath,
        condition: Option<ClaimPath>,
    },
    /// `{ profile: <name> }`: the value under the attribute's own name in the
    /// principal's stored profile's `attributes`.
    Profile { name: String },
    /// `{ userinfo: <path> }`: a value in the identity provider's `userinfo` answer for
    /// the presented bearer token.
    Userinfo { path: ClaimPath },
    /// `{ certificate: <field> }`: a field of the client certificate the principal
    /// authenticated with, one of [`CERTIFICATE_FIELDS`].
    Certificate { field: String },
}

/// The fields a `certificate` source may name: what
/// [`certificate`](crate::authentication::certificate) reads from a client certificate.
pub const CERTIFICATE_FIELDS: [&str; 8] = [
    "subject",
    "san_dns",
    "san_email",
    "san_uri",
    "issuer",
    "serial",
    "not_before",
    "not_after",
];

/// Where the sources of one resolution read from.
struct Inputs<'a> {
    claims: &'a HashMap<String, Value>,
    /// Whether the principal authenticated with a client certificate.
    certificate: bool,
    profile: Option<&'a Profile>,
    userinfo: Option<&'a Map<String, Value>>,
}

impl Source {
    /// The value this source supplies from `inputs`, if it applies at all; type aside.
    fn lookup<'a>(&self, inputs: &Inputs<'a>) -> Option<&'a Value> {
        match self {
            Source::Claim { path, condition } => {
                if let Some(condition) = condition
                    && condition.lookup(inputs.claims) != Some(&Value::Bool(true))
                {
                    return None;
                }
                path.lookup(inputs.claims)
            }
            Source::Profile { name } => inputs.profile?.attribute(name),
            Source::Userinfo { path } => path.lookup_in(inputs.userinfo?),
            Source::Certificate { field } if inputs.certificate => {
                inputs.claims.get(field).filter(|value| !value.is_null())
            }
            Source::Certificate { .. } => None,
        }
    }
}

impl Display for Source {
    /// The kind and its path, never a value: `claim:email`, `profile:department`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Claim { path, .. } => write!(f, "claim:{path}"),
            Source::Profile { name } => write!(f, "profile:{name}"),
            Source::Userinfo { path } => write!(f, "userinfo:{path}"),
            Source::Certificate { field } => write!(f, "certificate:{field}"),
        }
    }
}

/// A dotted path into a principal's attributes: `realm_access.roles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimPath(Vec<String>);

impl ClaimPath {
    /// The value at this path, `None` when absent or `null`.
    pub fn lookup<'a>(&self, claims: &'a HashMap<String, Value>) -> Option<&'a Value> {
        let (first, rest) = self.0.split_first()?;
        Self::walk(claims.get(first)?, rest)
    }

    /// The value at this path in a JSON object, `None` when absent or `null`.
    pub fn lookup_in<'a>(&self, fields: &'a Map<String, Value>) -> Option<&'a Value> {
        let (first, rest) = self.0.split_first()?;
        Self::walk(fields.get(first)?, rest)
    }

    fn walk<'a>(mut value: &'a Value, rest: &[String]) -> Option<&'a Value> {
        for segment in rest {
            value = value.as_object()?.get(segment)?;
        }
        (!value.is_null()).then_some(value)
    }
}

impl FromStr for ClaimPath {
    type Err = String;

    fn from_str(path: &str) -> Result<Self, String> {
        let segments: Vec<String> = path.split('.').map(str::to_string).collect();
        if segments
            .iter()
            .any(|segment| segment.is_empty() || segment.chars().any(char::is_whitespace))
        {
            return Err(format!(
                "`{path}` is not a claim path: dot-separated names, none empty, no spaces"
            ));
        }
        Ok(Self(segments))
    }
}

impl Display for ClaimPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("."))
    }
}

impl IdentitySchema {
    /// A declared attribute.
    pub fn attribute(&self, name: &str) -> Option<&Attribute> {
        self.attributes.get(name)
    }

    /// Every declared attribute, by name.
    pub fn attributes(&self) -> impl Iterator<Item = (&str, &Attribute)> {
        self.attributes
            .iter()
            .map(|(name, attribute)| (name.as_str(), attribute))
    }

    /// Whether resolving needs the principal's stored profile: when an attribute has a
    /// `profile` source, or is `user_editable`.
    pub fn needs_profiles(&self) -> bool {
        self.needs_profiles
    }

    /// Whether resolving reads the identity provider's `userinfo`: when an attribute has
    /// a `userinfo` source.
    pub fn needs_userinfo(&self) -> bool {
        self.needs_userinfo
    }

    /// Whether an attribute is `on_api_key: reread`, so that a signed key's principal
    /// needs its owner's stored profile.
    pub fn rereads(&self) -> bool {
        self.rereads
    }

    /// The names of the `user_editable` attributes: what a user may set.
    pub fn user_editable(&self) -> impl Iterator<Item = (&str, &Attribute)> {
        self.attributes().filter(|(_, a)| a.user_editable)
    }

    /// `principal` with the declared attributes only, each from the first of its
    /// sources that applies (see [Precedence](self#precedence)). Its id, kind and
    /// credential are kept. A system principal is returned as it is: the service's own
    /// identity is not resolved through the schema (ADR-024).
    ///
    /// Without a profile, `profile` sources never apply and no claimed value is set:
    /// [`resolve_with`](Self::resolve_with) takes one.
    pub fn resolve(&self, principal: Principal) -> Principal {
        self.resolve_with(principal, None)
    }

    /// [`resolve`](Self::resolve), with the principal's stored `profile`, if it has one:
    /// `profile` sources read its `attributes`, and each `user_editable` attribute its
    /// `claimed` value, which the result carries as a claimed value
    /// ([`Principal::claimed`]) and never as an attribute.
    pub fn resolve_with(&self, principal: Principal, profile: Option<&Profile>) -> Principal {
        self.resolve_from(principal, profile, None)
    }

    /// [`resolve_with`](Self::resolve_with), with the identity provider's `userinfo`
    /// answer for the presented token, if there is one: `userinfo` sources read it.
    pub fn resolve_from(
        &self,
        principal: Principal,
        profile: Option<&Profile>,
        userinfo: Option<&Map<String, Value>>,
    ) -> Principal {
        if principal.is_system() {
            return principal;
        }
        // The profile under a machine certificate's id is the same-id user's (ADR-023).
        // A user's certificate is the user (Decisions 6).
        let profile = profile.filter(|_| !principal.is_certificate());
        let kind = principal.credential().map(|credential| credential.kind());
        let api_key = matches!(
            kind,
            Some(CredentialKind::ApiKey | CredentialKind::SignedKey)
        );
        let signed_key = kind == Some(CredentialKind::SignedKey);
        // A snapshot of a caller's resolved principal, not an operator's raw values.
        let resolved_snapshot = signed_key
            && principal
                .credential()
                .is_some_and(|credential| credential.has_resolved_attributes());
        let inputs = Inputs {
            claims: principal.attributes(),
            certificate: kind == Some(CredentialKind::Certificate),
            profile,
            // Never for an API key, whatever the caller handed in.
            userinfo: userinfo.filter(|_| !api_key),
        };
        let mut resolved = Principal::builder(principal.id());
        for (name, attribute) in &self.attributes {
            let reread = api_key && attribute.on_api_key == OnApiKey::Reread;
            if attribute.user_editable {
                // No trusted value: only what the user set, as a claimed one. A signed
                // key's snapshot kept the owner's apart when it was minted.
                let claimed = if signed_key && !reread {
                    principal.claimed().get(name)
                } else {
                    profile.and_then(|profile| profile.claimed_value(name))
                };
                if let Some(value) = claimed {
                    match attribute.kind.conform(value) {
                        Some(value) => resolved = resolved.with_claimed(name.clone(), value),
                        None => warn!(
                            attribute = %name,
                            source = if signed_key && !reread { "snapshot:claimed" } else { "profile:claimed" },
                            "identity: the claimed value does not match the attribute's type; it is left out"
                        ),
                    }
                }
                continue;
            }
            if resolved_snapshot && !reread {
                // What the attribute resolved to for the owner at minting stands.
                if let Some(value) = inputs.claims.get(name).filter(|value| !value.is_null()) {
                    match attribute.kind.conform(value) {
                        Some(value) => {
                            resolved = resolved.with_attribute(name.clone(), value);
                            continue;
                        }
                        None => warn!(
                            attribute = %name,
                            source = "snapshot",
                            "identity: the snapshot's value does not match the attribute's type; trying its claim sources"
                        ),
                    }
                }
            }
            for source in &attribute.from {
                let applies = match source {
                    Source::Profile { .. } => !signed_key || reread,
                    Source::Claim { .. } => !reread,
                    Source::Userinfo { .. } | Source::Certificate { .. } => !api_key,
                };
                if !applies {
                    continue;
                }
                let Some(value) = source.lookup(&inputs) else {
                    continue;
                };
                let value = match (source, value, &attribute.kind) {
                    // A list field fills a set whole, anything else with its first entry.
                    (Source::Certificate { .. }, Value::Array(entries), kind)
                        if !matches!(kind, AttributeType::Set(_)) =>
                    {
                        match entries.first() {
                            Some(first) => first,
                            None => continue,
                        }
                    }
                    _ => value,
                };
                match attribute.kind.conform(value) {
                    Some(value) => {
                        resolved = resolved.with_attribute(name.clone(), value);
                        break;
                    }
                    None => warn!(
                        attribute = %name,
                        source = %source,
                        "identity: the source's value does not match the attribute's type; trying the next source"
                    ),
                }
            }
        }
        // The kind stays: a machine certificate resolves to a machine certificate.
        let resolved = if principal.is_certificate() {
            resolved.build_certificate()
        } else {
            resolved.build()
        };
        match principal.credential() {
            // What it carries now is resolved: a key minted for it is a resolved snapshot.
            Some(credential) => {
                resolved.with_credential(credential.clone().with_resolved_attributes())
            }
            None => resolved,
        }
    }

    /// Cedar's `User` and `Certificate` entity types for this schema, in Cedar's schema
    /// syntax, inside `namespace { … }` when there is one:
    ///
    /// ```cedar
    /// entity User in [Role] {
    ///   id: String,
    ///   "email"?: String,
    ///   claimed?: { "display_name"?: String },
    /// };
    /// entity Certificate in [Role] {
    ///   id: String,
    ///   "email"?: String,
    /// };
    /// ```
    ///
    /// Each attribute Cedar sees is optional, `user_editable` ones in `claimed`. A
    /// machine certificate is a `Certificate`
    /// (see [`CedarAuthorizer`](crate::CedarAuthorizer#client-certificates-certificate)):
    /// it has the same attributes, filled from its `certificate` sources, but no
    /// `claimed`, which a user sets in a stored profile. Entity types and `Role` resolve
    /// in the namespace, so the service's own schema declares them;
    /// [`CedarAuthorizer::with_identity_schema`](crate::CedarAuthorizer::with_identity_schema)
    /// merges the two.
    ///
    /// ```
    /// use jenny_security::identity::IdentitySchema;
    ///
    /// let schema: IdentitySchema = serde_json::from_value(serde_json::json!({
    ///     "roles": { "type": { "set": "string" }, "from": [{ "claim": "roles" }] },
    /// })).unwrap();
    /// let text = schema.cedar_schema(Some("Shop"));
    /// assert!(text.starts_with("namespace Shop {"));
    /// assert!(text.contains(r#""roles"?: Set<String>,"#));
    /// assert!(text.contains("entity Certificate in [Role] {"));
    /// ```
    pub fn cedar_schema(&self, namespace: Option<&str>) -> String {
        self.cedar_schema_with_parents(namespace, &["Role"])
    }

    /// [`cedar_schema`](Self::cedar_schema), with `User` and `Certificate` members of
    /// `parents`: `Role`, and `Scope` too when stored scopes are configured.
    pub(crate) fn cedar_schema_with_parents(
        &self,
        namespace: Option<&str>,
        parents: &[&str],
    ) -> String {
        let indent = if namespace.is_some() { "  " } else { "" };
        let mut out = String::new();
        if let Some(namespace) = namespace {
            let _ = writeln!(out, "namespace {namespace} {{");
        }
        for (entity, with_claimed) in [(USER_TYPE, true), (CERTIFICATE_TYPE, false)] {
            let _ = writeln!(
                out,
                "{indent}entity {entity} in [{}] {{",
                parents.join(", ")
            );
            let _ = writeln!(out, "{indent}  id: String,");
            let mut claimed = BTreeMap::new();
            for (name, attribute) in self.attributes.iter().filter(|(_, a)| a.cedar) {
                if attribute.user_editable {
                    claimed.insert(name.clone(), attribute.kind.clone());
                    continue;
                }
                let _ = write!(out, "{indent}  \"{name}\"?: ");
                attribute.kind.render(&mut out);
                out.push_str(",\n");
            }
            if with_claimed {
                let _ = write!(out, "{indent}  claimed?: ");
                AttributeType::Record(claimed).render(&mut out);
                out.push_str(",\n");
            }
            let _ = writeln!(out, "{indent}}};");
        }
        if namespace.is_some() {
            out.push_str("}\n");
        }
        out
    }

    /// What Cedar sees of `principal`'s attributes and claimed values: the declared ones
    /// Cedar may see, conformed to their types, each with its type. Claimed values only
    /// for `user_editable` attributes, attributes only for the others.
    pub(crate) fn cedar_view<'a>(
        &'a self,
        principal: &Principal,
    ) -> (Vec<CedarValue<'a>>, Vec<CedarValue<'a>>) {
        let mut attributes = Vec::new();
        let mut claimed = Vec::new();
        for (name, attribute) in self.attributes.iter().filter(|(_, a)| a.cedar) {
            let (map, into) = if attribute.user_editable {
                (principal.claimed(), &mut claimed)
            } else {
                (principal.attributes(), &mut attributes)
            };
            if let Some(value) = map.get(name).and_then(|v| attribute.kind.conform(v)) {
                into.push((name.as_str(), &attribute.kind, value));
            }
        }
        (attributes, claimed)
    }
}

/// A declared attribute Cedar sees: its name, its type and its conformed value.
pub(crate) type CedarValue<'a> = (&'a str, &'a AttributeType, Value);

/// An attribute declaration as written, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct RawAttribute {
    #[serde(rename = "type")]
    kind: Value,
    #[serde(default)]
    from: Vec<RawSource>,
    #[serde(default)]
    user_editable: bool,
    #[serde(default = "yes")]
    cedar: bool,
    #[serde(default)]
    on_api_key: OnApiKey,
}

fn yes() -> bool {
    true
}

/// A source as written: exactly one of its kinds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    claim: Option<String>,
    #[serde(rename = "if")]
    condition: Option<String>,
    userinfo: Option<String>,
    profile: Option<String>,
    certificate: Option<String>,
}

impl RawSource {
    fn check(self, attribute: &str) -> Result<Source, IdentitySchemaError> {
        let refuse = |reason: String| IdentitySchemaError::new(attribute, reason);
        let kinds: Vec<&str> = [
            ("claim", self.claim.is_some()),
            ("userinfo", self.userinfo.is_some()),
            ("profile", self.profile.is_some()),
            ("certificate", self.certificate.is_some()),
        ]
        .into_iter()
        .filter_map(|(kind, set)| set.then_some(kind))
        .collect();
        match kinds.as_slice() {
            ["claim"] => {
                let path = self.claim.expect("checked").parse().map_err(refuse)?;
                let condition = self
                    .condition
                    .map(|path| path.parse())
                    .transpose()
                    .map_err(refuse)?;
                Ok(Source::Claim { path, condition })
            }
            ["userinfo"] if self.condition.is_none() => {
                let path = self.userinfo.expect("checked").parse().map_err(refuse)?;
                Ok(Source::Userinfo { path })
            }
            [kind] if self.condition.is_some() => Err(refuse(format!(
                "`if` applies to a claim source, not to `{kind}`"
            ))),
            ["profile"] => {
                let name = self.profile.expect("checked");
                if name != attribute {
                    return Err(refuse(format!(
                        "`{{ profile: {name} }}`: a profile source reads the attribute's own \
                         name, `{{ profile: {attribute} }}`, which is what admins write"
                    )));
                }
                Ok(Source::Profile { name })
            }
            ["certificate"] => {
                let field = self.certificate.expect("checked");
                if !CERTIFICATE_FIELDS.contains(&field.as_str()) {
                    return Err(refuse(format!(
                        "`{{ certificate: {field} }}` is not a certificate field: one of {}",
                        CERTIFICATE_FIELDS.join(", ")
                    )));
                }
                Ok(Source::Certificate { field })
            }
            [kind] => Err(refuse(format!("`{kind}` sources are not supported"))),
            [] => Err(refuse(
                "a source needs one of claim, userinfo, profile or certificate".into(),
            )),
            several => Err(refuse(format!(
                "a source has one kind, not {}",
                several.join(" and ")
            ))),
        }
    }
}

impl TryFrom<BTreeMap<String, RawAttribute>> for IdentitySchema {
    type Error = IdentitySchemaError;

    fn try_from(raw: BTreeMap<String, RawAttribute>) -> Result<Self, Self::Error> {
        let mut attributes = BTreeMap::new();
        for (name, declared) in raw {
            let refuse = |reason: String| IdentitySchemaError::new(&name, reason);
            if RESERVED.contains(&name.as_str()) {
                return Err(refuse(format!(
                    "`{name}` is reserved: the principal's id, and the record of its claimed values"
                )));
            }
            if !is_identifier(&name) {
                return Err(refuse(
                    "not a name Cedar can read (letters, digits and `_`, not starting with a digit \
                     or `__`)"
                        .into(),
                ));
            }
            let kind = AttributeType::parse(&declared.kind).map_err(refuse)?;
            let from = declared
                .from
                .into_iter()
                .map(|source| source.check(&name))
                .collect::<Result<Vec<_>, _>>()?;
            if declared.user_editable && !from.is_empty() {
                return Err(refuse(
                    "a user_editable attribute has no trusted value, so it takes no sources: \
                     its value is what the user set (principal.claimed)"
                        .into(),
                ));
            }
            if !declared.user_editable && from.is_empty() {
                return Err(refuse(
                    "no sources (`from`), and not user_editable: nothing could supply it".into(),
                ));
            }
            if declared.on_api_key == OnApiKey::Reread
                && !declared.user_editable
                && !from
                    .iter()
                    .any(|source| matches!(source, Source::Profile { .. }))
            {
                return Err(refuse(
                    "`on_api_key: reread` reads the key owner's stored profile, and it has no \
                     profile source: an API key would never carry it"
                        .into(),
                ));
            }
            attributes.insert(
                name,
                Attribute {
                    kind,
                    from,
                    user_editable: declared.user_editable,
                    cedar: declared.cedar,
                    on_api_key: declared.on_api_key,
                },
            );
        }
        let needs_profiles = attributes.values().any(|attribute| {
            attribute.user_editable
                || attribute
                    .from
                    .iter()
                    .any(|source| matches!(source, Source::Profile { .. }))
        });
        let needs_userinfo = attributes.values().any(|attribute| {
            attribute
                .from
                .iter()
                .any(|source| matches!(source, Source::Userinfo { .. }))
        });
        let rereads = attributes
            .values()
            .any(|attribute| attribute.on_api_key == OnApiKey::Reread);
        Ok(Self {
            attributes,
            needs_profiles,
            needs_userinfo,
            rereads,
        })
    }
}

/// Letters, digits and `_`, not starting with a digit, and not with `__`, which Cedar's
/// JSON entity format reserves for its escapes (`__entity`).
fn is_identifier(name: &str) -> bool {
    if name.starts_with("__") {
        return false;
    }
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// An [`Authenticator`] that resolves the principal another one returns through an
/// [`IdentitySchema`]: the declared attributes from their sources, and nothing else.
///
/// ```
/// use std::sync::Arc;
/// use jenny_core::domain::{AuthenticationError, Credentials, Principal};
/// use jenny_core::port::outbound::Authenticator;
/// use jenny_security::identity::{IdentityAuthenticator, IdentitySchema};
///
/// struct Claims;
/// #[async_trait::async_trait]
/// impl Authenticator for Claims {
///     async fn authenticate(&self, _: &Credentials) -> Result<Principal, AuthenticationError> {
///         Ok(Principal::builder("u-1")
///             .with_attribute("email", "ada@example.com")
///             .with_attribute("email_verified", false)
///             .with_attribute("realm_access", serde_json::json!({ "roles": ["Writer"] }))
///             .build())
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")] async fn main() {
/// let schema: IdentitySchema = serde_json::from_value(serde_json::json!({
///     "roles": { "type": { "set": "string" }, "from": [{ "claim": "realm_access.roles" }] },
///     "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
/// })).unwrap();
/// let authenticator = IdentityAuthenticator::new(Arc::new(Claims), schema);
/// let principal = authenticator.authenticate(&Credentials::ApiKey("k".into())).await.unwrap();
/// assert_eq!(principal.roles(), ["Writer"]);
/// assert!(!principal.has_attribute("email"));            // not verified
/// assert!(!principal.has_attribute("email_verified"));   // not declared
/// # }
/// ```
#[derive(Clone)]
pub struct IdentityAuthenticator {
    inner: Arc<dyn Authenticator>,
    schema: Arc<IdentitySchema>,
    profiles: Option<Arc<CachedProfiles>>,
    userinfo: Option<Arc<Userinfo>>,
}

impl IdentityAuthenticator {
    /// `inner`'s principals, resolved through `schema`.
    ///
    /// Wrap an authenticator once. An `inner` that already resolves through a schema
    /// would hand this one only the declared attributes, so a source naming a claim that
    /// is not itself declared (`if: email_verified`, `claim: realm_access.roles`) would
    /// find nothing the second time.
    pub fn new(inner: Arc<dyn Authenticator>, schema: impl Into<Arc<IdentitySchema>>) -> Self {
        Self {
            inner,
            schema: schema.into(),
            profiles: None,
            userinfo: None,
        }
    }

    /// Read each principal's stored profile through `profiles`, for `profile` sources
    /// and `user_editable` attributes. Without it those are always absent. It is read
    /// only when the schema [needs profiles](IdentitySchema::needs_profiles), and never
    /// for a system principal.
    ///
    /// For a signed key, only when an attribute is
    /// [`on_api_key: reread`](IdentitySchema::rereads).
    ///
    /// A principal whose profile cannot be loaded still authenticates, without the
    /// profile's values (see [`CachedProfiles::cached`]).
    pub fn with_profiles(mut self, profiles: Arc<CachedProfiles>) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// Ask the identity provider's `userinfo` endpoint, for `userinfo` sources. Without
    /// it those are always absent. It is asked only when the schema
    /// [needs it](IdentitySchema::needs_userinfo), only for a bearer token, and never for
    /// a system principal. See [`userinfo`](crate::userinfo) for what a failure does.
    pub fn with_userinfo(mut self, userinfo: Arc<Userinfo>) -> Self {
        self.userinfo = Some(userinfo);
        self
    }

    /// The schema principals are resolved through.
    pub fn schema(&self) -> &IdentitySchema {
        &self.schema
    }
}

impl fmt::Debug for IdentityAuthenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityAuthenticator")
            .field("schema", &self.schema)
            .field("profiles", &self.profiles.is_some())
            .field("userinfo", &self.userinfo)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Authenticator for IdentityAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        let principal = self.inner.authenticate(credentials).await?;
        // A signed key's snapshot stands without any store, unless an attribute is
        // re-read for it.
        let signed_key = principal
            .credential()
            .is_some_and(|credential| credential.kind() == CredentialKind::SignedKey);
        let needs_profile = if signed_key {
            self.schema.rereads()
        } else {
            self.schema.needs_profiles()
        };
        let profile = match &self.profiles {
            // A machine certificate has no profile of its own; the one under its id is a
            // user's.
            Some(profiles)
                if !principal.is_system() && !principal.is_certificate() && needs_profile =>
            {
                profiles.cached(principal.id()).await
            }
            _ => None,
        };
        let userinfo = match (&self.userinfo, credentials) {
            // A bearer token only: an API key, a signed key or a certificate is no
            // token to present to the provider.
            (Some(userinfo), Credentials::JsonWebToken(token))
                if !principal.is_system() && self.schema.needs_userinfo() =>
            {
                userinfo.fetch(token, &principal).await?
            }
            _ => None,
        };
        Ok(self
            .schema
            .resolve_from(principal, profile.as_deref(), userinfo.as_deref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::domain::{CredentialDescriptor, CredentialKind};
    use serde_json::json;

    fn schema(declared: Value) -> IdentitySchema {
        serde_json::from_value(declared).unwrap()
    }

    fn refused(declared: Value) -> String {
        serde_json::from_value::<IdentitySchema>(declared)
            .unwrap_err()
            .to_string()
    }

    fn principal(claims: Value) -> Principal {
        let Value::Object(claims) = claims else {
            panic!("claims are an object")
        };
        Principal::builder("u-1").with_attributes(claims).build()
    }

    #[test]
    fn the_first_source_that_applies_wins() {
        let schema = schema(json!({
            "roles": { "type": { "set": "string" }, "from": [
                { "claim": "realm_access.roles" },
                { "claim": "groups" },
                { "claim": "roles" },
            ] },
        }));
        let both = principal(json!({
            "realm_access": { "roles": ["Realm"] },
            "groups": ["Group"],
        }));
        assert_eq!(schema.resolve(both).roles(), ["Realm"]);
        let groups_only = principal(json!({ "groups": ["Group"], "roles": ["Role"] }));
        assert_eq!(schema.resolve(groups_only).roles(), ["Group"]);
        // A nested path whose parent is not an object is absent.
        let flat = principal(json!({ "realm_access": "x", "roles": ["Role"] }));
        assert_eq!(schema.resolve(flat).roles(), ["Role"]);
        // `null` is absent too.
        let null = principal(json!({ "realm_access": { "roles": null }, "groups": ["G"] }));
        assert_eq!(schema.resolve(null).roles(), ["G"]);
        assert!(schema.resolve(principal(json!({}))).roles().is_empty());
    }

    #[test]
    fn an_if_must_hold_json_true() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [
                { "claim": "email", "if": "email_verified" },
                { "claim": "upn" },
            ] },
        }));
        let email = |claims: Value| {
            schema
                .resolve(principal(claims))
                .attribute::<String>("email")
        };
        assert_eq!(
            email(json!({ "email": "a@x", "email_verified": true })).as_deref(),
            Some("a@x")
        );
        assert_eq!(
            email(json!({ "email": "a@x", "email_verified": false })),
            None
        );
        assert_eq!(
            email(json!({ "email": "a@x", "email_verified": "true" })),
            None
        );
        assert_eq!(email(json!({ "email": "a@x" })), None);
        // A source whose `if` fails gives way to the next one.
        assert_eq!(
            email(json!({ "email": "a@x", "email_verified": false, "upn": "u@x" })).as_deref(),
            Some("u@x")
        );
        // And a nested `if`.
        let nested = self::schema(json!({
            "email": { "type": "string", "from": [{ "claim": "email", "if": "ext.verified" }] },
        }));
        let resolved = nested.resolve(principal(
            json!({ "email": "a@x", "ext": { "verified": true } }),
        ));
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("a@x")
        );
    }

    #[test]
    fn each_type_matches_its_values_and_nothing_else() {
        let entity = AttributeType::Entity("Team".into());
        let cases: [(AttributeType, Value, Option<Value>); 15] = [
            (AttributeType::String, json!("a"), Some(json!("a"))),
            (AttributeType::String, json!(1), None),
            (AttributeType::Long, json!(42), Some(json!(42))),
            (AttributeType::Long, json!(-1), Some(json!(-1))),
            (AttributeType::Long, json!(1.5), None),
            (AttributeType::Long, json!("42"), None),
            (AttributeType::Long, json!(u64::MAX), None),
            (AttributeType::Bool, json!(true), Some(json!(true))),
            (AttributeType::Bool, json!("true"), None),
            (entity.clone(), json!("t-1"), Some(json!("t-1"))),
            (entity, json!({ "id": "t-1" }), None),
            (
                AttributeType::Set(Box::new(AttributeType::Long)),
                json!([1, 2]),
                Some(json!([1, 2])),
            ),
            (
                AttributeType::Set(Box::new(AttributeType::Long)),
                json!([1, "2"]),
                None,
            ),
            (
                AttributeType::Set(Box::new(AttributeType::Long)),
                json!(1),
                None,
            ),
            (
                AttributeType::Set(Box::new(AttributeType::Set(Box::new(
                    AttributeType::String,
                )))),
                json!([["a"], []]),
                Some(json!([["a"], []])),
            ),
        ];
        for (kind, value, expected) in cases {
            assert_eq!(kind.conform(&value), expected, "{kind:?} / {value}");
        }
    }

    #[test]
    fn a_record_checks_its_declared_fields_and_drops_the_rest() {
        let schema = schema(json!({
            "address": {
                "type": { "record": {
                    "country": "string",
                    "floors": { "set": "long" },
                    "geo": { "record": { "lat": "long" } },
                } },
                "from": [{ "claim": "address" }, { "claim": "fallback" }],
            },
            "teams": {
                "type": { "set": { "record": { "id": { "entity": "Team" } } } },
                "from": [{ "claim": "teams" }],
            },
        }));
        let resolved = schema.resolve(principal(json!({
            "address": {
                "country": "DE",
                "floors": [1, 2],
                "geo": { "lat": 52, "lng": 13 },
                "street": "secret",
            },
            "teams": [{ "id": "t-1", "name": "Ops" }, {}],
        })));
        assert_eq!(
            resolved.raw_attribute("address"),
            Some(&json!({ "country": "DE", "floors": [1, 2], "geo": { "lat": 52 } }))
        );
        assert_eq!(
            resolved.raw_attribute("teams"),
            Some(&json!([{ "id": "t-1" }, {}]))
        );

        // A declared field of the wrong type fails the record, and the next source is tried.
        let resolved = listened(|| {
            schema.resolve(principal(json!({
                "address": { "country": "DE", "floors": ["one"] },
                "fallback": { "country": "FR" },
            })))
        });
        assert_eq!(
            resolved.raw_attribute("address"),
            Some(&json!({ "country": "FR" }))
        );
    }

    #[test]
    fn undeclared_claims_are_dropped_and_the_rest_is_kept() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [{ "claim": "email" }] },
            "display_name": { "type": "string", "user_editable": true },
        }));
        let credential = CredentialDescriptor::new(CredentialKind::JsonWebToken).with_id("jti-1");
        let raw = Principal::builder("u-1")
            .with_attribute("email", "a@x")
            .with_attribute("issuer", "https://idp")
            .with_attribute("audience", ["svc"])
            .with_attribute("display_name", "Trusted?")
            .with_claimed("display_name", "From the token")
            .build()
            .with_credential(credential.clone());
        let resolved = schema.resolve(raw);
        assert_eq!(resolved.id(), "u-1");
        // The credential is kept, marked as now carrying resolved attributes.
        assert!(!credential.has_resolved_attributes());
        assert_eq!(
            resolved.credential(),
            Some(&credential.clone().with_resolved_attributes())
        );
        assert_eq!(
            resolved.attributes().keys().collect::<Vec<_>>(),
            vec!["email"]
        );
        // A user_editable attribute has no trusted value, and its claimed one comes
        // from a profile, not from the inner principal.
        assert!(resolved.claimed().is_empty());

        // The service itself is not resolved.
        let system = Principal::system("svc", "tasks").with_roles(["Maintenance"]);
        assert_eq!(schema.resolve(system.clone()), system);
    }

    #[test]
    fn a_mismatch_is_logged_without_the_value() {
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
            .with_ansi(false)
            .finish();
        let schema = schema(json!({
            "level": { "type": "long", "from": [{ "claim": "level" }, { "claim": "lvl" }] },
        }));
        let resolved = tracing::subscriber::with_default(subscriber, || {
            // A sibling test may have hit the callsite with no subscriber listening,
            // leaving its interest cached as disabled.
            tracing::callsite::rebuild_interest_cache();
            schema.resolve(principal(json!({ "level": "very-secret-value", "lvl": 3 })))
        });
        assert_eq!(resolved.attribute::<i64>("level"), Some(3));
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("attribute=level"), "{log}");
        assert!(log.contains("source=claim:level"), "{log}");
        assert!(!log.contains("very-secret-value"), "{log}");
    }

    #[test]
    fn invalid_declarations_are_refused_naming_the_attribute() {
        let cases = [
            (
                json!({ "id": { "type": "string", "from": [{ "claim": "sub" }] } }),
                "`id`",
                "reserved",
            ),
            (
                json!({ "claimed": { "type": "string", "user_editable": true } }),
                "`claimed`",
                "reserved",
            ),
            (
                json!({ "dept": { "type": "text", "from": [{ "claim": "d" }] } }),
                "`dept`",
                "unknown type `text`",
            ),
            (
                json!({ "dept": { "type": { "map": "string" }, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "unknown type `map`",
            ),
            (
                json!({ "dept": { "type": { "set": "strin" }, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "unknown type `strin`",
            ),
            (
                json!({ "dept": { "type": { "entity": "not a type" }, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "entity type",
            ),
            (
                json!({ "dept": { "type": "string" } }),
                "`dept`",
                "no sources",
            ),
            (
                json!({ "dept": { "type": "string", "from": [] } }),
                "`dept`",
                "no sources",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "a..b" }] } }),
                "`dept`",
                "not a claim path",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "" }] } }),
                "`dept`",
                "not a claim path",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "a", "if": ".b" }] } }),
                "`dept`",
                "not a claim path",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "a b" }] } }),
                "`dept`",
                "not a claim path",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "userinfo": "a..b" }] } }),
                "`dept`",
                "not a claim path",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "userinfo": "d", "if": "x" }] } }),
                "`dept`",
                "`if` applies to a claim source",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "profile": "department" }] } }),
                "`dept`",
                "the attribute's own name",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "profile": "dept", "if": "x" }] } }),
                "`dept`",
                "`if` applies to a claim source",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "certificate": "common_name" }] } }),
                "`dept`",
                "not a certificate field",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "certificate": "san_email", "if": "x" }] } }),
                "`dept`",
                "`if` applies to a claim source",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "d" }], "on_api_key": "reread" } }),
                "`dept`",
                "no profile source",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "claim": "a", "profile": "b" }] } }),
                "`dept`",
                "one kind",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "if": "a" }] } }),
                "`dept`",
                "needs one of",
            ),
            (
                json!({ "dept": { "type": "string", "user_editable": true, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "takes no sources",
            ),
            (
                json!({ "dept": { "type": "string", "user_editable": true, "from": [{ "profile": "dept" }] } }),
                "`dept`",
                "takes no sources",
            ),
            (
                json!({ "my-dept": { "type": "string", "from": [{ "claim": "d" }] } }),
                "`my-dept`",
                "not a name",
            ),
            (
                json!({ "dept": { "type": { "record": { "a-b": "string" } }, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "record field `a-b`",
            ),
            (
                json!({ "__dept": { "type": "string", "from": [{ "claim": "d" }] } }),
                "`__dept`",
                "not a name",
            ),
            (
                json!({ "dept": { "type": { "record": { "__entity": "string" } }, "from": [{ "claim": "d" }] } }),
                "`dept`",
                "record field `__entity`",
            ),
        ];
        for (declared, attribute, reason) in cases {
            let error = refused(declared.clone());
            assert!(
                error.contains(attribute) && error.contains(reason),
                "{declared} → {error}"
            );
        }
        // So is an unknown `on_api_key`.
        assert!(
            serde_json::from_value::<IdentitySchema>(
                json!({ "dept": { "type": "string", "from": [{ "profile": "dept" }], "on_api_key": "always" } })
            )
            .is_err()
        );
        // An unknown key is a serde error, before any attribute is looked at.
        assert!(
            serde_json::from_value::<IdentitySchema>(
                json!({ "dept": { "type": "string", "from": [{ "claim": "d" }], "source": 1 } })
            )
            .is_err()
        );
    }

    #[test]
    fn the_shorthand_set_type_and_defaults() {
        let schema = schema(json!({
            "roles": { "type": "set<string>", "from": [{ "claim": "roles" }] },
            "hidden": { "type": "bool", "from": [{ "claim": "h" }], "cedar": false },
        }));
        let roles = schema.attribute("roles").unwrap();
        assert_eq!(
            roles.kind(),
            &AttributeType::Set(Box::new(AttributeType::String))
        );
        assert!(roles.cedar());
        assert!(!roles.user_editable());
        assert_eq!(roles.sources().len(), 1);
        assert_eq!(roles.sources()[0].to_string(), "claim:roles");
        assert!(!schema.attribute("hidden").unwrap().cedar());
    }

    #[test]
    fn the_cedar_schema_declares_user_and_certificate() {
        let schema = schema(json!({
            "roles": { "type": { "set": "string" }, "from": [{ "claim": "roles" }] },
            "email": { "type": "string", "from": [{ "claim": "email" }] },
            "level": { "type": "long", "from": [{ "claim": "level" }] },
            "team": { "type": { "entity": "Team" }, "from": [{ "claim": "team" }] },
            "address": { "type": { "record": { "country": "string" } }, "from": [{ "claim": "a" }] },
            "hidden": { "type": "bool", "from": [{ "claim": "h" }], "cedar": false },
            "display_name": { "type": "string", "user_editable": true },
            "secret_note": { "type": "string", "user_editable": true, "cedar": false },
        }));
        assert_eq!(
            schema.cedar_schema(None),
            "entity User in [Role] {\n\
             \x20 id: String,\n\
             \x20 \"address\"?: { \"country\"?: String },\n\
             \x20 \"email\"?: String,\n\
             \x20 \"level\"?: Long,\n\
             \x20 \"roles\"?: Set<String>,\n\
             \x20 \"team\"?: Team,\n\
             \x20 claimed?: { \"display_name\"?: String },\n\
             };\n\
             entity Certificate in [Role] {\n\
             \x20 id: String,\n\
             \x20 \"address\"?: { \"country\"?: String },\n\
             \x20 \"email\"?: String,\n\
             \x20 \"level\"?: Long,\n\
             \x20 \"roles\"?: Set<String>,\n\
             \x20 \"team\"?: Team,\n\
             };\n"
        );
        let namespaced = schema.cedar_schema(Some("Shop"));
        assert!(namespaced.starts_with("namespace Shop {\n  entity User in [Role] {\n"));
        assert!(namespaced.ends_with("  };\n}\n"));
        // Each parses, and merges with a fragment that declares the types it refers to.
        let fragment = |text: &str| {
            cedar_policy::SchemaFragment::from_cedarschema_str(text)
                .unwrap_or_else(|e| panic!("{text}\n{e:?}"))
                .0
        };
        for (service, generated) in [
            ("entity Role; entity Team;", schema.cedar_schema(None)),
            (
                "namespace Shop { entity Role; entity Team; }",
                schema.cedar_schema(Some("Shop")),
            ),
            ("entity Role;", self::schema(json!({})).cedar_schema(None)),
        ] {
            let _ = cedar_policy::Schema::from_schema_fragments([
                fragment(service),
                fragment(&generated),
            ])
            .unwrap_or_else(|e| panic!("{generated}\n{e:?}"));
        }
    }

    /// `f` under a subscriber that listens and discards, so a `warn!` it hits never
    /// has its interest cached as disabled for `a_mismatch_is_logged_without_the_value`.
    fn listened<T>(f: impl FnOnce() -> T) -> T {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, f)
    }

    fn stored(attributes: Value, claimed: Value) -> Profile {
        let mut profile = Profile::new("u-1");
        for (name, value) in attributes.as_object().unwrap() {
            profile.set_attribute(name.clone(), value.clone());
        }
        for (name, value) in claimed.as_object().unwrap() {
            profile.set_claimed(name.clone(), value.clone());
        }
        profile
    }

    #[test]
    fn claims_and_profiles_take_their_turn_in_the_order_written() {
        let schema = schema(json!({
            "department": { "type": "string", "from": [{ "claim": "dept" }, { "profile": "department" }] },
            "level": { "type": "long", "from": [{ "profile": "level" }, { "claim": "level" }] },
        }));
        assert!(schema.needs_profiles());
        let profile = stored(json!({ "department": "stored", "level": 7 }), json!({}));
        // The claim comes first for `department`, the profile for `level`.
        let resolved = schema.resolve_with(
            principal(json!({ "dept": "token", "level": 1 })),
            Some(&profile),
        );
        assert_eq!(
            resolved.attribute::<String>("department").as_deref(),
            Some("token")
        );
        assert_eq!(resolved.attribute::<i64>("level"), Some(7));
        // Without the claim, the profile; without the profile, the claim.
        let resolved = schema.resolve_with(principal(json!({ "level": 1 })), Some(&profile));
        assert_eq!(
            resolved.attribute::<String>("department").as_deref(),
            Some("stored")
        );
        let resolved = schema.resolve_with(principal(json!({ "level": 1 })), None);
        assert!(!resolved.has_attribute("department"));
        assert_eq!(resolved.attribute::<i64>("level"), Some(1));
        // A stored value of the wrong type gives way to the next source, as a claim does.
        let wrong = stored(json!({ "level": "seven" }), json!({}));
        let resolved =
            listened(|| schema.resolve_with(principal(json!({ "level": 1 })), Some(&wrong)));
        assert_eq!(resolved.attribute::<i64>("level"), Some(1));
        // The profile's claimed map is never a trusted source.
        let claimed = stored(json!({}), json!({ "department": "mine" }));
        let resolved = schema.resolve_with(principal(json!({})), Some(&claimed));
        assert!(!resolved.has_attribute("department"));
        assert!(resolved.claimed().is_empty());

        let claims_only = self::schema(json!({
            "email": { "type": "string", "from": [{ "claim": "email" }] },
        }));
        assert!(!claims_only.needs_profiles());
    }

    #[test]
    fn claimed_values_are_never_promoted_to_attributes() {
        let schema = schema(json!({
            "display_name": { "type": "string", "user_editable": true },
            "tags": { "type": { "set": "string" }, "user_editable": true },
            "email": { "type": "string", "from": [{ "claim": "email" }] },
        }));
        assert!(schema.needs_profiles());
        let profile = stored(
            // An admin-written value under a user_editable name is not read either.
            json!({ "display_name": "Admin says" }),
            json!({ "display_name": "Ada", "tags": ["a", 1], "email": "claimed@x" }),
        );
        let resolved = listened(|| {
            schema.resolve_with(
                principal(json!({ "display_name": "Token says", "email": "a@x" })),
                Some(&profile),
            )
        });
        assert_eq!(resolved.claimed().get("display_name"), Some(&json!("Ada")));
        assert!(!resolved.has_attribute("display_name"));
        // A claimed value of the wrong type is left out.
        assert!(!resolved.claimed().contains_key("tags"));
        // Only user_editable attributes have claimed values.
        assert!(!resolved.claimed().contains_key("email"));
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("a@x")
        );
        assert_eq!(
            resolved.attributes().keys().collect::<Vec<_>>(),
            vec!["email"]
        );
        assert_eq!(
            schema
                .user_editable()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["display_name", "tags"]
        );
        // The service itself is never resolved, profile or not.
        let system = Principal::system("svc", "tasks");
        assert_eq!(schema.resolve_with(system.clone(), Some(&profile)), system);
    }

    fn with_credential(principal: Principal, kind: CredentialKind) -> Principal {
        principal.with_credential(CredentialDescriptor::new(kind))
    }

    /// `principal` as a machine certificate, as the certificate authenticator makes one.
    fn machine(principal: Principal) -> Principal {
        Principal::builder(principal.id())
            .with_attributes(principal.attributes().clone())
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate))
    }

    #[test]
    fn certificate_fields_fill_string_and_set_attributes() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [{ "certificate": "san_email" }] },
            "emails": { "type": { "set": "string" }, "from": [{ "certificate": "san_email" }] },
            "spiffe": { "type": "string", "from": [{ "certificate": "san_uri" }] },
            "dn": { "type": "string", "from": [{ "certificate": "subject" }] },
            "valid_until": { "type": "long", "from": [{ "certificate": "not_after" }] },
        }));
        assert!(!schema.needs_profiles() && !schema.needs_userinfo());
        let fields = json!({
            "subject": "CN=orders,O=Shop",
            "san_email": ["ops@shop.example", "oncall@shop.example"],
            "san_uri": [],
            "not_after": 1_900_000_000u64,
        });
        let resolved = schema.resolve(with_credential(
            principal(fields.clone()),
            CredentialKind::Certificate,
        ));
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("ops@shop.example")
        );
        assert_eq!(
            resolved.attribute::<Vec<String>>("emails").unwrap(),
            ["ops@shop.example", "oncall@shop.example"]
        );
        // An empty list is absent.
        assert!(!resolved.has_attribute("spiffe"));
        assert_eq!(
            resolved.attribute::<String>("dn").as_deref(),
            Some("CN=orders,O=Shop")
        );
        assert_eq!(
            resolved.attribute::<i64>("valid_until"),
            Some(1_900_000_000)
        );
        assert_eq!(
            schema.attribute("email").unwrap().sources()[0].to_string(),
            "certificate:san_email"
        );
        // A machine certificate's fields too, and it stays a machine certificate.
        let machine = schema.resolve(machine(principal(fields.clone())));
        assert!(machine.is_certificate());
        assert_eq!(machine.attributes(), resolved.attributes());
        assert!(
            !resolved.is_certificate(),
            "a user's certificate stays a user"
        );

        // A token's claims of the same names are no certificate's fields.
        for kind in [
            Some(CredentialKind::JsonWebToken),
            Some(CredentialKind::ApiKey),
            Some(CredentialKind::SignedKey),
            None,
        ] {
            let raw = principal(fields.clone());
            let raw = match kind {
                Some(kind) => with_credential(raw, kind),
                None => raw,
            };
            let resolved = schema.resolve(raw);
            assert!(resolved.attributes().is_empty(), "{kind:?}: {resolved:?}");
        }
    }

    #[test]
    fn a_certificate_caller_never_reads_the_profile_stored_under_its_id() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [{ "certificate": "san_email" }, { "profile": "email" }] },
            "team": { "type": "string", "from": [{ "profile": "team" }, { "certificate": "subject" }] },
            "roles": { "type": { "set": "string" }, "from": [{ "profile": "roles" }] },
            "display_name": { "type": "string", "user_editable": true },
        }));
        // The user u-1's profile: what admins wrote, and what u-1 said about themselves.
        let profile = stored(
            json!({ "email": "stored@x", "team": "Ops", "roles": ["Admin"] }),
            json!({ "display_name": "U One" }),
        );
        let certificate = |fields: Value| machine(principal(fields));

        // The machine certificate u-1 is not the user u-1 (ADR-023): its sources only.
        let resolved = schema.resolve_with(
            certificate(json!({ "san_email": ["cert@x"], "subject": "CN=a" })),
            Some(&profile),
        );
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("cert@x")
        );
        assert_eq!(
            resolved.attribute::<String>("team").as_deref(),
            Some("CN=a")
        );
        assert!(resolved.roles().is_empty(), "{resolved:?}");
        assert!(resolved.claimed().is_empty(), "{resolved:?}");
        assert!(resolved.is_certificate());
        // No email SAN: absent, not the profile's.
        let resolved = schema.resolve_with(
            certificate(json!({ "san_email": [], "subject": "CN=a" })),
            Some(&profile),
        );
        assert!(!resolved.has_attribute("email"));

        // The user u-1 has its profile.
        for kind in [Some(CredentialKind::JsonWebToken), None] {
            let raw = principal(json!({}));
            let raw = match kind {
                Some(kind) => with_credential(raw, kind),
                None => raw,
            };
            let resolved = schema.resolve_with(raw, Some(&profile));
            assert_eq!(
                resolved.attribute::<String>("email").as_deref(),
                Some("stored@x"),
                "{kind:?}"
            );
            assert_eq!(resolved.attribute::<String>("team").as_deref(), Some("Ops"));
            assert_eq!(resolved.roles(), ["Admin"]);
            assert_eq!(
                resolved.claimed().get("display_name"),
                Some(&json!("U One"))
            );
        }

        // A certificate a listed CA issued to u-1 is the user u-1 (ADR-023 Decisions 6):
        // its profile and its certificate's fields, each in the declared order.
        let resolved = schema.resolve_with(
            with_credential(
                principal(json!({ "san_email": ["cert@x"], "subject": "CN=a" })),
                CredentialKind::Certificate,
            ),
            Some(&profile),
        );
        assert!(!resolved.is_certificate());
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("cert@x")
        );
        assert_eq!(resolved.attribute::<String>("team").as_deref(), Some("Ops"));
        assert_eq!(resolved.roles(), ["Admin"]);
        assert_eq!(
            resolved.claimed().get("display_name"),
            Some(&json!("U One"))
        );
    }

    fn api_key_schema() -> IdentitySchema {
        schema(json!({
            "department": {
                "type": "string",
                "from": [{ "claim": "dept" }, { "profile": "department" }],
                "on_api_key": "reread",
            },
            "level": {
                "type": "long",
                "from": [{ "claim": "lvl" }, { "profile": "level" }],
            },
            "roles": { "type": { "set": "string" }, "from": [{ "claim": "groups" }] },
            "display_name": { "type": "string", "user_editable": true },
            "nickname": { "type": "string", "user_editable": true, "on_api_key": "reread" },
        }))
    }

    #[test]
    fn a_signed_keys_snapshot_stands_unless_an_attribute_is_reread() {
        let schema = api_key_schema();
        assert!(schema.rereads());
        assert_eq!(
            schema.attribute("level").unwrap().on_api_key(),
            OnApiKey::Snapshot
        );
        assert_eq!(
            schema.attribute("department").unwrap().on_api_key(),
            OnApiKey::Reread
        );
        // What minting over HTTP recorded: the owner's resolved attributes, and its
        // claimed values apart.
        let key = Principal::builder("u-1")
            .with_attribute("department", "Minted")
            .with_attribute("level", 3)
            .with_attribute("groups", ["Writer"])
            .with_claimed("display_name", "Ada at minting")
            .with_claimed("nickname", "ada")
            .build()
            .with_credential(
                CredentialDescriptor::new(CredentialKind::SignedKey).with_resolved_attributes(),
            );
        let profile = stored(
            json!({ "department": "Now", "level": 9 }),
            json!({ "display_name": "Ada now", "nickname": "countess" }),
        );
        let resolved = schema.resolve_with(key.clone(), Some(&profile));
        // `snapshot`: the minted value under its own name, not the profile's.
        assert_eq!(resolved.attribute::<i64>("level"), Some(3));
        // ...and failing that, its claim sources over the snapshot.
        assert_eq!(resolved.roles(), ["Writer"]);
        // `reread`: the profile's now, whatever the snapshot says.
        assert_eq!(
            resolved.attribute::<String>("department").as_deref(),
            Some("Now")
        );
        // Claimed values stay claimed: the snapshot's, or the profile's when reread.
        assert_eq!(
            resolved.claimed().get("display_name"),
            Some(&json!("Ada at minting"))
        );
        assert_eq!(resolved.claimed().get("nickname"), Some(&json!("countess")));
        assert!(!resolved.has_attribute("display_name"));
        assert!(!resolved.has_attribute("nickname"));
        // A reread attribute whose profile did not load is absent; the snapshot does
        // not stand in for it.
        let resolved = schema.resolve_with(key, None);
        assert!(!resolved.has_attribute("department"));
        assert!(!resolved.claimed().contains_key("nickname"));
        assert_eq!(resolved.attribute::<i64>("level"), Some(3));

        // An operator's `--attr` key holds raw values: the claim sources read them, and
        // a value under the attribute's own name does not stand by itself.
        let operator = with_credential(
            principal(json!({ "lvl": 2, "dept": "Ignored", "groups": 1 })),
            CredentialKind::SignedKey,
        );
        let resolved = listened(|| schema.resolve_with(operator, None));
        assert_eq!(resolved.attribute::<i64>("level"), Some(2));
        assert!(!resolved.has_attribute("department"));
        assert!(resolved.roles().is_empty());
        let verified = self::schema(json!({
            "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
        }));
        let raw = principal(json!({ "email": "a@x", "email_verified": false }));
        let resolved = verified.resolve(with_credential(raw.clone(), CredentialKind::SignedKey));
        assert!(
            !resolved.has_attribute("email"),
            "an operator's key passes `if` too"
        );
        // Minted for a caller, the snapshot's `email` was verified when it was resolved.
        let minted = raw.with_credential(
            CredentialDescriptor::new(CredentialKind::SignedKey).with_resolved_attributes(),
        );
        assert_eq!(
            verified
                .resolve(minted)
                .attribute::<String>("email")
                .as_deref(),
            Some("a@x")
        );
    }

    #[test]
    fn a_hashed_keys_record_acts_as_claims_unless_an_attribute_is_reread() {
        let schema = api_key_schema();
        let key = with_credential(
            principal(json!({ "dept": "Record", "groups": ["Reader"], "display_name": "x" })),
            CredentialKind::ApiKey,
        );
        let profile = stored(
            json!({ "department": "Now", "level": 9 }),
            json!({ "display_name": "Ada now", "nickname": "countess" }),
        );
        let resolved = schema.resolve_with(key.clone(), Some(&profile));
        // `snapshot`: the record, then the profile, as for a token.
        assert_eq!(resolved.attribute::<i64>("level"), Some(9));
        assert_eq!(resolved.roles(), ["Reader"]);
        // `reread`: the record's `dept` is ignored.
        assert_eq!(
            resolved.attribute::<String>("department").as_deref(),
            Some("Now")
        );
        assert_eq!(
            resolved.claimed().get("display_name"),
            Some(&json!("Ada now"))
        );
        assert!(!resolved.has_attribute("display_name"));
        let resolved = schema.resolve_with(key, None);
        assert!(!resolved.has_attribute("department"));
        assert!(resolved.claimed().is_empty());

        // A token is unaffected by on_api_key: its claim comes first.
        let token = with_credential(
            principal(json!({ "dept": "Token" })),
            CredentialKind::JsonWebToken,
        );
        let resolved = schema.resolve_with(token, Some(&profile));
        assert_eq!(
            resolved.attribute::<String>("department").as_deref(),
            Some("Token")
        );
    }

    #[test]
    fn userinfo_never_applies_to_an_api_key() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [{ "userinfo": "email" }, { "claim": "email" }] },
        }));
        let answer = json!({ "sub": "u-1", "email": "info@x" });
        for kind in [CredentialKind::ApiKey, CredentialKind::SignedKey] {
            let resolved = schema.resolve_from(
                with_credential(principal(json!({ "email": "key@x" })), kind),
                None,
                answer.as_object(),
            );
            assert_eq!(
                resolved.attribute::<String>("email").as_deref(),
                Some("key@x")
            );
        }
    }

    #[tokio::test]
    async fn the_authenticator_resolves_what_the_inner_one_returns() {
        struct Fixed(Result<Principal, String>);
        #[async_trait]
        impl Authenticator for Fixed {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                self.0.clone().map_err(AuthenticationError::unauthenticated)
            }
        }
        let schema = schema(json!({
            "roles": { "type": { "set": "string" }, "from": [{ "claim": "groups" }] },
        }));
        let credentials = Credentials::ApiKey("k".into());
        let accepted = IdentityAuthenticator::new(
            Arc::new(Fixed(Ok(principal(json!({ "groups": ["G"], "x": 1 }))))),
            schema.clone(),
        );
        let resolved = accepted.authenticate(&credentials).await.unwrap();
        assert_eq!(resolved.roles(), ["G"]);
        assert!(!resolved.has_attribute("x"));
        assert!(!resolved.has_attribute("groups"));

        let refused = IdentityAuthenticator::new(Arc::new(Fixed(Err("no".into()))), schema);
        assert_eq!(
            refused
                .authenticate(&credentials)
                .await
                .unwrap_err()
                .reason(),
            "no"
        );
    }

    #[test]
    fn userinfo_takes_its_turn_in_the_order_written() {
        let schema = schema(json!({
            "email": { "type": "string", "from": [
                { "claim": "email", "if": "email_verified" },
                { "userinfo": "email" },
            ] },
            "country": { "type": "string", "from": [{ "userinfo": "address.country" }, { "claim": "c" }] },
        }));
        assert!(schema.needs_userinfo());
        assert!(!schema.needs_profiles());
        let userinfo = json!({ "sub": "u-1", "email": "info@x", "address": { "country": "DE" } });
        let userinfo = userinfo.as_object().unwrap();
        // The verified claim first; userinfo's `address.country` before the claim.
        let resolved = schema.resolve_from(
            principal(json!({ "email": "token@x", "email_verified": true, "c": "FR" })),
            None,
            Some(userinfo),
        );
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("token@x")
        );
        assert_eq!(
            resolved.attribute::<String>("country").as_deref(),
            Some("DE")
        );
        // Unverified, userinfo's.
        let resolved = schema.resolve_from(
            principal(json!({ "email": "token@x" })),
            None,
            Some(userinfo),
        );
        assert_eq!(
            resolved.attribute::<String>("email").as_deref(),
            Some("info@x")
        );
        // Without userinfo, its sources are absent and the next one applies.
        let resolved = schema.resolve_from(principal(json!({ "c": "FR" })), None, None);
        assert!(!resolved.has_attribute("email"));
        assert_eq!(
            resolved.attribute::<String>("country").as_deref(),
            Some("FR")
        );
        assert_eq!(
            schema.attribute("country").unwrap().sources()[0].to_string(),
            "userinfo:address.country"
        );
    }

    mod userinfo {
        use super::*;
        use crate::remote::test_server::serve;
        use crate::userinfo::UserinfoConfig;
        use std::time::Duration;

        /// The inner authenticator: every credential is `u-1`, whose token expires in
        /// a minute.
        struct Anyone;
        #[async_trait]
        impl Authenticator for Anyone {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(Principal::builder("u-1")
                    .with_attribute("expiration", crate::remote::now() + 60)
                    .build())
            }
        }

        fn resolving(url: &str, required: bool) -> IdentityAuthenticator {
            let config: UserinfoConfig = serde_json::from_value(json!({
                "url": format!("{url}/userinfo"),
                "required": required,
                "timeout": 1,
            }))
            .unwrap();
            IdentityAuthenticator::new(
                Arc::new(Anyone),
                super::schema(json!({
                    "email": { "type": "string", "from": [{ "userinfo": "email" }] },
                })),
            )
            .with_userinfo(Arc::new(config.load().unwrap()))
        }

        #[tokio::test]
        async fn it_enriches_bearer_tokens_only() {
            let server = serve(Duration::ZERO, |_| {
                (
                    200,
                    "application/json",
                    json!({ "sub": "u-1", "email": "a@x" }).to_string(),
                )
            })
            .await;
            let authenticator = resolving(&server.url, false);
            let principal = authenticator
                .authenticate(&Credentials::JsonWebToken("opaque".into()))
                .await
                .unwrap();
            assert_eq!(
                principal.attribute::<String>("email").as_deref(),
                Some("a@x")
            );
            for credentials in [
                Credentials::ApiKey("k".into()),
                Credentials::Certificate(jenny_core::domain::ClientCertificate::new(
                    b"x".to_vec(),
                    [],
                )),
            ] {
                let principal = authenticator.authenticate(&credentials).await.unwrap();
                assert!(!principal.has_attribute("email"));
            }
            assert_eq!(server.calls(), 1, "never for API keys or certificates");

            // A schema without userinfo sources never calls it.
            let quiet = IdentityAuthenticator::new(
                Arc::new(Anyone),
                super::schema(
                    json!({ "email": { "type": "string", "from": [{ "claim": "email" }] } }),
                ),
            )
            .with_userinfo(resolving(&server.url, false).userinfo.unwrap());
            quiet
                .authenticate(&Credentials::JsonWebToken("other".into()))
                .await
                .unwrap();
            assert_eq!(server.calls(), 1);
        }

        #[tokio::test]
        async fn a_failure_is_absent_unless_required_and_neither_the_token_nor_the_answer_is_logged()
         {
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
                .with_ansi(false)
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            tracing::callsite::rebuild_interest_cache();

            let down = serve(Duration::ZERO, |_| {
                (502, "text/plain", "secret-body".into())
            })
            .await;
            let optional = resolving(&down.url, false);
            let principal = optional
                .authenticate(&Credentials::JsonWebToken("token-4711".into()))
                .await
                .unwrap();
            assert!(!principal.has_attribute("email"));

            let required = resolving(&down.url, true);
            let error = required
                .authenticate(&Credentials::JsonWebToken("token-4711".into()))
                .await
                .unwrap_err();
            assert!(error.is_unavailable());
            assert_eq!(
                error.retry_after(),
                Some(crate::remote::DEFAULT_FAILURE_TTL)
            );

            let mismatch = serve(Duration::ZERO, |_| {
                (
                    200,
                    "application/json",
                    json!({ "sub": "u-2", "email": "mallory@x" }).to_string(),
                )
            })
            .await;
            let principal = resolving(&mismatch.url, true)
                .authenticate(&Credentials::JsonWebToken("token-4711".into()))
                .await
                .unwrap();
            assert!(!principal.has_attribute("email"));

            let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
            assert!(log.contains("userinfo failed"), "{log}");
            assert!(log.contains("is discarded"), "{log}");
            for secret in ["token-4711", "secret-body", "mallory", "u-2"] {
                assert!(!log.contains(secret), "{secret} in {log}");
            }
        }
    }
}
