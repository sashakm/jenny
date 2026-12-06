//! Who is calling, and the two ways that can fail.
//!
//! [`Principal`] is the identity a driving adapter attaches to an invocation and the
//! domain reads back out of the [`Context`](crate::port::Context) when a rule depends
//! on who is asking. It is deliberately a bag of claims rather than a fixed struct:
//! the framework cannot know whether your identities carry tenants, roles, scopes, or
//! employee numbers.
//!
//! The two failure types are kept apart because they mean genuinely different things
//! and map to different statuses:
//!
//! - [`AuthenticationError`] — "I could not work out who you are" (401), or "I cannot
//!   find out right now" (503), when a source authentication depends on is down.
//! - [`AuthorizationError`] — "I know who you are, and you may not do this" (403), or
//!   "I cannot decide right now" (503), when what the decision depends on is missing.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, fmt::Display, time::Duration};
use thiserror::Error;

/// The caller could not be identified.
///
/// Two cases, because they call for different answers: the credentials were refused
/// ([`Unauthenticated`](Self::Unauthenticated), HTTP 401), or something authentication
/// depends on, such as an identity provider's token introspection, could not be asked
/// ([`Unavailable`](Self::Unavailable), HTTP 503 with `Retry-After`). Only the first
/// says anything about the credentials.
///
/// ```
/// use std::time::Duration;
/// use jenny_core::domain::AuthenticationError;
///
/// let refused = AuthenticationError::unauthenticated("unknown api key");
/// assert!(!refused.is_unavailable());
/// assert_eq!(refused.to_string(), "unknown api key");
///
/// let down = AuthenticationError::unavailable("introspection timed out", Duration::from_secs(5));
/// assert_eq!(down.retry_after(), Some(Duration::from_secs(5)));
/// ```
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthenticationError {
    /// The credentials were refused: missing, malformed, expired, unknown.
    #[error("{0}")]
    Unauthenticated(String),
    /// Whether the credentials are good could not be found out, because a source
    /// authentication depends on failed. Worth retrying after `retry_after`.
    #[error("{reason}")]
    Unavailable {
        reason: String,
        retry_after: Duration,
    },
}

impl AuthenticationError {
    /// The credentials were refused.
    pub fn unauthenticated(reason: impl Into<String>) -> Self {
        Self::Unauthenticated(reason.into())
    }

    /// A source authentication depends on failed; ask again after `retry_after`.
    pub fn unavailable(reason: impl Into<String>, retry_after: Duration) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            retry_after,
        }
    }

    /// Why, for the logs, and for a 401's detail (a 503 logs it instead of sending it).
    /// Never the credentials.
    pub fn reason(&self) -> &str {
        match self {
            Self::Unauthenticated(reason) | Self::Unavailable { reason, .. } => reason,
        }
    }

    /// Whether this is [`Unavailable`](Self::Unavailable).
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    /// How long to wait before asking again, when [`Unavailable`](Self::Unavailable).
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Unavailable { retry_after, .. } => Some(*retry_after),
            Self::Unauthenticated(_) => None,
        }
    }
}

/// The caller is identified but not permitted, or whether they are could not be decided.
///
/// Two cases, like [`AuthenticationError`]'s: the policies deny the request
/// ([`Denied`](Self::Denied), HTTP 403), or what the decision depends on, such as stored
/// scopes that have not loaded or are past their `max_staleness`, is missing
/// ([`Unavailable`](Self::Unavailable), HTTP 503 with `Retry-After`). Both refuse: an
/// unavailable answer never allows anything, it only tells the caller that asking again
/// later may succeed.
///
/// ```
/// use std::time::Duration;
/// use jenny_core::domain::AuthorizationError;
///
/// let denied = AuthorizationError::denied("u-1 may not archive Note::\"7\"");
/// assert!(!denied.is_unavailable());
/// assert_eq!(denied.retry_after(), None);
/// assert_eq!(denied.to_string(), "u-1 may not archive Note::\"7\"");
///
/// let down = AuthorizationError::unavailable("the scopes have not loaded yet", Duration::from_secs(10));
/// assert_eq!(down.retry_after(), Some(Duration::from_secs(10)));
/// assert_eq!(down.reason(), "the scopes have not loaded yet");
/// ```
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthorizationError {
    /// The policies do not allow the request, or it could not be evaluated for a reason
    /// that asking again will not fix (a request the schema rejects, a failing `forbid`).
    #[error("{0}")]
    Denied(String),
    /// No decision could be made, because something it depends on is not available yet
    /// or any more. Worth retrying after `retry_after`.
    #[error("{reason}")]
    Unavailable {
        reason: String,
        retry_after: Duration,
    },
}

impl AuthorizationError {
    /// The policies deny the request.
    pub fn denied(reason: impl Into<String>) -> Self {
        Self::Denied(reason.into())
    }

