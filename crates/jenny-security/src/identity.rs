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
//! An attribute's sources are tried in the order written. The first one that applies
//! supplies the value, and the rest are not looked at. A `claim` source applies when:
//!
//! 1. its dotted path names a value in the inner principal's attributes
//!    (`realm_access.roles` is `roles` inside the `realm_access` object). A JWT's
//!    registered claims are there as `issuer`, `audience`, `expiration`, `not_before`,
//!    `issued_at`, `token_id` and `authorizing_party`; `null` counts as absent;
//! 2. its `if`, when it has one, names a value that is JSON `true` (a missing value,
//!    `false` or the string `"true"` all fail it);
//! 3. the value matches the declared type: `string`, `bool`; `long`, a JSON integer;
//!    `{ entity: <Type> }`, a string, the entity's id; `{ set: <type> }`, an array whose
//!    elements all match; `{ record: { <field>: <type> } }`, an object whose declared
//!    fields match where present. A record's undeclared fields are dropped.
//!
//! A value of the wrong type is logged at `warn`, naming the attribute and the source
//! but never the value, and the next source is tried. An attribute no source supplies is
//! absent, so a policy that reads it denies. Every undeclared claim is dropped, the
//! registered ones included.
//!
//! ### The `claimed` namespace
//!
//! A `user_editable` attribute is what the user says about themselves. It has no
//! trusted value: it never appears as `principal.<name>`, only as
//! `principal.claimed.<name>` (and [`Principal::claimed`] in code), so that no policy
//! trusts what a user typed by accident. Its value comes from the user's stored profile,
//! which jenny does not read yet; until then it is absent. So it takes no `claim`
//! sources.
//!
//! ### Cedar
//!
//! The same declaration generates Cedar's `User` entity type
//! ([`cedar_schema`](IdentitySchema::cedar_schema)), which
//! [`CedarAuthorizer::with_identity_schema`](crate::CedarAuthorizer::with_identity_schema)
//! merges into the service's schema. Types are Cedar's, so `{ set: string }` is
//! `Set<String>` and `{ entity: Team }` is `Team`, in the authorizer's namespace.
//!
//! ### Not supported yet
//!
//! The `userinfo`, `profile` and `certificate` sources of ADR-024 are recognised, and
//! refused when the schema loads.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Display, Write};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;
use tracing::warn;

use jenny_core::domain::{AuthenticationError, Credentials, Principal};
use jenny_core::port::outbound::Authenticator;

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
}

/// One declared attribute.
#[derive(Clone, Debug, PartialEq)]
pub struct Attribute {
    kind: AttributeType,
    from: Vec<Source>,
    user_editable: bool,
    cedar: bool,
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
    fn render(&self, out: &mut String) {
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
}

impl Source {
    /// The value this source supplies from `claims`, if it applies at all; type aside.
    fn lookup<'a>(&self, claims: &'a HashMap<String, Value>) -> Option<&'a Value> {
        match self {
            Source::Claim { path, condition } => {
                if let Some(condition) = condition
                    && condition.lookup(claims) != Some(&Value::Bool(true))
                {
                    return None;
                }
                path.lookup(claims)
            }
        }
    }
}

impl Display for Source {
    /// The kind and its path, never a value: `claim:email`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Claim { path, .. } => write!(f, "claim:{path}"),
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
        let mut value = claims.get(first)?;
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

    /// `principal` with the declared attributes only, each from the first of its
    /// sources that applies (see [Precedence](self#precedence)). Its id, kind and
    /// credential are kept. A system principal is returned as it is: the service's own
    /// identity is not resolved through the schema (ADR-024).
    pub fn resolve(&self, principal: Principal) -> Principal {
        if principal.is_system() {
            return principal;
        }
        let claims = principal.attributes();
        let mut resolved = Principal::builder(principal.id());
        for (name, attribute) in &self.attributes {
            if attribute.user_editable {
                // No trusted value; the claimed one comes from a stored profile.
                continue;
            }
            for source in &attribute.from {
                let Some(value) = source.lookup(claims) else {
                    continue;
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
        let resolved = resolved.build();
        match principal.credential() {
            Some(credential) => resolved.with_credential(credential.clone()),
            None => resolved,
        }
    }

    /// Cedar's `User` entity type for this schema, in Cedar's schema syntax, inside
    /// `namespace { … }` when there is one:
    ///
    /// ```cedar
    /// entity User in [Role] {
    ///   id: String,
    ///   "email"?: String,
    ///   claimed?: { "display_name"?: String },
    /// };
    /// ```
    ///
    /// Each attribute Cedar sees is optional, `user_editable` ones in `claimed`. Entity
    /// types and `Role` resolve in the namespace, so the service's own schema declares
    /// them; [`CedarAuthorizer::with_identity_schema`](crate::CedarAuthorizer::with_identity_schema)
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
    /// ```
    pub fn cedar_schema(&self, namespace: Option<&str>) -> String {
        let indent = if namespace.is_some() { "  " } else { "" };
        let mut out = String::new();
        if let Some(namespace) = namespace {
            let _ = writeln!(out, "namespace {namespace} {{");
        }
        let _ = writeln!(out, "{indent}entity User in [Role] {{");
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
        let _ = write!(out, "{indent}  claimed?: ");
        AttributeType::Record(claimed).render(&mut out);
        out.push_str(",\n");
        let _ = writeln!(out, "{indent}}};");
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
            [kind] if self.condition.is_some() => Err(refuse(format!(
                "`if` applies to a claim source, not to `{kind}`"
            ))),
            [kind] => Err(refuse(format!(
                "`{kind}` sources are not supported yet (ADR-024)"
            ))),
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
                    "a user_editable attribute has no trusted value, so it takes no claim \
                     sources: the user sets it (principal.claimed)"
                        .into(),
                ));
            }
            if !declared.user_editable && from.is_empty() {
                return Err(refuse(
                    "no sources (`from`), and not user_editable: nothing could supply it".into(),
                ));
            }
            attributes.insert(
                name,
                Attribute {
                    kind,
                    from,
                    user_editable: declared.user_editable,
                    cedar: declared.cedar,
                },
            );
        }
        Ok(Self { attributes })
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
        }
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
        Ok(self.schema.resolve(principal))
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
        let resolved = schema.resolve(principal(json!({
            "address": { "country": "DE", "floors": ["one"] },
            "fallback": { "country": "FR" },
        })));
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
        assert_eq!(resolved.credential(), Some(&credential));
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
                json!({ "dept": { "type": "string", "from": [{ "userinfo": "dept" }] } }),
                "`dept`",
                "not supported yet",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "profile": "dept" }] } }),
                "`dept`",
                "not supported yet",
            ),
            (
                json!({ "dept": { "type": "string", "from": [{ "certificate": "san_email" }] } }),
                "`dept`",
                "not supported yet",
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
                "no claim sources",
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
    fn the_cedar_schema_declares_user() {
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

    #[tokio::test]
    async fn the_authenticator_resolves_what_the_inner_one_returns() {
        struct Fixed(Result<Principal, String>);
        #[async_trait]
        impl Authenticator for Fixed {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                self.0.clone().map_err(AuthenticationError)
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
            refused.authenticate(&credentials).await.unwrap_err().0,
            "no"
        );
    }
}