    /// No decision can be made now; ask again after `retry_after`.
    pub fn unavailable(reason: impl Into<String>, retry_after: Duration) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            retry_after,
        }
    }

    /// Why, for the logs, and for a 403's detail (a 503 logs it instead of sending it).
    pub fn reason(&self) -> &str {
        match self {
            Self::Denied(reason) | Self::Unavailable { reason, .. } => reason,
        }
    }

    /// Whether this is [`Unavailable`](Self::Unavailable).
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    /// How long to wait before asking again, when [`Unavailable`](Self::Unavailable).
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Unavailable { retry_after, .. } => Some(*retry_after),
            Self::Denied(_) => None,
        }
    }
}

/// Raw credentials lifted off an inbound request, before they mean anything.
///
/// Extracting these is a per-protocol job (an HTTP `Authorization` header, a message
/// header, a CLI flag, a TLS handshake); verifying them is the job of an
/// [`Authenticator`](crate::port::outbound::Authenticator) implementation in a driven
/// adapter. This type is the handover point between the two.
///
/// A [`Certificate`](Self::Certificate) is never serialised or deserialised: it means
/// "the transport verified this chain" (or a trusted proxy in front of it did), which no
/// stored record or message may claim.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum Credentials {
    JsonWebToken(String),
    ApiKey(String),
    /// A client certificate chain the connection's TLS handshake verified against the
    /// server's client CA, or that a trusted proxy verified and forwarded in a header
    /// ([`ClientCertificate::forwarded_by`] tells the two apart, ADR-023). Only the
    /// server's listener and the REST adapter's credential lifting build one.
    #[serde(skip)]
    Certificate(ClientCertificate),
}

impl Credentials {
    /// The credential material itself, without the scheme: the token or the key.
    /// `None` for a [`Certificate`](Self::Certificate), which has no secret.
    pub fn secret(&self) -> Option<&str> {
        match self {
            Credentials::ApiKey(value) | Credentials::JsonWebToken(value) => Some(value),
            Credentials::Certificate(_) => None,
        }
    }
}

impl Display for Credentials {
    /// Renders the *scheme* only. The secret is never part of the display output, so
    /// that logging a `Credentials` cannot leak it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = match self {
            Credentials::ApiKey(_) => "ApiKey",
            Credentials::JsonWebToken(_) => "JsonWebToken",
            Credentials::Certificate(_) => "Certificate",
        };
        write!(f, "{scheme}")
    }
}

/// A client certificate chain, as the TLS handshake received and verified it, or as a
/// trusted proxy forwarded it: the leaf first, then whatever intermediates the client
/// sent, each as DER.
///
/// The core keeps the raw bytes only and parses nothing (ADR-001): what a certificate
/// says (its subject, SANs, issuer) is read by the authenticator that interprets it,
/// `jenny-security`'s among them. `jenny-server` puts one into the extensions of every
/// request on a connection that presented a verified client certificate; `jenny-rest`
/// makes a [`forwarded`](Self::forwarded) one from a header that a configured proxy
/// sent, after that proxy's TLS verified it. Cloning it is cheap.
///
/// ```
/// use jenny_core::domain::{ClientCertificate, Credentials};
///
/// let certificate = ClientCertificate::new(vec![0x30, 0x03], [vec![0x30, 0x01]]);
/// assert_eq!(certificate.leaf(), &[0x30, 0x03]);
/// assert_eq!(certificate.intermediates().len(), 1);
/// assert_eq!(certificate.forwarded_by(), None);
/// assert_eq!(Credentials::Certificate(certificate).to_string(), "Certificate");
///
/// let proxy = "10.0.0.7".parse().unwrap();
/// let forwarded = ClientCertificate::forwarded(vec![0x30, 0x03], [], proxy);
/// assert_eq!(forwarded.forwarded_by(), Some(proxy));
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct ClientCertificate(std::sync::Arc<CertificateChain>);

#[derive(PartialEq, Eq)]
struct CertificateChain {
    leaf: Vec<u8>,
    intermediates: Vec<Vec<u8>>,
    forwarded_by: Option<std::net::IpAddr>,
}

impl ClientCertificate {
    /// The leaf's DER and the intermediates' DER that followed it, in the order sent.
    pub fn new(leaf: impl Into<Vec<u8>>, intermediates: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Self(std::sync::Arc::new(CertificateChain {
            leaf: leaf.into(),
            intermediates: intermediates.into_iter().collect(),
            forwarded_by: None,
        }))
    }

    /// A chain that the proxy at `proxy` verified and forwarded in a header, rather than
    /// this server's own TLS handshake.
    pub fn forwarded(
        leaf: impl Into<Vec<u8>>,
        intermediates: impl IntoIterator<Item = Vec<u8>>,
        proxy: std::net::IpAddr,
    ) -> Self {
        Self(std::sync::Arc::new(CertificateChain {
            leaf: leaf.into(),
            intermediates: intermediates.into_iter().collect(),
            forwarded_by: Some(proxy),
        }))
    }

    /// The address of the trusted proxy that forwarded this chain, or `None` when the
    /// server's own TLS handshake verified it.
    pub fn forwarded_by(&self) -> Option<std::net::IpAddr> {
        self.0.forwarded_by
    }

    /// The end-entity certificate, as DER.
    pub fn leaf(&self) -> &[u8] {
        &self.0.leaf
    }

    /// The intermediates the client sent after the leaf, as DER; often none.
    pub fn intermediates(&self) -> &[Vec<u8>] {
        &self.0.intermediates
    }
}

impl std::fmt::Debug for ClientCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientCertificate")
            .field("leaf_bytes", &self.0.leaf.len())
            .field("intermediates", &self.0.intermediates.len())
            .field("forwarded_by", &self.0.forwarded_by)
            .finish()
    }
}

/// What a [`Principal`] authenticated with.
///
/// Set by the authenticator that verified the credential, never by serde, so a stored
/// record or an event cannot claim one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CredentialKind {
    /// A JWT from an identity provider.
    JsonWebToken,
    /// An API key looked up, hashed, in a store.
    ApiKey,
    /// A signed API key the service minted itself (ADR-023): verified against a public
    /// key in memory, and possibly restricted to scopes and actions.
    SignedKey,
    /// A client certificate the TLS handshake verified, or a trusted proxy forwarded
    /// (ADR-023). `CedarAuthorizer` makes its principal an entity of its own type,
    /// `Certificate`, rather than a `User`, so no policy for a user of the same id
    /// matches it, and it cannot mint signed keys.
    Certificate,
    /// An opaque bearer token the identity provider vouched for through token
    /// introspection (RFC 7662, ADR-024).
    OpaqueToken,
}

impl CredentialKind {
    /// A stable name: `jwt`, `opaque_token`, `api_key`, `signed_key`, `certificate`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::JsonWebToken => "jwt",
            Self::OpaqueToken => "opaque_token",
            Self::ApiKey => "api_key",
            Self::SignedKey => "signed_key",
            Self::Certificate => "certificate",
        }
    }
}

impl Display for CredentialKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The credential a [`Principal`] authenticated with: its kind, its id where it has one
/// (a token's or a key's `jti`, a certificate's `<issuer>/<serial>`), and what it is restricted to.
///
/// Authenticators set it ([`Principal::with_credential`]), authorizers read it.
/// `CedarAuthorizer` refuses every request outside a credential's
/// [`scopes`](Self::scopes) or [`actions`](Self::actions), whatever the service's
/// policies permit. `None` for either means unrestricted; an empty list allows nothing.
/// Its [`kind`](Self::kind) says how the caller authenticated, never who it is: a
/// [`Certificate`](CredentialKind::Certificate) credential belongs to a machine
/// certificate ([`PrincipalKind::Certificate`]) or to a user whose certificate a listed
/// CA issued ([`PrincipalKind::User`], ADR-023 Decisions 6). The principal's kind, not
/// the credential's, picks its entity type. Since it is never serialised, a principal
/// restored from an event or a record has none.
///
/// It holds no secret: never the key or token itself.
///
/// ```
/// use jenny_core::domain::{CredentialDescriptor, CredentialKind, Principal};
///
/// let key = CredentialDescriptor::new(CredentialKind::SignedKey)
///     .with_id("k-17")
///     .with_scopes(["project-1"]);
/// let principal = Principal::builder("u-1").build().with_credential(key);
/// let credential = principal.credential().unwrap();
/// assert_eq!(credential.kind(), CredentialKind::SignedKey);
/// assert_eq!(credential.scopes(), Some(&["project-1".to_string()][..]));
/// assert_eq!(credential.actions(), None);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialDescriptor {
    kind: CredentialKind,
    id: Option<String>,
    scopes: Option<Vec<String>>,
    actions: Option<Vec<String>>,
    resolved_attributes: bool,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl CredentialDescriptor {
    /// A credential of `kind`, with no id and no restrictions.
    pub fn new(kind: CredentialKind) -> Self {
        Self {
            kind,
            id: None,
            scopes: None,
            actions: None,
            resolved_attributes: false,
            expires_at: None,
        }
    }

    /// When it stops being valid: a token's or key's `exp`, a certificate's `notAfter`.
    /// [`Context::with_principal`](crate::port::Context::with_principal) records it as
    /// the context's [`CredentialExpiry`](crate::port::CredentialExpiry), at which a
    /// stream ends (ADR-022).
    pub fn with_expires_at(mut self, at: chrono::DateTime<chrono::Utc>) -> Self {
        self.expires_at = Some(at);
        self
    }

    /// The same, from seconds since the Unix epoch, as JWTs and certificates state it.
    /// A time `chrono` cannot represent leaves it unset.
    pub fn with_expires_at_unix(self, seconds: u64) -> Self {
        match i64::try_from(seconds)
            .ok()
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        {
            Some(at) => self.with_expires_at(at),
            None => self,
        }
    }

    /// When it stops being valid; `None` for a credential that does not expire.
    pub fn expires_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.expires_at
    }

    /// Mark the attributes it carries as already resolved through the service's
    /// identity attribute schema, each under its declared name: a signed key minted
    /// for an authenticated caller, whose snapshot is that caller's resolved attributes
    /// (ADR-024). Without it, what a credential carries is raw claims.
    pub fn with_resolved_attributes(mut self) -> Self {
        self.resolved_attributes = true;
        self
    }

    /// Whether the attributes it carries were [already resolved](Self::with_resolved_attributes).
    pub fn has_resolved_attributes(&self) -> bool {
        self.resolved_attributes
    }

    /// The credential's own id, such as a `jti`.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Restrict it to the `Scope` entities with these ids.
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }

    /// Restrict it to the actions with these names.
    pub fn with_actions(mut self, actions: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.actions = Some(actions.into_iter().map(Into::into).collect());
        self
    }

    pub fn kind(&self) -> CredentialKind {
        self.kind
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The ids of the `Scope` entities a request's resource must be in, if restricted.
    pub fn scopes(&self) -> Option<&[String]> {
        self.scopes.as_deref()
    }

    /// The actions a request must be one of, if restricted.
    pub fn actions(&self) -> Option<&[String]> {
        self.actions.as_deref()
    }

    /// Whether it restricts anything at all.
    pub fn is_restricted(&self) -> bool {
        self.scopes.is_some() || self.actions.is_some()
    }
}

/// Which kind of identity a [`Principal`] is.
///
/// The kind is not part of the id, because an id is a string any credential can carry:
/// a JWT whose `sub` is `System[my-notes/tasks]` is still a user. Policy engines see the
/// kind as a separate entity type (`User`, `System`, `Certificate` in Cedar), which no
/// token can forge (ADR-033).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PrincipalKind {
    /// Someone or something that authenticated: a token's subject, an API key's owner,
    /// a user whose client certificate a listed CA issued (ADR-023 Decisions 6), or a
    /// caller restored from an event. Every authenticator builds these.
    #[default]
    User,
    /// The service itself, acting on its own: a scheduled task, an inbound event
    /// handler. Only [`Principal::system`] builds one.
    System,
    /// A machine that authenticated with a client certificate: named by the
    /// certificate, never the user of its id (ADR-023 Decisions 4 and 5). Only
    /// [`PrincipalBuilder::build_certificate`] builds one, which the certificate
    /// authenticator and inbound `envelope` call (and identity resolution, rebuilding
    /// a machine certificate with its resolved attributes).
    Certificate,
}

/// An identity interacting with the service.
///
/// Carries a stable `id` plus whatever else the authenticating adapter knew — JWT
/// claims, API-key metadata, tenant assignments. Domain code reads attributes by name
/// and type; nothing forces a shape on them.
///
/// It also has a [`kind`](Self::kind): a [`User`](PrincipalKind::User), as most
/// authenticators and [`PrincipalBuilder::build`] build, the service itself
/// ([`Principal::system`]), or a machine certificate
/// ([`PrincipalBuilder::build_certificate`]). The kind is never serialised or
/// deserialised, so a stored API-key record or a JWT always yields a user.
///
/// The [`credential`](Self::credential) it authenticated with is not serialised either:
/// an authenticator sets it, and a principal restored from anywhere else has none.
///
/// ### Attributes and claimed values
///
/// [`attributes`](Self::attributes) are what a trusted source said: a credential's
/// claims, an identity provider, an admin. [`claimed`](Self::claimed) values are what
/// the user said about themselves (ADR-024), kept in a map of their own so that nothing
/// reading an attribute can mistake one for the other: [`attribute`](Self::attribute)
/// and [`attributes`](Self::attributes) never return a claimed value. Cedar sees them as
/// `principal.<name>` and `principal.claimed.<name>`.
///
/// Serialised, claimed values are a nested `claimed` object, present only when there are
/// any; the attributes sit beside `id`, as before:
///
/// ```
/// use jenny_core::domain::Principal;
/// use serde_json::json;
///
/// let principal = Principal::builder("u-1")
///     .with_attribute("email", "ada@example.com")
///     .with_claimed("display_name", "Ada")
///     .build();
/// assert_eq!(principal.attribute::<String>("display_name"), None);
/// assert_eq!(principal.claimed()["display_name"], json!("Ada"));
///
/// let json = serde_json::to_value(&principal).unwrap();
/// assert_eq!(json, json!({
///     "id": "u-1",
///     "email": "ada@example.com",
///     "claimed": { "display_name": "Ada" },
/// }));
/// assert_eq!(serde_json::from_value::<Principal>(json).unwrap(), principal);
/// ```
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(from = "PrincipalRecord")]
pub struct Principal {
    id: String,
    #[serde(skip)]
    kind: PrincipalKind,
    #[serde(skip)]
    credential: Option<CredentialDescriptor>,
    #[serde(flatten)]
    attributes: HashMap<String, Value>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    claimed: HashMap<String, Value>,
}

/// What a [`Principal`] deserialises from: an id under one of its names, and everything
/// else flat. A `claimed` object becomes the claimed values; a `claimed` that is not an
/// object stays an attribute, as it was before claimed values existed.
#[derive(Deserialize)]
struct PrincipalRecord {
    #[serde(alias = "sub", alias = "user_id", alias = "userId")]
    id: String,
    #[serde(default, flatten)]
    attributes: HashMap<String, Value>,
}

impl From<PrincipalRecord> for Principal {
    fn from(record: PrincipalRecord) -> Self {
        let mut attributes = record.attributes;
        let claimed = match attributes.remove(CLAIMED) {
            Some(Value::Object(claimed)) => claimed.into_iter().collect(),
            Some(other) => {
                attributes.insert(CLAIMED.to_string(), other);
                HashMap::new()
            }
            None => HashMap::new(),
        };
        Principal {
            id: record.id,
            kind: PrincipalKind::User,
            credential: None,
            attributes,
            claimed,
        }
    }
}

/// The name claimed values are serialised and shown to policies under.
const CLAIMED: &str = "claimed";

impl Principal {
    /// The service acting on its own, as `component`: `"tasks"` for scheduled tasks,
    /// `"events"` for inbound event handlers.
    ///
    /// Its [`id`](Self::id) is `<service>/<component>` and it displays as
    /// `System[<service>/<component>]`, which is also what an event it raises carries as
    /// `caller-subject`. Cedar addresses it as `System::"<service>/<component>"`.
    ///
    /// ```
    /// use jenny_core::domain::{Principal, PrincipalKind};
    ///
    /// let tasks = Principal::system("my-notes", "tasks");
    /// assert_eq!(tasks.kind(), PrincipalKind::System);
    /// assert_eq!(tasks.id(), "my-notes/tasks");
    /// assert_eq!(tasks.to_string(), "System[my-notes/tasks]");
    /// ```
    pub fn system(service: impl AsRef<str>, component: impl AsRef<str>) -> Self {
        Self {
            id: format!("{}/{}", service.as_ref(), component.as_ref()),
            kind: PrincipalKind::System,
            credential: None,
            attributes: HashMap::new(),
            claimed: HashMap::new(),
        }
    }

    /// Record the credential this principal authenticated with. Authenticators call it;
    /// see [`CredentialDescriptor`].
    pub fn with_credential(mut self, credential: CredentialDescriptor) -> Self {
        self.credential = Some(credential);
        self
    }

    /// The credential this principal authenticated with, if an authenticator said.
    /// `None` for system principals and for principals built or deserialised directly.
    pub fn credential(&self) -> Option<&CredentialDescriptor> {
        self.credential.as_ref()
    }

    /// Replace the principal's [`roles`](Self::roles). The runtime gives system
    /// principals the roles configured under `system.roles`.
    pub fn with_roles(mut self, roles: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let roles: Vec<String> = roles.into_iter().map(Into::into).collect();
        self.attributes.remove("groups");
        self.attributes
            .insert("roles".to_string(), Value::from(roles));
        self
    }

    /// Whether this is a user or the service itself.
    pub fn kind(&self) -> PrincipalKind {
        self.kind
    }

    /// `true` for the service acting on its own ([`Principal::system`]).
    pub fn is_system(&self) -> bool {
        self.kind == PrincipalKind::System
    }

    /// `true` for a machine certificate: its [`kind`](Self::kind) is
    /// [`Certificate`](PrincipalKind::Certificate).
    ///
    /// Such a caller shares nothing with the user of the same id (ADR-023): it is
    /// `Certificate` in Cedar, a [`MemberKind::Certificate`](super::scope::MemberKind)
    /// member of scopes, has no stored profile, and its [`subject`](Self::subject) is
    /// `Certificate[<id>]`. A user who authenticated with a certificate a listed CA
    /// issued is a [`User`](PrincipalKind::User), not one of these, though its
    /// credential is a [`Certificate`](CredentialKind::Certificate) too.
    pub fn is_certificate(&self) -> bool {
        self.kind == PrincipalKind::Certificate
    }

    /// How the principal is named as the caller of something, such as in an event's
    /// `caller-subject` header: always its kind and its [`id`](Self::id), as
    /// `User[<id>]`, `System[<id>]` for the service itself, or `Certificate[<id>]` for a
    /// machine certificate ([`is_certificate`](Self::is_certificate)). The id is written as it is: the kind
    /// is read from the tag alone, so no id can name another kind (ADR-023 Decisions 5).
    ///
    /// ```
    /// use jenny_core::domain::Principal;
    ///
    /// assert_eq!(Principal::builder("u-7").build().subject(), "User[u-7]");
    /// assert_eq!(Principal::system("my-notes", "tasks").subject(), "System[my-notes/tasks]");
    /// // A user whose id looks like a system principal is still a user.
    /// assert_eq!(
    ///     Principal::builder("System[my-notes/tasks]").build().subject(),
    ///     "User[System[my-notes/tasks]]"
    /// );
    /// ```
    pub fn subject(&self) -> String {
        match self.kind {
            PrincipalKind::System => format!("System[{}]", self.id),
            PrincipalKind::Certificate => format!("Certificate[{}]", self.id),
            PrincipalKind::User => format!("User[{}]", self.id),
        }
    }

    /// The (ideally unique) identifier of this identity.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Read an attribute, deserialised into `T`. `None` when absent or the wrong shape.
    pub fn attribute<T>(&self, key: &str) -> Option<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        self.attributes
            .get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// Read an attribute without deserialising it.
    pub fn raw_attribute(&self, key: &str) -> Option<&Value> {
        self.attributes.get(key)
    }

    pub fn has_attribute(&self, key: &str) -> bool {
        self.attributes.contains_key(key)
    }

    /// The attributes trusted sources supplied. Never includes a
    /// [claimed](Self::claimed) value.
    pub fn attributes(&self) -> &HashMap<String, Value> {
        &self.attributes
    }

    /// What the user said about themselves (ADR-024): values of attributes declared
    /// `user_editable`, as the user set them. Kept apart from the
    /// [attributes](Self::attributes), so that no policy or rule trusts one by accident.
    pub fn claimed(&self) -> &HashMap<String, Value> {
        &self.claimed
    }

    /// The identity's role names.
    ///
    /// Reads `roles` first, then `groups`, so that principals minted from OIDC tokens
    /// (which conventionally carry `roles`) and from directory-backed stores (which
    /// conventionally carry `groups`) both work without the caller having to know
    /// which one it got. Returns an empty slice's worth of roles when neither is
    /// present.
    pub fn roles(&self) -> Vec<String> {
        self.attribute("roles")
            .or_else(|| self.attribute("groups"))
            .unwrap_or_default()
    }

    /// `true` when [`roles`](Self::roles) contains `role`.
    pub fn has_role(&self, role: &str) -> bool {
        self.roles().iter().any(|held| held == role)
    }

    /// Start building a principal. Same as [`PrincipalBuilder::new`].
    pub fn builder(id: impl Into<String>) -> PrincipalBuilder {
        PrincipalBuilder::new(id)
    }
}

impl Display for Principal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_system() {
            return write!(f, "System[{}]", self.id);
        }
        let name: String = self
            .attribute("name")
            .or_else(|| self.attribute("preferred_username"))
            .unwrap_or_else(|| self.id.clone());
        write!(f, "Principal({name})")
    }
}

#[derive(Debug, Clone)]
pub struct PrincipalBuilder {
    id: String,
    attributes: HashMap<String, Value>,
    claimed: HashMap<String, Value>,
}

impl PrincipalBuilder {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            attributes: HashMap::default(),
            claimed: HashMap::default(),
        }
    }

    /// Insert or replace a [claimed](Principal::claimed) value: what the user said
    /// about themselves. It never becomes an attribute. Values that cannot be
    /// serialised are skipped.
    pub fn with_claimed(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        if let Ok(json) = serde_json::to_value(value) {
            self.claimed.insert(key.into(), json);
        }
        self
    }

    /// Insert or replace a single attribute. Values that cannot be serialised are
    /// skipped rather than failing the build.
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        if let Ok(json) = serde_json::to_value(value) {
            self.attributes.insert(key.into(), json);
        }
        self
    }

    /// Insert or replace several attributes at once.
    pub fn with_attributes(
        mut self,
        attrs: impl IntoIterator<Item = (impl Into<String>, impl Serialize)>,
    ) -> Self {
        self.attributes.extend(
            attrs
                .into_iter()
                .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|v| (k.into(), v))),
        );
        self
    }

    /// Always a [`User`](PrincipalKind::User): only [`Principal::system`] makes the
    /// service itself, and only [`build_certificate`](Self::build_certificate) a
    /// machine certificate.
    pub fn build(self) -> Principal {
        self.build_as(PrincipalKind::User)
    }

    /// A machine certificate ([`PrincipalKind::Certificate`]): `Certificate::"<id>"` in
    /// Cedar, never the user of its id (ADR-023 Decisions 4 and 5). Only the client
    /// certificate authenticator, for a certificate no listed CA issued, and inbound
    /// `envelope`, for an event's `Certificate[<id>]` caller, make one; identity
    /// resolution calls it to keep a machine certificate one.
    ///
    /// ```
    /// use jenny_core::domain::{Principal, PrincipalKind};
    ///
    /// let orders = Principal::builder("orders").build_certificate();
    /// assert_eq!(orders.kind(), PrincipalKind::Certificate);
    /// assert!(orders.is_certificate());
    /// assert_eq!(orders.subject(), "Certificate[orders]");
    /// ```
    pub fn build_certificate(self) -> Principal {
        self.build_as(PrincipalKind::Certificate)
    }

    fn build_as(self, kind: PrincipalKind) -> Principal {
        Principal {
            id: self.id,
            kind,
            credential: None,
            attributes: self.attributes,
            claimed: self.claimed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn display_prefers_name_then_username_then_id() {
        let id = Uuid::new_v4().to_string();
        let bare = PrincipalBuilder::new(id.clone());
        assert_eq!(bare.clone().build().id(), &id);
        assert_eq!(bare.clone().build().to_string(), format!("Principal({id})"));

        let with_username = bare.with_attribute("preferred_username", "SArcher");
        assert_eq!(
            with_username.clone().build().to_string(),
            "Principal(SArcher)"
        );

        let with_name = with_username.with_attributes(vec![("name", "Sterling Archer")]);
        assert_eq!(with_name.build().to_string(), "Principal(Sterling Archer)");
    }

    #[test]
    fn roles_falls_back_from_roles_to_groups() {
        let from_roles = Principal::builder("a")
            .with_attribute("roles", vec!["Admin"])
            .build();
        assert_eq!(from_roles.roles(), vec!["Admin".to_string()]);
        assert!(from_roles.has_role("Admin"));

        let from_groups = Principal::builder("b")
            .with_attribute("groups", vec!["Dispatch"])
            .build();
        assert_eq!(from_groups.roles(), vec!["Dispatch".to_string()]);

        // `roles` wins when both are present.
        let both = Principal::builder("c")
            .with_attribute("roles", vec!["Admin"])
            .with_attribute("groups", vec!["Dispatch"])
            .build();
        assert_eq!(both.roles(), vec!["Admin".to_string()]);

        assert!(Principal::builder("d").build().roles().is_empty());
    }

    #[test]
    fn a_system_principal_is_its_own_kind() {
        let system = Principal::system("my-notes", "tasks");
        assert!(system.is_system());
        assert_eq!(system.id(), "my-notes/tasks");
        assert_eq!(system.subject(), "System[my-notes/tasks]");
        assert_eq!(system.to_string(), "System[my-notes/tasks]");
        assert!(system.roles().is_empty());

        let with_roles = system.with_roles(["Maintenance"]);
        assert!(with_roles.has_role("Maintenance"));
        assert!(with_roles.is_system());

        // The same id, built as anything else, is a user.
        let forged = Principal::builder("my-notes/tasks").build();
        assert_eq!(forged.kind(), PrincipalKind::User);
        assert_ne!(forged, Principal::system("my-notes", "tasks"));
        assert_eq!(forged.subject(), "User[my-notes/tasks]");
    }

    #[test]
    fn a_certificate_caller_has_a_subject_of_its_own() {
        let certificate = Principal::builder("admin")
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert!(certificate.is_certificate());
        assert_eq!(certificate.kind(), PrincipalKind::Certificate);
        assert_eq!(certificate.subject(), "Certificate[admin]");
        // Serialised, it is a plain record, and deserialised a user.
        let json = serde_json::to_value(&certificate).unwrap();
        assert_eq!(json, serde_json::json!({ "id": "admin" }));
        let restored: Principal = serde_json::from_value(json).unwrap();
        assert_eq!(restored.kind(), PrincipalKind::User);

        // The kind, not the credential, makes a machine certificate: a user whose
        // certificate a listed CA issued is a user (ADR-023 Decisions 6).
        for kind in [
            CredentialKind::Certificate,
            CredentialKind::JsonWebToken,
            CredentialKind::ApiKey,
            CredentialKind::SignedKey,
            CredentialKind::OpaqueToken,
        ] {
            let user = Principal::builder("admin")
                .build()
                .with_credential(CredentialDescriptor::new(kind));
            assert!(!user.is_certificate(), "{kind}");
            assert_eq!(user.subject(), "User[admin]", "{kind}");
        }
        assert!(!Principal::builder("admin").build().is_certificate());
        assert!(!Principal::system("my-notes", "tasks").is_certificate());
    }

    #[test]
    fn deserialising_always_yields_a_user() {
        // Whatever a token or a stored record claims.
        let principal: Principal = serde_json::from_value(serde_json::json!({
            "sub": "System[my-notes/tasks]",
            "kind": "System",
        }))
        .unwrap();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert_eq!(principal.subject(), "User[System[my-notes/tasks]]");
        assert_eq!(
            principal.raw_attribute("kind"),
            Some(&serde_json::json!("System"))
        );

        // And a system principal serialises without its kind.
        let json = serde_json::to_value(Principal::system("my-notes", "tasks")).unwrap();
        assert_eq!(json, serde_json::json!({ "id": "my-notes/tasks" }));
    }

    #[test]
    fn a_credential_is_set_by_its_authenticator_and_never_by_serde() {
        let principal = Principal::builder("u-1").build();
        assert_eq!(principal.credential(), None);

        let key = CredentialDescriptor::new(CredentialKind::SignedKey)
            .with_id("k-1")
            .with_scopes(["p-1"])
            .with_actions(["GET"]);
        let principal = principal.with_credential(key.clone());
        assert_eq!(principal.credential(), Some(&key));
        assert_eq!(key.id(), Some("k-1"));
        assert!(key.is_restricted());
        assert!(!CredentialDescriptor::new(CredentialKind::ApiKey).is_restricted());
        assert_eq!(CredentialKind::SignedKey.to_string(), "signed_key");

        let json = serde_json::to_value(&principal).unwrap();
        assert_eq!(json, serde_json::json!({ "id": "u-1" }));
        let restored: Principal = serde_json::from_value(serde_json::json!({
            "id": "u-1",
            "credential": { "kind": "SignedKey", "scopes": [] },
        }))
        .unwrap();
        assert_eq!(restored.credential(), None);
        assert!(Principal::system("svc", "tasks").credential().is_none());
    }

    #[test]
    fn claimed_values_are_kept_apart_and_nested_when_serialised() {
        let principal = Principal::builder("u-1")
            .with_attribute("email", "ada@example.com")
            .with_claimed("display_name", "Ada")
            .with_claimed("email", "someone@else.example")
            .build();
        assert_eq!(
            principal.attribute::<String>("email").as_deref(),
            Some("ada@example.com")
        );
        assert!(!principal.has_attribute("display_name"));
        assert!(!principal.attributes().contains_key("claimed"));
        assert_eq!(principal.claimed().len(), 2);

        let json = serde_json::to_value(&principal).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "u-1",
                "email": "ada@example.com",
                "claimed": { "display_name": "Ada", "email": "someone@else.example" },
            })
        );
        let restored: Principal = serde_json::from_value(json).unwrap();
        assert_eq!(restored, principal);

        // Without claimed values there is no `claimed` key at all.
        let plain = Principal::builder("u-2").with_attribute("a", 1).build();
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({ "id": "u-2", "a": 1 })
        );
    }

    #[test]
    fn records_and_claims_from_before_claimed_values_deserialise_as_before() {
        // A hashed-key record or a token's claims: every alias of the id, flat attributes.
        for id_key in ["id", "sub", "user_id", "userId"] {
            let principal: Principal = serde_json::from_value(serde_json::json!({
                id_key: "u-1",
                "roles": ["Admin"],
                "realm_access": { "roles": ["x"] },
            }))
            .unwrap();
            assert_eq!(principal.id(), "u-1");
            assert_eq!(principal.roles(), vec!["Admin".to_string()]);
            assert_eq!(
                principal.raw_attribute("realm_access"),
                Some(&serde_json::json!({ "roles": ["x"] }))
            );
            assert!(principal.claimed().is_empty());
            assert_eq!(principal.kind(), PrincipalKind::User);
        }

        // A `claimed` claim that is not an object stays the attribute it always was.
        let odd: Principal =
            serde_json::from_value(serde_json::json!({ "sub": "u-1", "claimed": true })).unwrap();
        assert_eq!(odd.raw_attribute("claimed"), Some(&serde_json::json!(true)));
        assert!(odd.claimed().is_empty());
    }

    #[test]
    fn credentials_display_hides_the_secret() {
        let key = Credentials::ApiKey("super-secret".to_string());
        assert_eq!(key.to_string(), "ApiKey");
        assert!(!key.to_string().contains("super-secret"));
        assert_eq!(key.secret(), Some("super-secret"));
        assert_eq!(
            Credentials::JsonWebToken("eyJ".into()).to_string(),
            "JsonWebToken"
        );
        let certificate = Credentials::Certificate(ClientCertificate::new(vec![1, 2, 3], []));
        assert_eq!(certificate.to_string(), "Certificate");
        assert_eq!(certificate.secret(), None);
        assert_eq!(
            format!("{certificate:?}"),
            "Certificate(ClientCertificate { leaf_bytes: 3, intermediates: 0, forwarded_by: None })"
        );
    }

    #[test]
    fn a_certificate_credential_never_comes_from_or_goes_to_serde() {
        let certificate = Credentials::Certificate(ClientCertificate::new(vec![1], []));
        assert!(serde_json::to_string(&certificate).is_err());
        assert!(serde_json::from_str::<Credentials>(r#"{"Certificate":[1]}"#).is_err());
        // The other variants still round-trip.
        let key = Credentials::ApiKey("k".into());
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(serde_json::from_str::<Credentials>(&json).unwrap(), key);
    }
}
