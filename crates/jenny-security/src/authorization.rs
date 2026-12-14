//! Policy-based authorization behind the [`Authorizer`] port, evaluated by
//! [Cedar](https://www.cedarpolicy.com).
//!
//! Policies are plain Cedar. What this module adds is the translation from jenny's
//! engine-neutral [`AccessRequest`] to a Cedar request:
//!
//! | Cedar | Built from |
//! |---|---|
//! | `principal` | `User::"<Principal::id>"`, or `System::"<service>/<component>"` for a [system principal](Principal::system), or `Certificate::"<Principal::id>"` for a caller that authenticated with a [client certificate](self#client-certificates-certificate), a member of `Role::"<name>"` for each of [`Principal::roles`], and of its [stored scopes](self#scopes). Its attributes are the principal's claims plus `id`, and its [claimed values](Principal::claimed) as the record `claimed`; with an [identity schema](self#identity-attributes), only the declared ones. |
//! | `action` | `Action::"<AccessRequest::action>"`: the HTTP method for the REST gate, a verb such as `"archive"` for a use case |
//! | `resource` | `<Resource::kind>::"<Resource::id>"`, a member of each of its parents, with its attributes; a `Scope` among them completed with its [stored ancestors](self#scopes) |
//! | `context` | [`AccessRequest::context`] |
//!
//! `jenny-rest`'s `Authorization` layer asks about `Route::"/api/orders/{id}"`, the
//! route template rather than the concrete path, inside `Resource::"urn:shop:orders"`
//! inside `Adapter::"urn:shop"`, with the concrete path in `context.path`. So a policy
//! can grant a single route, a whole resource or a whole adapter by exact match or `in`,
//! never by a string pattern that might cross a `/`:
//!
//! ```cedar
//! permit (principal in Role::"Admin", action, resource in Adapter::"urn:shop");
//!
//! permit (
//!   principal in Role::"Dispatch",
//!   action in [Action::"GET", Action::"PATCH"],
//!   resource == Route::"/api/orders/{id}/status"
//! );
//! ```
//!
//! ### The service itself: `System`
//!
//! A scheduled task or an inbound event handler runs as a system principal, which is the
//! entity `System::"my-notes/tasks"` rather than a `User`. The type is what tells them
//! apart: a token whose `sub` is `my-notes/tasks`, or `System[my-notes/tasks]`, is still
//! a `User` and matches none of the policies written for the service:
//!
//! ```cedar
//! permit (principal == System::"my-notes/tasks", action == Action::"archive", resource is Note);
//! permit (principal is System, action == Action::"GET", resource is Route);
//! ```
//!
//! A system principal is a member of the roles the runtime configures under
//! `system.roles`, like a user of the roles its token carries. With a schema, `System`
//! has to be declared for a system principal to be authorized at all.
//!
//! ### Client certificates: `Certificate`
//!
//! A machine certificate, a caller that authenticated with a
//! [client certificate](crate::authentication::certificate) no listed CA issued (its
//! [kind](Principal::kind) is [`Certificate`](PrincipalKind::Certificate)), is the
//! entity `Certificate::"<id>"`,
//! whatever field of the certificate named it. A certificate whose common name is
//! `admin` is `Certificate::"admin"`, and a token whose `sub` is `admin` is
//! `User::"admin"`: no policy that names a principal or its type matches the other, so
//! a CA that signs a certificate for `admin` cannot borrow what such policies grant the
//! user, nor a token issuer what they grant the certificate. A prefix in the id (`cert:admin`) would not do that: a token's `sub`
//! can carry the prefix too.
//!
//! ```cedar
//! permit (principal == Certificate::"spiffe://cluster.local/ns/shop/sa/orders", action, resource);
//! permit (principal is Certificate, action == Action::"GET", resource is Route)
//! when { principal has subject && principal.subject like "*,O=Shop" };
//! ```
//!
//! Like a user, it is a member of `Role::"<name>"` for each of its roles, and its
//! attributes are its own plus `id`. With a schema, `Certificate` has to be declared for
//! a certificate caller to be authorized at all, and only the attributes declared for it
//! are kept. With an [identity schema](self#identity-attributes), it shows Cedar what a
//! user would (filled from the schema's `certificate` sources) except `claimed`, and the
//! `Certificate` type is generated beside `User`. The kind is never serialised, so
//! a principal restored from a stored record is a `User` again, as it is never a
//! `System` (ADR-033); only an event's `Certificate[<id>]` subject is restored as a
//! certificate, by inbound `envelope`. Outside Cedar too, a certificate principal shares
//! nothing with the user of its id (ADR-023 Decisions 5): it is the scope member
//! `certificate.<id>`, and an identity schema's `profile` sources do not apply to it.
//!
//! ### With a schema
//!
//! [`with_schema`](CedarAuthorizer::with_schema) validates every policy against a Cedar
//! schema when the service starts, so a typo in an entity type or attribute name fails
//! the deployment instead of quietly never matching. From then on every request is
//! checked against the schema too, and the principal only carries the claims the schema
//! declares for its type (`User`, `System` or `Certificate`). Undeclared claims are
//! dropped rather than failing every request.
//! `docs/data/cedar/` in the jenny repository has a schema for the HTTP gate to start from.
//!
//! ### Identity attributes
//!
//! With an [identity attribute schema](crate::identity) (ADR-024),
//! [`with_identity_schema`](CedarAuthorizer::with_identity_schema) decides what a user
//! principal shows Cedar, with or without a service schema: `id`, each declared attribute
//! Cedar may see (`cedar: true`, the default) as `principal.<name>`, and each
//! `user_editable` one only as `principal.claimed.<name>`. An `{ entity: Team }`
//! attribute is a reference to `Team::"<id>"`. Every other attribute and claimed value
//! stays out of policies. A [certificate principal](self#client-certificates-certificate)
//! is shown the same way, without `claimed`. A system principal is not affected.
//!
//! ```cedar
//! permit (principal, action == Action::"GET", resource)
//!   when { principal has email && principal.email like "*@example.com" };
//! permit (principal, action == Action::"PATCH", resource)
//!   when { principal has claimed && principal.claimed has display_name };
//! ```
//!
//! With [`with_schema`](CedarAuthorizer::with_schema) after it, the `User` and
//! `Certificate` entity types are generated from the identity schema
//! ([`IdentitySchema::cedar_schema`]) and merged into the service's, which declares
//! everything else (`Role`, the entity types attributes refer to) and must declare
//! neither itself. So a policy that reads
//! `principal.display_name` of a `user_editable` attribute fails validation at startup.
//!
//! ### Static entities
//!
//! Facts that do not come with a request, such as a role hierarchy, are loaded with
//! [`with_entities`](CedarAuthorizer::with_entities), or from a [`PolicySource`], which
//! reloads them (see [Reloading](self#reloading)), in Cedar's JSON entity format. An
//! entity loaded this way wins over one a request would contribute with the same uid, so
//! `Role::"Support"` declared as a member of `Role::"Dispatch"` keeps that membership
//! whoever holds it.
//!
//! ### Scoped credentials
//!
//! A principal whose [credential](Principal::credential) is restricted, as a scoped
//! [signed API key](crate::authentication::signed_key) is, can do what its owner can
//! and no more than that credential allows. On top of the service's policies, every
//! such request has to pass jenny's own, which no policy of the service's can override
//! (ADR-023):
//!
//! ```cedar
//! @id("jenny::credential-scopes")
//! forbid (principal, action, resource)
//! when { context.credential has scopes }
//! unless { resource in context.credential.scopes };
//!
//! @id("jenny::credential-actions")
//! forbid (principal, action, resource)
//! when { context.credential has actions }
//! unless { action in context.credential.actions };
//! ```
//!
//! `context.credential.scopes` holds `Scope::"<id>"` for each of the credential's
//! scopes (in the [namespace](CedarAuthorizer::in_namespace), if there is one), and
//! `actions` the `Action` entities. `in` follows the resource's parents, so a resource
//! is in a scope when the request, or a [static entity](CedarAuthorizer::with_entities),
//! puts it there:
//!
//! ```json
//! [{ "uid": { "type": "Resource", "id": "urn:shop:orders" }, "attrs": {},
//!    "parents": [{ "type": "Adapter", "id": "urn:shop" }, { "type": "Scope", "id": "orders" }] }]
//! ```
//!
//! These policies are a set of their own, evaluated without the schema, over the
//! request's entities, with a context that holds `credential` only. So a service with a
//! schema declares neither `context.credential` nor its type, though it does declare
//! `Scope` if its entities name one as a parent. Requests without a restricted
//! credential (system principals, tasks, JWTs, hashed keys) are not affected.
//!
//! ### Scopes
//!
//! Scopes group resources and principals, and nest (ADR-025). They are stored as
//! [`Scope`](jenny_core::domain::Scope) and [`Membership`](jenny_core::domain::Membership)
//! aggregates behind the [`Scopes`] port, written by the
//! [`ScopeAdmin`](jenny_core::scopes::ScopeAdmin) use cases, and attached with
//! [`with_scopes`](CedarAuthorizer::with_scopes). The snapshot then holds every scope and
//! membership, and every request gets, on top of what it brings:
//!
//! - each `Scope` among the resource's ancestors, whether the request or a
//!   [static entity](CedarAuthorizer::with_entities) put it there, with its stored
//!   parents as well as the request's, and every scope above those;
//! - the principal (`User`, `System` and `Certificate`) as a member of the scopes it is
//!   a direct member of, and every scope above those.
//!
//! So `resource in Scope::"acme"` and `principal in Scope::"acme"` hold for everything
//! nested under `acme`, though the request named only the nearest scope of the resource,
//! and none of the principal's. A resource names its scope itself:
//!
//! ```
//! # use jenny_core::port::outbound::Resource;
//! let note = Resource::new("Note", 7).within(Resource::new("Scope", "editorial"));
//! ```
//!
//! ```cedar
//! permit (principal, action == Action::"read", resource)
//! when { principal in Scope::"acme" && resource in Scope::"acme" };
//! ```
//!
//! Scope ids are qualified by [`in_namespace`](CedarAuthorizer::in_namespace) like every
//! other type, and a static entity still wins over a stored scope with the same uid. A
//! schema has to declare `Scope` once scopes are attached, nested in itself, and the
//! principals as its members; the `User` and `Certificate` types generated from an
//! identity schema are already:
//!
//! ```cedarschema
//! entity Role;
//! entity Scope in [Scope];
//! entity User in [Role, Scope];
//! entity System in [Role, Scope];
//! entity Certificate in [Role, Scope];
//! ```
//!
//! #### Freshness
//!
//! [`refresh_scopes`](CedarAuthorizer::refresh_scopes) reads them all and swaps them into
//! the snapshot. It runs every `refresh_interval` (10 s by default) while
//! [`keep_scopes_fresh`](CedarAuthorizer::keep_scopes_fresh) does, and right after every
//! write the use cases make in this process (the authorizer is a
//! [`ScopeListener`]): this replica sees a write at once, another one within
//! `refresh_interval`.
//!
//! Until the first refresh succeeds, and once none has for `max_staleness` (5 min by
//! default), no request is allowed: each is answered
//! [`AuthorizationError::Unavailable`] with `refresh_interval` as its `retry_after`
//! (HTTP 503 with `Retry-After`, a delayed redelivery for an inbound event), counted in
//! `jenny.authz.denials` as [`STALE_SCOPES`] and logged at `error` once, and the
//! [`ScopesCheck`] readiness check fails, until a refresh succeeds. Failing closed is not
//! configurable (ADR-025, *Decisions* 8): without its scopes, a `forbid … resource in
//! Scope::…` would stop matching. It is unavailable rather than denied because the
//! policies have not said no: a client told 403 stops retrying, and an operator reading
//! the access log cannot tell an outage from a refusal. A refresh that finds a cycle in the stored data (written around the use
//! cases, which refuse one) fails, logged at `error`, and the previous scopes stay. Once
//! that has lasted `max_staleness`, the scopes endpoints are unavailable too, so a cycle left
//! that long is fixed in the store itself. A read that takes longer than
//! `refresh_interval` fails like one that errors.
//!
//! ### Denials fail closed
//!
//! Anything that keeps a request from being evaluated (an id Cedar cannot represent, a
//! request the schema rejects) is a denial, logged at `error`. Cedar skips a policy whose
//! evaluation errors. For a `permit` that only withholds a grant, but a skipped `forbid`
//! would grant more than the policies say, so this adapter denies when a `forbid` errors.
//! These are configuration faults that asking again does not fix, so they stay
//! [`Denied`](AuthorizationError::Denied) (403). Only what a later load fixes is
//! [`Unavailable`](AuthorizationError::Unavailable) (503 with `Retry-After`): stored
//! scopes that are stale or not loaded yet (see [Freshness](self#freshness)), and a
//! policy source that has not loaded yet (see [Reloading](self#reloading)). Neither ever
//! allows anything.
//!
//! ### Reloading
//!
//! Built [from a source](CedarAuthorizer::from_source) such as [`PolicyFiles`], an
//! authorizer loads its policies, templates, schema and static entities on
//! [`refresh`](CedarAuthorizer::refresh), and again whenever they change while it
//! [`watch`](CedarAuthorizer::watch)es. Everything one evaluation needs is one immutable
//! snapshot, swapped atomically: a request is evaluated against the old set or the new
//! one, never a mix. A set that does not load, parse or validate is not applied; the
//! previous one stays and the reason is logged at `error`. An applied one is logged at
//! `info` with a short digest of what was loaded. Until its first load succeeds, an
//! authorizer built from a source allows nothing: every request is
//! [`Unavailable`](AuthorizationError::Unavailable), to be retried after the interval
//! it [`watch`](CedarAuthorizer::watch)es on ([`DEFAULT_RELOAD_INTERVAL`] before it
//! watches). A service makes that load part of its startup and fails when it fails
//! (jenny-server does, in `bind`).
//!
//! ### Templates
//!
//! Policy templates (`?principal`, `?resource`) are accepted, named by their `@id` like
//! policies, and validated against the schema. Unlinked, a template matches nothing.
//! [`template_ids`](CedarAuthorizer::template_ids) lists them. An `@id` must be unique
//! across every policy and template of every file, or the load fails.
//!
//! ### Delegation
//!
//! An admin says what may be granted by writing a template and annotating it
//! `@delegable`; a delegate links it within a scope, saying on which scope
//! (`?resource`) and to whom (`?principal`), through the
//! [`Delegation`](jenny_core::delegation::Delegation) use cases (ADR-025). A template can
//! be delegable only if it is a `permit` whose head constrains `resource in ?resource`
//! (or `resource is T in ?resource`). One annotated `@delegable` that breaks this, a
//! static policy annotated so, or `@delegable` with a value, fails the load: at startup,
//! or as a refused reload. The check reads Cedar's head constraints, not the text.
//! `?principal` is optional: a template without it grants to whom it says itself.
//! `@description` is shown to delegates beside the template's text.
//!
//! ```cedar
//! @id("scope-reader")
//! @delegable
//! @description("Read the notes of a scope")
//! permit (principal in ?principal, action == Action::"GET", resource in ?resource);
//! ```
//!
//! A link (a [`PolicyLink`](jenny_core::domain::PolicyLink)) fills `?resource` with
//! `Scope::"<id>"` and `?principal` with `User::"<id>"`, `System::"<id>"`,
//! `Certificate::"<id>"` or `Scope::"<id>"` (every member of it), so
//! `principal in ?principal` suits all four.
//! Only `permit`s are delegable, so a link never takes access away, and an admin's
//! `forbid` always wins over it.
//!
//! Links are stored behind the [`PolicyLinks`] port and attached with
//! [`with_policy_links`](CedarAuthorizer::with_policy_links), after the stored scopes.
//! They are read with the scopes, so they are exactly as fresh (see
//! [Freshness](self#freshness)): this replica applies a link at once, another one within
//! `refresh_interval`, and past `max_staleness` no request is allowed (every one is unavailable). Whenever the
//! policies reload or the scopes change, the snapshot is rebuilt from the static
//! policies, the templates and every link that is still valid. The link's id is its
//! Cedar policy id, so the log of an authorized request names the link that granted it.
//! A link is left
//! out, logged once at `warn`, when its template is gone or no longer delegable, its
//! scope or resource scope is gone (or no longer nested in its scope), its `?principal`
//! is no longer a member of the scope nor a scope nested in it (unless the scope has
//! `open_grants`), or, with a schema, it does not validate. Each link is checked on its
//! own, so one that is left out never keeps the others out.
//! [`link_ids`](CedarAuthorizer::link_ids) lists those in force.
//!
//! The authorizer is also the [`DelegableTemplates`](jenny_core::port::DelegableTemplates)
//! the use cases ask: it lists the delegable templates in force, with their
//! `@description` and text, and never any other policy.
//!
//! ### Merging scopes
//!
//! [`ScopeAdmin::merge`](jenny_core::scopes::ScopeAdmin::merge) refuses to merge scope A
//! while a policy names `Scope::"A"`, or while a `forbid` names an ancestor of A that the
//! target is not under. The authorizer is the
//! [`ScopePolicies`](jenny_core::port::ScopePolicies) it asks: it reads the entity
//! literals of every static policy, template and link in force through Cedar's API
//! ([`cedar_policy::Policy::entity_literals`], and a link's slot values), never by
//! searching their text, so a scope id that only appears in a string or a comment does
//! not count. Scope ids are qualified by the [namespace](CedarAuthorizer::in_namespace)
//! as everywhere else.

mod links;
pub mod scopes;
mod source;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use cedar_policy as cedar;
use serde_json::{Map, Value, json};
use thiserror::Error;
use tracing::{debug, error, info, warn};

use jenny_core::domain::scope::Member;
use jenny_core::domain::{AuthorizationError, Principal, PrincipalKind};
use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};
use jenny_core::port::{PolicyLinks, ScopeListener, Scopes};

use crate::identity::{AttributeType, CedarValue, IdentitySchema};
use scopes::ScopeIndex;

pub use links::{DELEGABLE_ANNOTATION, DESCRIPTION_ANNOTATION};
pub use scopes::{
    DEFAULT_SCOPE_MAX_STALENESS, DEFAULT_SCOPE_REFRESH_INTERVAL, ScopeSettings, ScopeStore,
    ScopesCheck, ScopesConfig, ScopesConfigError, ScopesError,
};
pub use source::{
    DEFAULT_RELOAD_INTERVAL, PoliciesConfig, PolicyDocuments, PolicyFiles, PolicySource,
    PolicyText, ReloadConfig,
};

/// The entity type of the calling [`Principal`] when it is a user.
pub const PRINCIPAL_TYPE: &str = "User";
/// The entity type of the calling [`Principal`] when it is the service itself
/// ([`PrincipalKind::System`]).
pub const SYSTEM_TYPE: &str = "System";
/// The entity type of the calling [`Principal`] when it is a machine certificate
/// ([`PrincipalKind::Certificate`]). See
/// [Client certificates](self#client-certificates-certificate).
pub const CERTIFICATE_TYPE: &str = "Certificate";
/// The entity type of each of the principal's roles.
pub const ROLE_TYPE: &str = "Role";
/// The entity type of actions. Cedar requires actions to be of a type named `Action`.
pub const ACTION_TYPE: &str = "Action";
/// The entity type of a credential's scopes.
pub const SCOPE_TYPE: &str = "Scope";

/// The policies that hold a restricted credential to its scopes and actions. See
/// [Scoped credentials](self#scoped-credentials).
const CREDENTIAL_POLICIES: &str = r#"
@id("jenny::credential-scopes")
forbid (principal, action, resource)
when { context.credential has scopes }
unless { resource in context.credential.scopes };

@id("jenny::credential-actions")
forbid (principal, action, resource)
when { context.credential has actions }
unless { action in context.credential.actions };

@id("jenny::credential")
permit (principal, action, resource);
"#;

/// The policies, schema or entities could not be loaded.
#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("could not read {}: {source}", path.display())]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("invalid Cedar policies in {origin}: {detail}")]
    Policies { origin: String, detail: String },
    #[error("invalid Cedar schema: {0}")]
    Schema(String),
    #[error("the policies do not validate against the schema:\n{0}")]
    Validation(String),
    #[error("invalid Cedar entities: {0}")]
    Entities(String),
}

/// An [`Authorizer`] that evaluates Cedar policies.
///
/// ```
/// use jenny_core::domain::{CredentialDescriptor, CredentialKind, Principal};
/// use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};
/// use jenny_security::CedarAuthorizer;
///
/// # #[tokio::main] async fn main() -> anyhow::Result<()> {
/// let authorizer = CedarAuthorizer::new(r#"
///     permit (principal in Role::"Dispatch", action == Action::"GET", resource is Route);
///     permit (principal is User, action == Action::"archive", resource is Note)
///       when { resource.owner == principal.id };
/// "#)?;
///
/// let dispatcher = Principal::builder("u-1").with_attribute("roles", ["Dispatch"]).build();
/// let route = Resource::new("Route", "/api/orders/{id}");
/// assert!(authorizer.authorize(&dispatcher, &AccessRequest::new("GET", route.clone())).await.is_ok());
/// assert!(authorizer.authorize(&dispatcher, &AccessRequest::new("DELETE", route)).await.is_err());
///
/// let own_note = Resource::new("Note", 7).with_attribute("owner", "u-1");
/// let archive = AccessRequest::new("archive", own_note);
/// assert!(authorizer.authorize(&dispatcher, &archive).await.is_ok());
///
/// // A machine certificate named `u-1` is `Certificate::"u-1"`, not the owner.
/// let certificate = Principal::builder("u-1")
///     .build_certificate()
///     .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
/// assert!(authorizer.authorize(&certificate, &archive).await.is_err());
/// # Ok(())
/// # }
/// ```
///
/// The builders ([`new`](Self::new), [`from_path`](Self::from_path),
/// [`with_schema`](Self::with_schema), [`with_entities`](Self::with_entities), …) make a
/// static authorizer, which never reloads. [`from_source`](Self::from_source) makes one
/// that does; see [Reloading](self#reloading).
#[derive(Debug)]
pub struct CedarAuthorizer {
    /// What requests are evaluated against, swapped whole.
    current: ArcSwap<Snapshot>,
    /// Where a reloading authorizer loads from.
    source: Option<Arc<dyn PolicySource>>,
    /// The last load failure that was logged, so that a broken file is reported once
    /// rather than on every look. The lock also makes refreshes take turns.
    failure: tokio::sync::Mutex<Option<String>>,
    engine: cedar::Authorizer,
    /// [`CREDENTIAL_POLICIES`].
    credential_policies: cedar::PolicySet,
    /// Where stored scopes are read from, once attached.
    scopes: std::sync::OnceLock<ScopeSource>,
    /// How fresh the scopes in the snapshot are.
    scope_freshness: std::sync::Mutex<Freshness>,
    /// Makes scope refreshes take turns, so an older read never replaces a newer one.
    scope_refresh: tokio::sync::Mutex<()>,
    /// The interval [`watch`](Self::watch) looks at the source on, in milliseconds; 0
    /// until it is called. What a request is told to wait before the first load.
    watch_interval: std::sync::atomic::AtomicU64,
    /// Held while a snapshot is built from the one in force and swapped in, so that a
    /// policy reload and a scope refresh never lose each other's change.
    swap: std::sync::Mutex<()>,
    /// Where stored policy links are read from, once attached.
    links: std::sync::OnceLock<LinkSource>,
    /// The links left out of the policy set in force, with the reason: what has been
    /// logged, so a link is reported once rather than on every refresh.
    dropped_links: std::sync::Mutex<BTreeMap<String, String>>,
}

/// A [`Scopes`] port and how fresh what it returned must be.
struct ScopeSource {
    port: Arc<dyn Scopes>,
    settings: ScopeSettings,
}

impl std::fmt::Debug for ScopeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopeSource")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// A [`PolicyLinks`] port.
struct LinkSource(Arc<dyn PolicyLinks>);

impl std::fmt::Debug for LinkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkSource").finish_non_exhaustive()
    }
}

/// When the scopes last loaded, and whether this stale spell has been logged.
#[derive(Debug, Default)]
struct Freshness {
    loaded_at: Option<tokio::time::Instant>,
    /// The last failure logged, so a broken store is reported once.
    failure: Option<String>,
    /// Whether denying for staleness was logged in this stale spell.
    stale_logged: bool,
}

/// Everything one evaluation needs. Immutable once built: a change builds a new one.
#[derive(Clone, Debug)]
struct Snapshot {
    /// Policies, templates, and the stored links that are valid: what is evaluated.
    policies: cedar::PolicySet,
    /// The policies and templates alone, as loaded: what links are linked into.
    base: cedar::PolicySet,
    /// The action ids the policies and templates name: what a denial may be labelled with.
    actions: BTreeSet<String>,
    schema: Option<Schema>,
    /// Kept as JSON so that a schema added afterwards can re-parse it.
    entities_json: Option<Value>,
    entities: cedar::Entities,
    namespace: Option<String>,
    /// The identity attribute schema, which declares what a user principal carries.
    identity: Option<IdentitySchema>,
    /// The digest of the documents loaded from a source; `None` for a static
    /// authorizer, and for one whose source has not loaded yet.
    digest: Option<String>,
    /// Whether there is anything to evaluate: false only for an authorizer built from a
    /// source, before its first load.
    loaded: bool,
    /// Whether stored scopes are attached: `Scope` must then be declared by a schema, and
    /// the generated `User` and `Certificate` types are members of it.
    scoped: bool,
    /// The stored scopes and memberships, once loaded.
    scopes: Option<Arc<ScopeIndex>>,
    /// Declarations an adapter generates (gRPC's `GrpcService` type and one action per
    /// method, ADR-021), merged into the service's schema whenever one loads, inside the
    /// namespace when there is one.
    fragments: Vec<String>,
}

#[derive(Clone, Debug)]
struct Schema {
    schema: cedar::Schema,
    /// The attributes the schema declares for the principal type: the claims that are kept.
    principal_attributes: HashSet<String>,
    /// The same, for `System`.
    system_attributes: HashSet<String>,
    /// The same, for `Certificate`.
    certificate_attributes: HashSet<String>,
}

/// Which entity type a principal is in Cedar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrincipalType {
    User,
    System,
    Certificate,
}

impl PrincipalType {
    fn name(self) -> &'static str {
        match self {
            Self::User => PRINCIPAL_TYPE,
            Self::System => SYSTEM_TYPE,
            Self::Certificate => CERTIFICATE_TYPE,
        }
    }
}

/// What a [`CedarAuthorizer::refresh`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// A new set is in force; its [digest](PolicyDocuments::digest).
    Applied { digest: String },
    /// The source returned what is already in force, or the authorizer is static.
    Unchanged,
}

impl CedarAuthorizer {
    /// Parse policies (and templates) from Cedar source text.
    ///
    /// Each policy is identified by its `@id("…")` annotation in logs and diagnostics,
    /// falling back to its position (`policies#2`).
    pub fn new(policies: &str) -> Result<Self, PolicyError> {
        Ok(Self::with_snapshot(Snapshot::new(parse_policies(
            policies, "policies",
        )?)))
    }

    /// Load policies from a `.cedar` file, or from every `.cedar` file in a directory,
    /// in file-name order. Read once: [`from_source`](Self::from_source) with
    /// [`PolicyFiles`] reads them again when they change.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let documents = PolicyFiles::new([path.as_ref()]).read()?;
        Ok(Self::with_snapshot(Snapshot::new(parse_documents(
            &documents.policies,
        )?)))
    }

    /// An authorizer that loads its policies, templates, schema and static entities from
    /// `source`, and loads them again on [`refresh`](Self::refresh) and while it
    /// [`watch`](Self::watch)es.
    ///
    /// Nothing is loaded yet, and until a refresh succeeds nothing is allowed: every
    /// request is [`Unavailable`](AuthorizationError::Unavailable), to be retried after the
    /// interval it [`watch`](Self::watch)es on. Call [`refresh`](Self::refresh) at startup
    /// and treat its error as a startup error.
    /// [`in_namespace`](Self::in_namespace) and
    /// [`with_identity_schema`](Self::with_identity_schema) go before that first
    /// refresh; the schema and entities come from the source, so
    /// [`with_schema`](Self::with_schema) and [`with_entities`](Self::with_entities) are
    /// refused.
    pub fn from_source(source: impl PolicySource) -> Self {
        let mut snapshot = Snapshot::new(cedar::PolicySet::new());
        snapshot.loaded = false;
        Self {
            source: Some(Arc::new(source)),
            ..Self::with_snapshot(snapshot)
        }
    }

    fn with_snapshot(snapshot: Snapshot) -> Self {
        Self {
            current: ArcSwap::from_pointee(snapshot),
            source: None,
            failure: tokio::sync::Mutex::new(None),
            engine: cedar::Authorizer::new(),
            credential_policies: parse_policies(CREDENTIAL_POLICIES, "jenny")
                .expect("jenny's credential policies parse"),
            scopes: std::sync::OnceLock::new(),
            scope_freshness: std::sync::Mutex::new(Freshness::default()),
            scope_refresh: tokio::sync::Mutex::new(()),
            watch_interval: std::sync::atomic::AtomicU64::new(0),
            swap: std::sync::Mutex::new(()),
            links: std::sync::OnceLock::new(),
            dropped_links: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Change the snapshot while building, before the authorizer is shared.
    fn edit(
        mut self,
        change: impl FnOnce(&mut Snapshot) -> Result<(), PolicyError>,
    ) -> Result<Self, PolicyError> {
        let mut snapshot = Snapshot::clone(&self.current.load());
        change(&mut snapshot)?;
        self.current = ArcSwap::from_pointee(snapshot);
        Ok(self)
    }

    /// Show Cedar the user principal as `schema` declares it (ADR-024): `id`, each
    /// attribute Cedar may see as `principal.<name>`, and the `user_editable` ones only
    /// as `principal.claimed.<name>`. Nothing else of a user principal reaches a policy,
    /// with or without a service schema. A certificate principal is shown the same way,
    /// without `claimed`. See [Identity attributes](self#identity-attributes).
    ///
    /// Call it before [`with_schema`](Self::with_schema), which merges the `User` and
    /// `Certificate` types the schema generates ([`IdentitySchema::cedar_schema`]) into the service's, or, for
    /// an authorizer [built from a source](Self::from_source), before its first refresh.
    ///
    /// The authorizer reads a declared attribute by its name and checks its type, but
    /// cannot know where the value came from: sources and their `if`s are applied by
    /// [`IdentityAuthenticator`](crate::IdentityAuthenticator). So every authenticator
    /// whose principals reach this authorizer (each REST layer's, the one given to
    /// jenny-server's `with_authenticator`) must be wrapped in one, or a raw claim of a
    /// declared name, such as an unverified `email`, is taken at face value.
    pub fn with_identity_schema(self, schema: &IdentitySchema) -> Result<Self, PolicyError> {
        self.edit(|snapshot| {
            if snapshot.schema.is_some() {
                return Err(PolicyError::Schema(
                    "with_identity_schema must be called before with_schema, which merges the \
                     `User` and `Certificate` types it generates, and before an authorizer built from a source \
                     first loads"
                        .to_string(),
                ));
            }
            snapshot.identity = Some(schema.clone());
            Ok(())
        })
    }

    /// Merge `declarations`, in Cedar's schema syntax, into the service's schema whenever
    /// one loads: what an adapter generates for its own requests, such as gRPC's
    /// `entity GrpcService in [Resource];` and one action per method (ADR-021), the way
    /// the identity schema's `User` and `Certificate` types are merged. They are put into the
    /// [namespace](Self::in_namespace) when there is one. Without a schema they are not
    /// used.
    ///
    /// Call it before [`with_schema`](Self::with_schema), or, for an authorizer
    /// [built from a source](Self::from_source), before its first refresh.
    pub fn with_schema_fragment(
        self,
        declarations: impl Into<String>,
    ) -> Result<Self, PolicyError> {
        self.add_schema_fragment(declarations)?;
        Ok(self)
    }

    /// [`with_schema_fragment`](Self::with_schema_fragment), for an authorizer that is
    /// shared already. Fails once a schema is loaded.
    pub fn add_schema_fragment(&self, declarations: impl Into<String>) -> Result<(), PolicyError> {
        let _swapping = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.current.load_full();
        if current.schema.is_some() {
            return Err(PolicyError::Schema(
                "a schema fragment must be added before the schema: call it before \
                 with_schema, and before an authorizer built from a source first loads"
                    .to_string(),
            ));
        }
        let mut snapshot = Snapshot::clone(&current);
        snapshot.fragments.push(declarations.into());
        self.current.store(Arc::new(snapshot));
        Ok(())
    }

    /// Put jenny's entity types (`User`, `System`, `Certificate`, `Role`, `Action`,
    /// `Scope`, and resource kinds without a
    /// `::`) into a Cedar namespace, so that `User` becomes `Shop::User`.
    ///
    /// Call it before [`with_schema`](Self::with_schema), which reads the principal's
    /// declared attributes from that namespace, or, for an authorizer
    /// [built from a source](Self::from_source), before its first refresh.
    pub fn in_namespace(self, namespace: impl Into<String>) -> Self {
        let namespace = namespace.into();
        self.edit(|snapshot| {
            snapshot.namespace = Some(namespace);
            Ok(())
        })
        .expect("setting the namespace cannot fail")
    }

    /// Validate the policies against a schema, in Cedar's schema syntax or its JSON
    /// form, and check every request against it from now on.
    ///
    /// After [`with_identity_schema`](Self::with_identity_schema), the `User` and
    /// `Certificate` types it generates are merged in, and a schema that declares either
    /// itself is refused. An
    /// authorizer [built from a source](Self::from_source) takes its schema from the
    /// source and refuses this.
    pub fn with_schema(self, schema: &str) -> Result<Self, PolicyError> {
        if self.source.is_some() {
            return Err(PolicyError::Schema(
                "an authorizer built from a policy source takes its schema from the source"
                    .to_string(),
            ));
        }
        let mut dropped = BTreeMap::new();
        let authorizer = self.edit(|snapshot| {
            snapshot.set_schema(schema)?;
            // Links already in force are validated against the new schema too.
            dropped = snapshot.relink();
            Ok(())
        })?;
        authorizer.report_dropped_links(dropped);
        Ok(authorizer)
    }

    /// [`with_schema`](Self::with_schema), read from a file.
    pub fn with_schema_file(self, path: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let schema = source::read(path.as_ref())?;
        self.with_schema(&schema)
    }

    /// Entities every request can see, in Cedar's JSON entity format: a role hierarchy,
    /// action groups, the adapters and resources a policy refers to. An authorizer
    /// [built from a source](Self::from_source) takes them from the source and refuses
    /// this.
    pub fn with_entities(self, json: &str) -> Result<Self, PolicyError> {
        if self.source.is_some() {
            return Err(PolicyError::Entities(
                "an authorizer built from a policy source takes its entities from the source"
                    .to_string(),
            ));
        }
        self.edit(|snapshot| snapshot.set_entities(json))
    }

    /// [`with_entities`](Self::with_entities), read from a file.
    pub fn with_entities_file(self, path: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let json = source::read(path.as_ref())?;
        self.with_entities(&json)
    }

    /// The static policies in force, for inspection: neither templates nor the
    /// policies linked from them.
    pub fn policies(&self) -> cedar::PolicySet {
        let current = self.current.load();
        cedar::PolicySet::from_policies(
            current
                .policies
                .policies()
                .filter(|policy| policy.is_static())
                .cloned(),
        )
        .expect("a subset of a policy set is a policy set")
    }

    /// The ids of the policy templates in force, in load order.
    pub fn template_ids(&self) -> Vec<String> {
        self.current
            .load()
            .policies
            .templates()
            .map(|template| template.id().to_string())
            .collect()
    }

    /// Whether there are policies to evaluate: always for a static authorizer, and once
    /// a [refresh](Self::refresh) succeeded for one built from a source.
    pub fn is_loaded(&self) -> bool {
        self.current.load().loaded
    }

    /// The [digest](PolicyDocuments::digest) of the documents in force, for an
    /// authorizer built from a source that has loaded.
    pub fn digest(&self) -> Option<String> {
        self.current.load().digest.clone()
    }

    /// Load the source now, and swap in what it returned when it differs from what is
    /// in force. A static authorizer has nothing to load: [`Refresh::Unchanged`].
    ///
    /// What does not load, parse or validate (in strict mode when there is a schema) is
    /// not applied: the previous set stays in force and the error is returned and logged
    /// at `error`, once per distinct failure until a load succeeds again. An applied set
    /// is logged at `info` with its digest. Refreshes, and the looks of
    /// [`watch`](Self::watch), take turns, so an older load never replaces a newer one.
    pub async fn refresh(&self) -> Result<Refresh, PolicyError> {
        let Some(source) = &self.source else {
            return Ok(Refresh::Unchanged);
        };
        let mut failure = self.failure.lock().await;
        let loaded = source.load().await;
        self.apply(&mut failure, loaded)
    }

    /// Look at the source every `interval` until `stop` completes, applying what
    /// changed as [`refresh`](Self::refresh) does.
    ///
    /// Changes are debounced: one that is seen is loaded again a moment later (a
    /// quarter of the interval, at most a second), and only applied when both loads
    /// agree, so a file caught half-written waits for the next look rather than being
    /// reported as broken. `stop` interrupts a look in progress too, so a source that
    /// hangs does not hold up a shutdown. Returns at once for a static authorizer.
    pub async fn watch(&self, interval: Duration, stop: impl Future<Output = ()>) {
        let Some(source) = &self.source else {
            return;
        };
        self.watch_interval.store(
            u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        let settle = (interval / 4).min(Duration::from_secs(1));
        tokio::pin!(stop);
        loop {
            let look = async {
                tokio::time::sleep(interval).await;
                let mut failure = self.failure.lock().await;
                let first = source.load().await;
                if let Ok(documents) = &first
                    && self.current.load().digest.as_deref() == Some(documents.digest().as_str())
                {
                    // Unchanged; this also ends a failure that was being reported.
                    let _ = self.apply(&mut failure, first);
                    return;
                }
                tokio::time::sleep(settle).await;
                let second = source.load().await;
                if let (Ok(first), Ok(second)) = (&first, &second)
                    && first != second
                {
                    debug!("the Cedar policies are still changing; looking again on the next tick");
                    return;
                }
                let _ = self.apply(&mut failure, second);
            };
            tokio::select! {
                () = &mut stop => return,
                () = look => {}
            }
        }
    }

    /// Build a snapshot from what was loaded and swap it in, unless it is what is in
    /// force already. `failure` is the last failure logged, under its lock.
    fn apply(
        &self,
        failure: &mut Option<String>,
        loaded: Result<PolicyDocuments, PolicyError>,
    ) -> Result<Refresh, PolicyError> {
        let swapping = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.current.load_full();
        let result = loaded.and_then(|documents| {
            let digest = documents.digest();
            if current.digest.as_deref() == Some(digest.as_str()) {
                return Ok((Refresh::Unchanged, current.clone(), None));
            }
            let mut snapshot = Snapshot::build(
                &documents,
                digest.clone(),
                current.namespace.clone(),
                current.identity.clone(),
                current.scoped,
                current.fragments.clone(),
            )?;
            snapshot.scopes = current.scopes.clone();
            let dropped = snapshot.relink();
            let snapshot = Arc::new(snapshot);
            self.current.store(snapshot.clone());
            Ok((Refresh::Applied { digest }, snapshot, Some(dropped)))
        });
        drop(swapping);
        let result = result.map(|(refresh, snapshot, dropped)| {
            if let Some(dropped) = dropped {
                self.report_dropped_links(dropped);
            }
            (refresh, snapshot)
        });
        match result {
            Ok((refresh, snapshot)) => {
                let recovered = failure.take().is_some();
                match &refresh {
                    Refresh::Applied { digest } => info!(
                        digest = %digest,
                        policies = snapshot.base.policies().count(),
                        templates = snapshot.base.templates().count(),
                        links = snapshot.policies.policies().count() - snapshot.base.policies().count(),
                        schema = snapshot.schema.is_some(),
                        "Cedar policies loaded"
                    ),
                    Refresh::Unchanged if recovered => info!(
                        digest = ?snapshot.digest,
                        "the Cedar policies load again, and are the ones in force"
                    ),
                    Refresh::Unchanged => {}
                }
                Ok(refresh)
            }
            Err(e) => {
                let reason = e.to_string();
                let keeping = if current.loaded {
                    "keeping the policies in force"
                } else {
                    "no policies are in force, every request is refused as unavailable"
                };
                if failure.as_deref() == Some(reason.as_str()) {
                    debug!(digest = ?current.digest, "the Cedar policies still do not load, {keeping}: {reason}");
                } else {
                    error!(digest = ?current.digest, "the Cedar policies do not load, {keeping}: {reason}");
                }
                *failure = Some(reason);
                Err(e)
            }
        }
    }
}

/// Stored scopes. See [Scopes](self#scopes).
impl CedarAuthorizer {
    /// Add stored scopes and memberships to every request, read from `scopes` and kept
    /// as fresh as `settings` say. See [Scopes](self#scopes).
    ///
    /// Call it before [`with_schema`](Self::with_schema), or, for an authorizer
    /// [built from a source](Self::from_source), before its first refresh: the schema
    /// must then declare `Scope`, and the generated `User` and `Certificate` types are
    /// members of it. Until
    /// [`refresh_scopes`](Self::refresh_scopes) first succeeds, nothing is allowed: every
    /// request is [`Unavailable`](AuthorizationError::Unavailable), with the
    /// `refresh_interval` as its `retry_after`.
    pub fn with_scopes(
        self,
        scopes: Arc<dyn Scopes>,
        settings: ScopeSettings,
    ) -> Result<Self, PolicyError> {
        self.use_scopes(scopes, settings)?;
        Ok(self)
    }

    /// [`with_scopes`](Self::with_scopes), for an authorizer that is shared already.
    /// Fails when scopes are attached already, or a schema is loaded.
    pub fn use_scopes(
        &self,
        scopes: Arc<dyn Scopes>,
        settings: ScopeSettings,
    ) -> Result<(), PolicyError> {
        let _swapping = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.current.load_full();
        if current.schema.is_some() {
            return Err(PolicyError::Schema(
                "stored scopes must be attached before the schema: call with_scopes before \
                 with_schema, and before an authorizer built from a source first loads"
                    .to_string(),
            ));
        }
        self.scopes
            .set(ScopeSource {
                port: scopes,
                settings,
            })
            .map_err(|_| PolicyError::Entities("stored scopes are attached already".to_string()))?;
        let mut snapshot = Snapshot::clone(&current);
        snapshot.scoped = true;
        self.current.store(Arc::new(snapshot));
        Ok(())
    }

    /// Whether stored scopes are attached.
    pub fn has_scopes(&self) -> bool {
        self.scopes.get().is_some()
    }

    /// How the attached scopes are kept fresh.
    pub fn scope_settings(&self) -> Option<ScopeSettings> {
        self.scopes.get().map(|source| source.settings)
    }

    /// How long ago the scopes last loaded; `None` before the first load, and without
    /// scopes.
    pub fn scopes_age(&self) -> Option<Duration> {
        self.freshness()
            .loaded_at
            .map(|loaded| tokio::time::Instant::now().saturating_duration_since(loaded))
    }

    fn freshness(&self) -> std::sync::MutexGuard<'_, Freshness> {
        self.scope_freshness
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// `Ok` without scopes, or with scopes that loaded within `max_staleness`; why not
    /// otherwise. What readiness reports.
    pub(crate) fn scopes_freshness(&self) -> Result<(), String> {
        let Some(source) = self.scopes.get() else {
            return Ok(());
        };
        let max = source.settings.max_staleness();
        match self.scopes_age() {
            None => Err("the scopes have not loaded yet".to_string()),
            Some(age) if age > max => Err(format!(
                "stale: the scopes last loaded {}s ago, past `max_staleness` ({}s)",
                age.as_secs(),
                max.as_secs()
            )),
            Some(_) => Ok(()),
        }
    }

    /// Read every scope and membership now, and swap them into the snapshot when they
    /// differ from what is in force.
    ///
    /// A store that cannot be read (within `refresh_interval`), or a stored hierarchy
    /// with a cycle (written around the use cases), fails the refresh: the previous scopes stay in force, and they
    /// age. A cycle is logged at `error`, a store that fails at `warn`, each once until a
    /// refresh succeeds again. Refreshes take turns.
    pub async fn refresh_scopes(&self) -> Result<(), ScopesError> {
        let Some(source) = self.scopes.get() else {
            return Err(ScopesError::NotConfigured);
        };
        let _turn = self.scope_refresh.lock().await;
        // Taken before reading, so a slow read never makes the scopes look fresher.
        let started = tokio::time::Instant::now();
        // Bounded, so a store that hangs neither holds the next refresh up nor the write
        // that asked for this one.
        let interval = source.settings.refresh_interval();
        let links = self.links.get().map(|links| links.0.as_ref());
        let loaded = tokio::time::timeout(interval, ScopeIndex::load(source.port.as_ref(), links))
            .await
            .unwrap_or(Err(ScopesError::Timeout(interval)));
        match loaded {
            Ok(index) => {
                let (scopes, members, links) = (
                    index.parents.len(),
                    index.memberships.len(),
                    index.links.len(),
                );
                let dropped = {
                    let _swapping = self.swap.lock().unwrap_or_else(|e| e.into_inner());
                    let current = self.current.load_full();
                    if current.scopes.as_deref() == Some(&index) {
                        None
                    } else {
                        let mut snapshot = Snapshot::clone(&current);
                        snapshot.scopes = Some(Arc::new(index));
                        let dropped = snapshot.relink();
                        self.current.store(Arc::new(snapshot));
                        Some(dropped)
                    }
                };
                let swapped = dropped.is_some();
                if let Some(dropped) = dropped {
                    self.report_dropped_links(dropped);
                }
                let mut freshness = self.freshness();
                let first = freshness.loaded_at.is_none();
                freshness.loaded_at = Some(started);
                let recovered = freshness.failure.take().is_some();
                let was_stale = std::mem::take(&mut freshness.stale_logged);
                drop(freshness);
                if first || recovered || was_stale {
                    info!(scopes, members, links, "scopes loaded");
                } else if swapped {
                    debug!(scopes, members, links, "scopes changed");
                }
                Ok(())
            }
            Err(e) => {
                let reason = e.to_string();
                let mut freshness = self.freshness();
                if freshness.failure.as_deref() != Some(reason.as_str()) {
                    match &e {
                        ScopesError::Cycle(_) => {
                            error!("{reason}; keeping the scopes in force until it is fixed")
                        }
                        _ => warn!("{reason}; keeping the scopes in force"),
                    }
                } else {
                    debug!("{reason}; keeping the scopes in force");
                }
                freshness.failure = Some(reason);
                Err(e)
            }
        }
    }

    /// [`refresh_scopes`](Self::refresh_scopes) every `refresh_interval` (at once when
    /// they have not loaded yet) until `stop` completes. Returns at once without scopes.
    pub async fn keep_scopes_fresh(&self, stop: impl Future<Output = ()>) {
        let Some(source) = self.scopes.get() else {
            return;
        };
        let interval = source.settings.refresh_interval();
        let first = match self.scopes_age() {
            Some(_) => tokio::time::Instant::now() + interval,
            None => tokio::time::Instant::now(),
        };
        let mut every = tokio::time::interval_at(first, interval);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                _ = every.tick() => {
                    tokio::select! {
                        biased;
                        () = &mut stop => return,
                        // Logged inside.
                        _ = self.refresh_scopes() => {}
                    }
                }
            }
        }
    }

    /// Why no request can be decided because of the scopes' freshness, and when to ask
    /// again (the scopes' `refresh_interval`), logged at `error` once per stale spell.
    fn stale_scopes(&self) -> Option<(String, Duration)> {
        let reason = self.scopes_freshness().err()?;
        let retry_after = self.scopes.get()?.settings.refresh_interval();
        let mut freshness = self.freshness();
        if !std::mem::replace(&mut freshness.stale_logged, true) {
            error!("{reason}; every request is refused as unavailable until the scopes load");
        }
        Some((reason, retry_after))
    }

    /// How long a request should wait for the policy source's first load: the interval
    /// [`watch`](Self::watch) looks on, else [`DEFAULT_RELOAD_INTERVAL`].
    fn reload_interval(&self) -> Duration {
        match self
            .watch_interval
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => DEFAULT_RELOAD_INTERVAL,
            millis => Duration::from_millis(millis),
        }
    }
}

/// Stored policy links. See [Delegation](self#delegation).
impl CedarAuthorizer {
    /// Link the delegable templates as the links in `links` say, checked against the
    /// stored scopes, which must be attached first ([`with_scopes`](Self::with_scopes)).
    /// See [Delegation](self#delegation).
    ///
    /// Links are read with the scopes, by [`refresh_scopes`](Self::refresh_scopes), so they
    /// are as fresh as the scopes are, and past `max_staleness` every request is
    /// unavailable alike.
    pub fn with_policy_links(self, links: Arc<dyn PolicyLinks>) -> Result<Self, PolicyError> {
        self.use_policy_links(links)?;
        Ok(self)
    }

    /// [`with_policy_links`](Self::with_policy_links), for an authorizer that is shared
    /// already. Fails without stored scopes, and when links are attached already.
    pub fn use_policy_links(&self, links: Arc<dyn PolicyLinks>) -> Result<(), PolicyError> {
        if self.scopes.get().is_none() {
            return Err(PolicyError::Entities(
                "policy links need stored scopes: attach them with with_scopes first".to_string(),
            ));
        }
        self.links
            .set(LinkSource(links))
            .map_err(|_| PolicyError::Entities("policy links are attached already".to_string()))
    }

    /// Whether stored policy links are attached.
    pub fn has_policy_links(&self) -> bool {
        self.links.get().is_some()
    }

    /// The ids of the links in force: the Cedar policies linked from delegable
    /// templates, in id order. A stored link that is not applied is not among them.
    pub fn link_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .current
            .load()
            .policies
            .policies()
            .filter(|policy| !policy.is_static())
            .map(|policy| policy.id().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// Log, at `warn`, each link newly left out of the policy set, or left out for a new
    /// reason, and remember them all.
    fn report_dropped_links(&self, dropped: BTreeMap<String, String>) {
        let mut reported = self.dropped_links.lock().unwrap_or_else(|e| e.into_inner());
        for (link, reason) in &dropped {
            if reported.get(link) != Some(reason) {
                warn!(link = %link, "a policy link is not applied: {reason}");
            }
        }
        for link in reported.keys() {
            if !dropped.contains_key(link) {
                debug!(link = %link, "a policy link left out before is applied again, or gone");
            }
        }
        *reported = dropped;
    }
}

/// The use cases tell the authorizer after each write, so this replica sees it at once.
#[async_trait]
impl ScopeListener for CedarAuthorizer {
    async fn changed(&self) {
        // A failure is logged inside, and the next refresh tries again.
        let _ = self.refresh_scopes().await;
    }
}

impl Snapshot {
    fn new(policies: cedar::PolicySet) -> Self {
        let actions = policies
            .policies()
            .map(|policy| policy.action_constraint())
            .chain(
                policies
                    .templates()
                    .map(|template| template.action_constraint()),
            )
            .flat_map(|constraint| match constraint {
                cedar::ActionConstraint::Any => Vec::new(),
                cedar::ActionConstraint::Eq(action) => vec![action],
                cedar::ActionConstraint::In(actions) => actions,
            })
            .map(|action| action.id().unescaped().to_string())
            .collect();
        Self {
            base: policies.clone(),
            policies,
            actions,
            schema: None,
            entities_json: None,
            entities: cedar::Entities::empty(),
            namespace: None,
            identity: None,
            digest: None,
            loaded: true,
            scoped: false,
            scopes: None,
            fragments: Vec::new(),
        }
    }

    /// A snapshot from a source's documents, with the settings the authorizer was
    /// built with. The same steps as the builders, in the order they require.
    fn build(
        documents: &PolicyDocuments,
        digest: String,
        namespace: Option<String>,
        identity: Option<IdentitySchema>,
        scoped: bool,
        fragments: Vec<String>,
    ) -> Result<Self, PolicyError> {
        let mut snapshot = Self::new(parse_documents(&documents.policies)?);
        snapshot.namespace = namespace;
        snapshot.identity = identity;
        snapshot.scoped = scoped;
        snapshot.fragments = fragments;
        if let Some(schema) = &documents.schema {
            snapshot.set_schema(schema)?;
        }
        if let Some(entities) = &documents.entities {
            snapshot.set_entities(entities)?;
        }
        snapshot.digest = Some(digest);
        Ok(snapshot)
    }

    fn set_schema(&mut self, schema: &str) -> Result<(), PolicyError> {
        let fragment = if schema.trim_start().starts_with('{') {
            cedar::SchemaFragment::from_json_str(schema)
                .map_err(|e| PolicyError::Schema(e.to_string()))?
        } else {
            let (fragment, warnings) = cedar::SchemaFragment::from_cedarschema_str(schema)
                .map_err(|e| PolicyError::Schema(e.to_string()))?;
            for warning in warnings {
                warn!("cedar schema: {warning}");
            }
            fragment
        };
        let described = fragment
            .to_json_string()
            .ok()
            .and_then(|json| serde_json::from_str::<Value>(&json).ok())
            .unwrap_or_default();
        let namespace = self.namespace.as_deref().unwrap_or_default();
        let system_attributes = declared_attributes(&described, namespace, SYSTEM_TYPE);
        let mut fragments = vec![fragment];
        let (principal_attributes, certificate_attributes) = match &self.identity {
            None => (
                declared_attributes(&described, namespace, PRINCIPAL_TYPE),
                declared_attributes(&described, namespace, CERTIFICATE_TYPE),
            ),
            Some(identity) => {
                for generated in [PRINCIPAL_TYPE, CERTIFICATE_TYPE] {
                    if described[namespace]["entityTypes"].get(generated).is_some() {
                        return Err(PolicyError::Schema(format!(
                            "the service's schema declares `{}`, which jenny generates from \
                             the identity attributes (`security.identity.attributes`); remove \
                             it from the service's schema",
                            self.type_name(generated)
                                .map(|name| name.to_string())
                                .unwrap_or_else(|_| generated.to_string())
                        )));
                    }
                }
                let generated = identity.cedar_schema_with_parents(
                    self.namespace.as_deref(),
                    if self.scoped {
                        &[ROLE_TYPE, SCOPE_TYPE]
                    } else {
                        &[ROLE_TYPE]
                    },
                );
                let (generated, _) = cedar::SchemaFragment::from_cedarschema_str(&generated)
                    .map_err(|e| {
                        PolicyError::Schema(format!(
                            "the generated `User` and `Certificate` types: {e}\n{generated}"
                        ))
                    })?;
                let described = generated
                    .to_json_string()
                    .ok()
                    .and_then(|json| serde_json::from_str::<Value>(&json).ok())
                    .unwrap_or_default();
                fragments.push(generated);
                (
                    declared_attributes(&described, namespace, PRINCIPAL_TYPE),
                    declared_attributes(&described, namespace, CERTIFICATE_TYPE),
                )
            }
        };
        if self.scoped {
            check_scope_types(&described, namespace, self.identity.is_none())?;
        }
        for declarations in &self.fragments {
            let text = match self.namespace.as_deref() {
                Some(namespace) => format!("namespace {namespace} {{\n{declarations}\n}}"),
                None => declarations.clone(),
            };
            let (fragment, _) = cedar::SchemaFragment::from_cedarschema_str(&text)
                .map_err(|e| PolicyError::Schema(format!("a generated fragment: {e}\n{text}")))?;
            fragments.push(fragment);
        }
        let schema = cedar::Schema::from_schema_fragments(fragments)
            .map_err(|e| PolicyError::Schema(e.to_string()))?;

        // Templates included: the validator checks them as written, slots and all.
        let result = cedar::Validator::new(schema.clone())
            .validate(&self.base, cedar::ValidationMode::Strict);
        if !result.validation_passed() {
            let errors: Vec<String> = result
                .validation_errors()
                .map(|e| format!("  - {e}"))
                .collect();
            return Err(PolicyError::Validation(errors.join("\n")));
        }
        for warning in result.validation_warnings() {
            warn!("cedar policies: {warning}");
        }

        self.schema = Some(Schema {
            schema,
            principal_attributes,
            system_attributes,
            certificate_attributes,
        });
        self.rebuild_entities()
    }

    fn set_entities(&mut self, json: &str) -> Result<(), PolicyError> {
        self.entities_json =
            Some(serde_json::from_str(json).map_err(|e| PolicyError::Entities(e.to_string()))?);
        self.rebuild_entities()
    }

    fn schema(&self) -> Option<&cedar::Schema> {
        self.schema.as_ref().map(|schema| &schema.schema)
    }

    /// The static entities, plus the action entities a schema declares (which is where
    /// action groups come from).
    fn rebuild_entities(&mut self) -> Result<(), PolicyError> {
        let invalid =
            |e: cedar::entities_errors::EntitiesError| PolicyError::Entities(e.to_string());
        let mut entities = match self.schema() {
            Some(schema) => schema.action_entities().map_err(invalid)?,
            None => cedar::Entities::empty(),
        };
        if let Some(json) = self.entities_json.clone() {
            let loaded = cedar::Entities::from_json_value(json, self.schema()).map_err(invalid)?;
            entities = entities
                .add_entities(loaded.iter().cloned(), self.schema())
                .map_err(invalid)?;
        }
        self.entities = entities;
        Ok(())
    }

    fn type_name(&self, kind: &str) -> Result<cedar::EntityTypeName, String> {
        let qualified = match &self.namespace {
            Some(namespace) if !kind.contains("::") => format!("{namespace}::{kind}"),
            _ => kind.to_string(),
        };
        cedar::EntityTypeName::from_str(&qualified)
            .map_err(|e| format!("`{qualified}` is not a Cedar entity type name: {e}"))
    }

    fn uid(&self, kind: &str, id: &str) -> Result<cedar::EntityUid, String> {
        Ok(cedar::EntityUid::from_type_name_and_id(
            self.type_name(kind)?,
            cedar::EntityId::new(id),
        ))
    }

    /// The principal's kind (ADR-033): `System` for the service itself, `Certificate`
    /// for a machine certificate, `User` for every other caller, a user's certificate
    /// included (ADR-023 Decisions 6). The kind is never serialised, so a principal
    /// restored from a record is a `User`; inbound `envelope` makes a `Certificate` only
    /// of an event's `Certificate[<id>]` subject (ADR-023 Decisions 5).
    fn principal_type(principal: &Principal) -> PrincipalType {
        match principal.kind() {
            PrincipalKind::System => PrincipalType::System,
            PrincipalKind::Certificate => PrincipalType::Certificate,
            PrincipalKind::User => PrincipalType::User,
        }
    }

    /// The Cedar request for `request`, and the entities it is evaluated against.
    fn query(
        &self,
        principal: &Principal,
        request: &AccessRequest,
    ) -> Result<(cedar::Request, cedar::Entities), String> {
        // `authorize` answers an unloaded snapshot as unavailable before asking this.
        debug_assert!(self.loaded, "queried before the policy source loaded");
        let schema = self.schema();

        // The kind, and for a user the kind of credential, picks the entity type, so no
        // id can pass a user off as the service, nor a certificate's name off as a user.
        let principal_type = Self::principal_type(principal);
        let principal_uid = self.uid(principal_type.name(), principal.id())?;
        let roles = principal
            .roles()
            .iter()
            .map(|role| self.uid(ROLE_TYPE, role))
            .collect::<Result<Vec<_>, _>>()?;

        // Its roles, and with stored scopes the scopes it is a direct member of.
        let memberships: Vec<&str> = self
            .scopes
            .as_ref()
            .and_then(|index| index.memberships.get(&Member::of(principal)))
            .map(|scopes| scopes.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let mut principal_parents = roles.clone();
        for scope in &memberships {
            principal_parents.push(self.uid(SCOPE_TYPE, scope)?);
        }

        let principal_entity = match (&self.identity, principal_type) {
            (Some(identity), PrincipalType::User | PrincipalType::Certificate) => self
                .identified_entity(
                    identity,
                    &principal_uid,
                    principal,
                    &principal_parents,
                    principal_type == PrincipalType::User,
                )?,
            _ => {
                let mut attributes: Map<String, Value> = principal
                    .attributes()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                if !principal.claimed().is_empty() {
                    let claimed = principal.claimed().clone().into_iter().collect();
                    attributes.insert(CLAIMED.to_string(), Value::Object(claimed));
                }
                attributes.insert("id".to_string(), Value::String(principal.id().to_string()));
                if let Some(schema) = &self.schema {
                    let declared = match principal_type {
                        PrincipalType::User => &schema.principal_attributes,
                        PrincipalType::System => &schema.system_attributes,
                        PrincipalType::Certificate => &schema.certificate_attributes,
                    };
                    attributes.retain(|key, _| declared.contains(key));
                }
                self.entity(&principal_uid, attributes, &principal_parents)?
            }
        };

        let mut contributed = vec![principal_entity];
        contributed.extend(
            roles
                .iter()
                .map(|role| cedar::Entity::new_no_attrs(role.clone(), HashSet::new())),
        );
        let mut requested_scopes = BTreeSet::new();
        let resource_uid =
            self.resource_entities(request.resource(), &mut contributed, &mut requested_scopes)?;
        if self.scopes.is_some() {
            // Scopes a static entity puts the resource, or the principal's roles, in.
            let scope_type = self.type_name(SCOPE_TYPE)?;
            let mut starts: Vec<String> = memberships.iter().map(|s| s.to_string()).collect();
            for entity in &contributed {
                let Some(ancestors) = self.entities.ancestors(&entity.uid()) else {
                    continue;
                };
                starts.extend(
                    ancestors
                        .filter(|uid| uid.type_name() == &scope_type)
                        .filter(|uid| self.entities.get(uid).is_none())
                        .map(|uid| uid.id().unescaped().to_string()),
                );
            }
            self.scope_entities(&starts, &requested_scopes, &mut contributed)?;
        }

        // A static entity wins over a contributed one with the same uid, and a uid
        // contributed twice (a parent shared by two branches) is only added once.
        let mut seen = HashSet::new();
        let contributed: Vec<cedar::Entity> = contributed
            .into_iter()
            .filter(|entity| {
                self.entities.get(&entity.uid()).is_none() && seen.insert(entity.uid())
            })
            .collect();
        let entities = self
            .entities
            .clone()
            .add_entities(contributed, schema)
            .map_err(|e| e.to_string())?;

        let action_uid = self.uid(ACTION_TYPE, request.action())?;
        let context =
            match schema {
                Some(schema) => cedar::Context::from_json_value(
                    Value::Object(request.context().clone()),
                    Some((schema, &action_uid)),
                )
                .map_err(|e| e.to_string())?,
                None => cedar::Context::from_pairs(request.context().iter().filter_map(
                    |(key, value)| expression(value).map(|value| (key.clone(), value)),
                ))
                .map_err(|e| e.to_string())?,
            };

        let request = cedar::Request::new(principal_uid, action_uid, resource_uid, context, schema)
            .map_err(|e| e.to_string())?;
        Ok((request, entities))
    }

    /// Push `resource` and its ancestors onto `entities`, returning its uid. With stored
    /// scopes, a `Scope` among them gets its stored parents as well as the request's, and
    /// its id is added to `scopes`.
    fn resource_entities(
        &self,
        resource: &Resource,
        entities: &mut Vec<cedar::Entity>,
        scopes: &mut BTreeSet<String>,
    ) -> Result<cedar::EntityUid, String> {
        let uid = self.uid(resource.kind(), resource.id())?;
        let mut parents = resource
            .parents()
            .iter()
            .map(|parent| self.resource_entities(parent, entities, scopes))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(index) = &self.scopes
            && uid.type_name() == &self.type_name(SCOPE_TYPE)?
        {
            scopes.insert(resource.id().to_string());
            for parent in index.parents.get(resource.id()).into_iter().flatten() {
                let parent = self.uid(SCOPE_TYPE, parent)?;
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
        }
        entities.push(self.entity(&uid, resource.attributes().clone(), &parents)?);
        Ok(uid)
    }

    /// With stored scopes, push the `starts` (the principal's memberships, and scopes
    /// static entities name), the `requested` scopes (which the request contributed
    /// already), and every scope above them, each with its stored parents. A malformed
    /// hierarchy cannot loop: each scope is visited once.
    fn scope_entities(
        &self,
        starts: &[String],
        requested: &BTreeSet<String>,
        entities: &mut Vec<cedar::Entity>,
    ) -> Result<(), String> {
        let Some(index) = &self.scopes else {
            return Ok(());
        };
        let start = starts
            .iter()
            .map(String::as_str)
            .chain(requested.iter().map(String::as_str));
        for scope in index.ancestors(start) {
            if requested.contains(scope) {
                continue;
            }
            let parents = index
                .parents
                .get(scope)
                .into_iter()
                .flatten()
                .map(|parent| self.uid(SCOPE_TYPE, parent))
                .collect::<Result<Vec<_>, _>>()?;
            entities.push(self.entity(&self.uid(SCOPE_TYPE, scope)?, Map::new(), &parents)?);
        }
        Ok(())
    }

    /// With a schema, the attributes are parsed as the schema declares them, which is
    /// what turns a string into a `datetime` or an `ip`. Without one they are taken
    /// literally: a JSON object is a record, never an entity reference.
    fn entity(
        &self,
        uid: &cedar::EntityUid,
        attributes: Map<String, Value>,
        parents: &[cedar::EntityUid],
    ) -> Result<cedar::Entity, String> {
        match self.schema() {
            Some(schema) => {
                let attributes: Map<String, Value> = attributes
                    .into_iter()
                    .filter(|(_, value)| !value.is_null())
                    .collect();
                let parents: Vec<Value> = parents
                    .iter()
                    .map(|parent| {
                        json!({ "type": parent.type_name().to_string(), "id": parent.id().unescaped() })
                    })
                    .collect();
                cedar::Entity::from_json_value(
                    json!({
                        "uid": { "type": uid.type_name().to_string(), "id": uid.id().unescaped() },
                        "attrs": attributes,
                        "parents": parents,
                    }),
                    Some(schema),
                )
                .map_err(|e| e.to_string())
            }
            None => {
                let attributes: HashMap<String, cedar::RestrictedExpression> = attributes
                    .iter()
                    .filter_map(|(key, value)| expression(value).map(|value| (key.clone(), value)))
                    .collect();
                cedar::Entity::new(uid.clone(), attributes, parents.iter().cloned().collect())
                    .map_err(|e| e.to_string())
            }
        }
    }
}

/// The record claimed values are shown to policies as: `principal.claimed`.
const CLAIMED: &str = "claimed";

impl Snapshot {
    /// A user principal as the identity schema declares it: `id`, the attributes Cedar
    /// may see, and the claimed values of the `user_editable` ones in `claimed`, each
    /// conformed to its type, so an entity attribute is a reference to an entity. A
    /// certificate principal the same, without `claimed` (`with_claimed` false): its
    /// generated type has none.
    fn identified_entity(
        &self,
        identity: &IdentitySchema,
        uid: &cedar::EntityUid,
        principal: &Principal,
        roles: &[cedar::EntityUid],
        with_claimed: bool,
    ) -> Result<cedar::Entity, String> {
        let (attributes, mut claimed) = identity.cedar_view(principal);
        if !with_claimed {
            claimed.clear();
        }
        let id = Value::String(principal.id().to_string());
        if self.schema.is_some() {
            // Cedar's JSON entity format, parsed against the schema.
            let typed = |values: Vec<CedarValue<'_>>| {
                values
                    .into_iter()
                    .map(|(name, kind, value)| {
                        Ok((name.to_string(), self.typed_json(kind, value)?))
                    })
                    .collect::<Result<Map<String, Value>, String>>()
            };
            let mut record = typed(attributes)?;
            let claimed = typed(claimed)?;
            if !claimed.is_empty() {
                record.insert(CLAIMED.to_string(), Value::Object(claimed));
            }
            record.insert("id".to_string(), id);
            return self.entity(uid, record, roles);
        }
        let typed = |values: Vec<CedarValue<'_>>| {
            values
                .into_iter()
                .map(|(name, kind, value)| {
                    Ok((name.to_string(), self.typed_expression(kind, &value)?))
                })
                .collect::<Result<Vec<(String, cedar::RestrictedExpression)>, String>>()
        };
        let mut record: HashMap<String, cedar::RestrictedExpression> =
            typed(attributes)?.into_iter().collect();
        let claimed = typed(claimed)?;
        if !claimed.is_empty() {
            record.insert(
                CLAIMED.to_string(),
                cedar::RestrictedExpression::new_record(claimed).map_err(|e| e.to_string())?,
            );
        }
        record.insert(
            "id".to_string(),
            cedar::RestrictedExpression::new_string(principal.id().to_string()),
        );
        cedar::Entity::new(uid.clone(), record, roles.iter().cloned().collect())
            .map_err(|e| e.to_string())
    }

    /// A conformed value in Cedar's JSON entity format: an entity id escaped as a
    /// reference to an entity of the declared type, in the namespace.
    fn typed_json(&self, kind: &AttributeType, value: Value) -> Result<Value, String> {
        Ok(match (kind, value) {
            (AttributeType::Entity(name), Value::String(id)) => json!({
                "__entity": { "type": self.type_name(name)?.to_string(), "id": id }
            }),
            (AttributeType::Set(element), Value::Array(values)) => Value::Array(
                values
                    .into_iter()
                    .map(|value| self.typed_json(element, value))
                    .collect::<Result<_, _>>()?,
            ),
            (AttributeType::Record(fields), Value::Object(values)) => Value::Object(
                values
                    .into_iter()
                    .filter_map(|(name, value)| {
                        let kind = fields.get(&name)?;
                        Some(self.typed_json(kind, value).map(|value| (name, value)))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            (_, value) => value,
        })
    }

    /// The same, as a Cedar expression, for an authorizer without a schema.
    fn typed_expression(
        &self,
        kind: &AttributeType,
        value: &Value,
    ) -> Result<cedar::RestrictedExpression, String> {
        let mismatch = || format!("`{value}` does not match {kind:?}");
        Ok(match (kind, value) {
            (AttributeType::Entity(name), Value::String(id)) => {
                cedar::RestrictedExpression::new_entity_uid(self.uid(name, id)?)
            }
            (AttributeType::Set(element), Value::Array(values)) => {
                cedar::RestrictedExpression::new_set(
                    values
                        .iter()
                        .map(|value| self.typed_expression(element, value))
                        .collect::<Result<Vec<_>, _>>()?,
                )
            }
            (AttributeType::Record(fields), Value::Object(values)) => {
                cedar::RestrictedExpression::new_record(
                    values
                        .iter()
                        .filter_map(|(name, value)| {
                            let kind = fields.get(name)?;
                            Some(
                                self.typed_expression(kind, value)
                                    .map(|value| (name.clone(), value)),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                )
                .map_err(|e| e.to_string())?
            }
            (_, value) => expression(value).ok_or_else(mismatch)?,
        })
    }
}

/// What the credential policies decided.
enum CredentialDecision {
    /// No restricted credential, or a request inside its scopes and actions.
    Allowed,
    /// Outside them: the policy that forbade it.
    Forbidden(String),
    /// Could not be evaluated, which denies.
    Failed(String),
}

impl CedarAuthorizer {
    /// Hold a restricted credential to its scopes and actions: [`CREDENTIAL_POLICIES`],
    /// without the schema, over the entities `query` was built with.
    fn check_credential(
        &self,
        snapshot: &Snapshot,
        principal: &Principal,
        query: &cedar::Request,
        entities: &cedar::Entities,
    ) -> CredentialDecision {
        let Some(credential) = principal.credential().filter(|c| c.is_restricted()) else {
            return CredentialDecision::Allowed;
        };
        let restriction =
            |kind: &str, ids: &[String]| -> Result<cedar::RestrictedExpression, String> {
                Ok(cedar::RestrictedExpression::new_set(
                    ids.iter()
                        .map(|id| {
                            snapshot
                                .uid(kind, id)
                                .map(cedar::RestrictedExpression::new_entity_uid)
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ))
            };
        let request = (|| -> Result<cedar::Request, String> {
            let mut fields = Vec::new();
            if let Some(scopes) = credential.scopes() {
                fields.push(("scopes".to_string(), restriction(SCOPE_TYPE, scopes)?));
            }
            if let Some(actions) = credential.actions() {
                fields.push(("actions".to_string(), restriction(ACTION_TYPE, actions)?));
            }
            let record =
                cedar::RestrictedExpression::new_record(fields).map_err(|e| e.to_string())?;
            let context = cedar::Context::from_pairs([("credential".to_string(), record)])
                .map_err(|e| e.to_string())?;
            let missing =
                || "the request has no concrete principal, action or resource".to_string();
            cedar::Request::new(
                query.principal().ok_or_else(missing)?.clone(),
                query.action().ok_or_else(missing)?.clone(),
                query.resource().ok_or_else(missing)?.clone(),
                context,
                None,
            )
            .map_err(|e| e.to_string())
        })();
        let request = match request {
            Ok(request) => request,
            Err(reason) => return CredentialDecision::Failed(reason),
        };
        let response = self
            .engine
            .is_authorized(&request, &self.credential_policies, entities);
        if let Some(failure) = response.diagnostics().errors().next() {
            return CredentialDecision::Failed(failure.to_string());
        }
        match response.decision() {
            cedar::Decision::Allow => CredentialDecision::Allowed,
            cedar::Decision::Deny => CredentialDecision::Forbidden(
                response
                    .diagnostics()
                    .reason()
                    .map(ToString::to_string)
                    .min()
                    .unwrap_or_else(|| DEFAULT_DENY.to_string()),
            ),
        }
    }
}

#[async_trait]
impl Authorizer for CedarAuthorizer {
    async fn authorize(
        &self,
        principal: &Principal,
        request: &AccessRequest,
    ) -> Result<(), AuthorizationError> {
        // One snapshot for the whole evaluation, so a swap in between cannot mix sets.
        let snapshot = self.current.load_full();
        let denied = || {
            AuthorizationError::denied(format!(
                "{principal} may not {} {}",
                request.action(),
                request.resource()
            ))
        };

        // What cannot be decided now but will be once a load succeeds is unavailable,
        // never allowed: it still fails closed, with a status that says to retry.
        if let Some((reason, retry_after)) = self.stale_scopes() {
            debug!(
                principal = principal.id(),
                action = request.action(),
                resource = %request.resource(),
                "unavailable: {reason}"
            );
            snapshot.count_denial(STALE_SCOPES, request);
            return Err(AuthorizationError::unavailable(
                format!("authorization is unavailable: {reason}"),
                retry_after,
            ));
        }
        if !snapshot.loaded {
            debug!(
                principal = principal.id(),
                action = request.action(),
                resource = %request.resource(),
                "unavailable: no policies have been loaded from the policy source yet"
            );
            snapshot.count_denial(DEFAULT_DENY, request);
            return Err(AuthorizationError::unavailable(
                "authorization is unavailable: no policies have been loaded yet",
                self.reload_interval(),
            ));
        }

        let (query, entities) = snapshot.query(principal, request).map_err(|reason| {
            error!(
                principal = principal.id(),
                action = request.action(),
                resource = %request.resource(),
                "authorization request could not be evaluated, denying: {reason}"
            );
            snapshot.count_denial(DEFAULT_DENY, request);
            denied()
        })?;

        // The credential's own limits first: whatever the service's policies say, a
        // request outside them is denied.
        match self.check_credential(&snapshot, principal, &query, &entities) {
            CredentialDecision::Allowed => {}
            CredentialDecision::Forbidden(policy) => {
                debug!(principal = principal.id(), action = request.action(), resource = %request.resource(), forbidden_by = %policy, "denied: outside the credential's scopes or actions");
                snapshot.count_denial(&policy, request);
                return Err(denied());
            }
            CredentialDecision::Failed(reason) => {
                error!(
                    principal = principal.id(),
                    action = request.action(),
                    resource = %request.resource(),
                    "the credential's scopes could not be evaluated, denying: {reason}"
                );
                snapshot.count_denial("jenny::credential-scopes", request);
                return Err(denied());
            }
        }

        let response = self
            .engine
            .is_authorized(&query, &snapshot.policies, &entities);
        let mut forbid_failed = false;
        let mut failed_forbid = None;
        for failure in response.diagnostics().errors() {
            let cedar::AuthorizationError::PolicyEvaluationError(failure) = failure;
            let forbids = snapshot
                .policies
                .policy(failure.policy_id())
                .is_some_and(|policy| policy.effect() == cedar::Effect::Forbid);
            forbid_failed |= forbids;
            if forbids && failed_forbid.is_none() {
                failed_forbid = Some(failure.policy_id().to_string());
            }
            warn!(policy = %failure.policy_id(), "skipped a policy that failed to evaluate: {failure}");
        }

        let reasons: Vec<String> = response
            .diagnostics()
            .reason()
            .map(ToString::to_string)
            .collect();
        match response.decision() {
            cedar::Decision::Allow if !forbid_failed => {
                debug!(principal = principal.id(), action = request.action(), resource = %request.resource(), policies = ?reasons, "authorized");
                Ok(())
            }
            _ => {
                debug!(principal = principal.id(), action = request.action(), resource = %request.resource(), forbidden_by = ?reasons, forbid_failed, "denied");
                // A forbid that held, else one that failed to evaluate, else nothing
                // permitted it.
                let determining = reasons
                    .iter()
                    .min()
                    .cloned()
                    .or(failed_forbid)
                    .unwrap_or_else(|| DEFAULT_DENY.to_string());
                snapshot.count_denial(&determining, request);
                Err(denied())
            }
        }
    }
}

/// The `policy` label of a denial no policy determined: nothing permitted the request,
/// or it could not be evaluated.
pub const DEFAULT_DENY: &str = "default";

/// The `policy` label of a request refused because the stored scopes are stale (or have
/// not loaded yet): answered [`AuthorizationError::Unavailable`], and still counted with
/// the denials, since nothing was allowed.
pub const STALE_SCOPES: &str = "jenny::scopes-stale";

static DENIALS: std::sync::LazyLock<jenny_core::metrics::Counter> =
    std::sync::LazyLock::new(|| {
        jenny_core::metrics::framework::counter("jenny.authz.denials", "{request}")
            .description("Requests the policies denied, by determining policy and action")
            .build()
    });

impl Snapshot {
    /// Count a denial, by policy id and action. An action the policies never name, an
    /// HTTP method a client made up among them, is `other`, so a client cannot add
    /// time series.
    fn count_denial(&self, policy: &str, request: &AccessRequest) {
        let action = if self.actions.contains(request.action()) {
            request.action().to_string()
        } else {
            "other".to_string()
        };
        DENIALS.add(1, &[("policy", policy.to_string()), ("action", action)]);
    }
}

/// Parse each document and merge them into one set. An `@id` defined twice, in one
/// document or across two, fails, even when both say the same: two files that define
/// one id are a mistake whichever of them is edited next.
fn parse_documents(documents: &[source::PolicyText]) -> Result<cedar::PolicySet, PolicyError> {
    let mut policies = cedar::PolicySet::new();
    let mut origins: HashMap<String, &str> = HashMap::new();
    for document in documents {
        let parsed = parse_policies(&document.text, &document.origin)?;
        let ids = parsed
            .templates()
            .map(|template| template.id())
            .chain(parsed.policies().map(|policy| policy.id()));
        for id in ids {
            if let Some(first) = origins.insert(id.to_string(), &document.origin) {
                return Err(PolicyError::Policies {
                    origin: document.origin.clone(),
                    detail: format!("the id `{id}` is already defined in {first}"),
                });
            }
        }
        policies
            .merge(&parsed, false)
            .map_err(|e| PolicyError::Policies {
                origin: document.origin.clone(),
                detail: e.to_string(),
            })?;
    }
    Ok(policies)
}

/// Parse `source`, naming each policy by its `@id` annotation or its position among the
/// policies (`<origin>#<n>`), and each template by its `@id` or its position among the
/// templates (`<origin>#template<n>`). An id used twice fails.
fn parse_policies(source: &str, origin: &str) -> Result<cedar::PolicySet, PolicyError> {
    let invalid = |detail: String| PolicyError::Policies {
        origin: origin.to_string(),
        detail,
    };
    let parsed = cedar::PolicySet::from_str(source).map_err(|e| invalid(e.to_string()))?;

    let mut policies = cedar::PolicySet::new();
    let mut ids = HashSet::new();
    let mut unique = |id: String| {
        if ids.insert(id.clone()) {
            Ok(cedar::PolicyId::new(id))
        } else {
            Err(invalid(format!("the id `{id}` is defined twice")))
        }
    };
    for (position, template) in parsed.templates().enumerate() {
        let id = template
            .annotation("id")
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{origin}#template{position}"));
        policies
            .add_template(template.new_id(unique(id)?))
            .map_err(|e| invalid(e.to_string()))?;
    }
    for (position, policy) in parsed.policies().enumerate() {
        let id = policy
            .annotation("id")
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{origin}#{position}"));
        policies
            .add(policy.new_id(unique(id)?))
            .map_err(|e| invalid(e.to_string()))?;
    }
    links::check_delegable(&policies, origin)?;
    Ok(policies)
}

/// With stored scopes, a schema must declare `Scope` as a member of `Scope`, and the
/// principals it declares (`User` and `Certificate` unless jenny generates them,
/// `System`) as members of `Scope`, or a request with a scope or a member would not
/// conform and be denied.
fn check_scope_types(
    schema: &Value,
    namespace: &str,
    check_users: bool,
) -> Result<(), PolicyError> {
    let types = &schema[namespace]["entityTypes"];
    let in_scope = |kind: &str| {
        types[kind]["memberOfTypes"]
            .as_array()
            .is_some_and(|parents| {
                parents.iter().filter_map(Value::as_str).any(|parent| {
                    parent == SCOPE_TYPE || parent.ends_with(&format!("::{SCOPE_TYPE}"))
                })
            })
    };
    let qualified = |kind: &str| match namespace {
        "" => kind.to_string(),
        namespace => format!("{namespace}::{kind}"),
    };
    if types.get(SCOPE_TYPE).is_none() {
        return Err(PolicyError::Schema(format!(
            "stored scopes are configured, so the schema must declare `{}`: \
             `entity {SCOPE_TYPE} in [{SCOPE_TYPE}];`",
            qualified(SCOPE_TYPE)
        )));
    }
    let mut kinds = vec![SCOPE_TYPE, SYSTEM_TYPE];
    if check_users {
        kinds.extend([PRINCIPAL_TYPE, CERTIFICATE_TYPE]);
    }
    for kind in kinds {
        if types.get(kind).is_some() && !in_scope(kind) {
            return Err(PolicyError::Schema(format!(
                "stored scopes are configured, so `{}` must be declared a member of \
                 `{SCOPE_TYPE}` (`entity {kind} in [{}{SCOPE_TYPE}]`): scopes nest, and \
                 principals are members of them",
                qualified(kind),
                if kind == SCOPE_TYPE { "" } else { "Role, " }
            )));
        }
    }
    Ok(())
}

/// The attributes `namespace::type_name` declares, read from a schema's JSON form.
fn declared_attributes(schema: &Value, namespace: &str, type_name: &str) -> HashSet<String> {
    let declarations = &schema[namespace];
    let mut shape = &declarations["entityTypes"][type_name]["shape"];
    // A shape may name a common type instead of spelling out a record.
    if shape.get("attributes").is_none()
        && let Some(name) = shape["name"].as_str().or_else(|| shape["type"].as_str())
    {
        shape = &declarations["commonTypes"][name];
    }
    shape["attributes"]
        .as_object()
        .map(|attributes| attributes.keys().cloned().collect())
        .unwrap_or_default()
}

/// A JSON value as a literal Cedar value. `null` and non-integer numbers have no Cedar
/// equivalent and are dropped.
fn expression(value: &Value) -> Option<cedar::RestrictedExpression> {
    match value {
        Value::Null => None,
        Value::Bool(value) => Some(cedar::RestrictedExpression::new_bool(*value)),
        Value::Number(value) => value.as_i64().map(cedar::RestrictedExpression::new_long),
        Value::String(value) => Some(cedar::RestrictedExpression::new_string(value.clone())),
        Value::Array(values) => Some(cedar::RestrictedExpression::new_set(
            values.iter().filter_map(expression),
        )),
        Value::Object(fields) => cedar::RestrictedExpression::new_record(
            fields
                .iter()
                .filter_map(|(key, value)| expression(value).map(|value| (key.clone(), value))),
        )
        .ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::domain::{CredentialDescriptor, CredentialKind};

    fn principal(id: &str, roles: &[&str]) -> Principal {
        Principal::builder(id)
            .with_attribute("roles", roles)
            .build()
    }

    fn route(template: &str) -> Resource {
        Resource::new("Route", template).within(
            Resource::new("Resource", "urn:shop:orders")
                .within(Resource::new("Adapter", "urn:shop")),
        )
    }

    async fn allows(authorizer: &CedarAuthorizer, who: &Principal, request: AccessRequest) -> bool {
        authorizer.authorize(who, &request).await.is_ok()
    }

    const SCHEMA: &str = r#"
        entity Role in [Role];
        entity User in [Role] { id: String, tenant?: String };
        entity Adapter;
        entity Resource in [Adapter];
        entity Route in [Resource];
        entity Note { owner: String };
        type Http = { path: String };
        action "GET", "DELETE" appliesTo { principal: [User], resource: [Route], context: Http };
        action archive appliesTo { principal: [User], resource: [Note] };
    "#;

    #[tokio::test]
    async fn denials_are_counted_by_determining_policy_and_a_known_action() {
        let recording = jenny_core::testing::metrics::recording();
        let authorizer = CedarAuthorizer::new(
            r#"@id("metrics-staff-read")
               permit (principal in Role::"MetricsStaff", action == Action::"GET", resource);
               @id("metrics-no-delete")
               forbid (principal, action == Action::"DELETE", resource);"#,
        )
        .unwrap();
        let staff = Principal::builder("metrics-u-4711")
            .with_attribute("roles", ["MetricsStaff"])
            .build();
        let stranger = Principal::builder("metrics-u-4712").build();
        let request = |action: &str| AccessRequest::new(action, route("/api/orders/{id}"));

        assert!(allows(&authorizer, &staff, request("GET")).await);
        assert!(!allows(&authorizer, &staff, request("DELETE")).await);
        assert!(!allows(&authorizer, &stranger, request("GET")).await);
        assert!(!allows(&authorizer, &stranger, request("BREW-4711")).await);

        let ours: Vec<_> = recording
            .points("jenny.authz.denials")
            .into_iter()
            .filter(|p| {
                p.attribute("policy")
                    .is_some_and(|policy| policy.starts_with("metrics-") || policy == DEFAULT_DENY)
            })
            .map(|p| {
                assert_eq!(p.keys(), ["action", "policy"]);
                (
                    p.attribute("policy").unwrap().to_string(),
                    p.attribute("action").unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            ours.contains(&("metrics-no-delete".into(), "DELETE".into())),
            "{ours:?}"
        );
        assert!(
            ours.contains(&(DEFAULT_DENY.into(), "GET".into())),
            "{ours:?}"
        );
        assert!(
            ours.contains(&(DEFAULT_DENY.into(), "other".into())),
            "{ours:?}"
        );
        assert!(
            recording
                .points("jenny.authz.denials")
                .iter()
                .all(|p| p.attributes.values().all(|v| !v.contains("4711"))),
            "no principal id, no made-up action"
        );
    }

    #[tokio::test]
    async fn a_system_principal_is_a_system_entity_that_no_user_id_can_forge() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal == System::"my-notes/tasks", action == Action::"archive", resource is Note);"#,
        )
        .unwrap();
        let archive = || AccessRequest::new("archive", Resource::new("Note", 7));

        let tasks = Principal::system("my-notes", "tasks");
        assert!(allows(&authorizer, &tasks, archive()).await);
        // Another component of the same service is another entity.
        assert!(
            !allows(
                &authorizer,
                &Principal::system("my-notes", "events"),
                archive()
            )
            .await
        );

        // A token can carry any `sub`, but not the entity type.
        for forged in ["my-notes/tasks", "System[my-notes/tasks]"] {
            let user = Principal::builder(forged).build();
            assert!(!allows(&authorizer, &user, archive()).await, "{forged}");
        }
        let claimed: Principal =
            serde_json::from_value(json!({ "sub": "my-notes/tasks", "kind": "System" })).unwrap();
        assert!(!allows(&authorizer, &claimed, archive()).await);
    }

    #[tokio::test]
    async fn a_system_principal_holds_the_roles_it_was_given() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Maintenance", action == Action::"archive", resource);
               permit (principal is System, action == Action::"GET", resource is Route);"#,
        )
        .unwrap();
        let archive = || AccessRequest::new("archive", Resource::new("Note", 7));

        let bare = Principal::system("my-notes", "tasks");
        assert!(
            !allows(&authorizer, &bare, archive()).await,
            "no roles by default"
        );
        let maintainer = Principal::system("my-notes", "tasks").with_roles(["Maintenance"]);
        assert!(allows(&authorizer, &maintainer, archive()).await);

        let get = || AccessRequest::new("GET", route("/api/orders"));
        assert!(allows(&authorizer, &bare, get()).await);
        assert!(!allows(&authorizer, &principal("u-1", &["Maintenance"]), get()).await);
    }

    #[tokio::test]
    async fn with_a_schema_a_system_principal_needs_the_system_type() {
        let with_system = format!(
            "{SCHEMA}\nentity System in [Role] {{ id: String }};\n\
             action tidy appliesTo {{ principal: [System], resource: [Note] }};"
        );
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal is System, action == Action::"tidy", resource);"#,
        )
        .unwrap()
        .with_schema(&with_system)
        .unwrap();
        let tidy = || {
            AccessRequest::new(
                "tidy",
                Resource::new("Note", 1).with_attribute("owner", "u-1"),
            )
        };
        assert!(allows(&authorizer, &Principal::system("my-notes", "tasks"), tidy()).await);

        // Without `System` in the schema, the request cannot be evaluated: denied.
        let without =
            CedarAuthorizer::new(r#"permit (principal, action == Action::"archive", resource);"#)
                .unwrap()
                .with_schema(SCHEMA)
                .unwrap();
        let archive = AccessRequest::new(
            "archive",
            Resource::new("Note", 1).with_attribute("owner", "u-1"),
        );
        assert!(!allows(&without, &Principal::system("my-notes", "tasks"), archive).await);
    }

    /// A machine certificate as the certificate authenticator builds it.
    fn certificate(id: &str, roles: &[&str]) -> Principal {
        Principal::builder(id)
            .with_attribute("roles", roles)
            .with_attribute("subject", format!("CN={id},O=Shop"))
            .with_attribute("serial", "01:A4")
            .with_attribute("san_dns", Vec::<String>::new())
            .with_attribute("not_after", 4_102_444_800_u64)
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate))
    }

    /// `principal` as a machine certificate of the same id, attributes and claimed values.
    fn as_machine(principal: &Principal) -> Principal {
        let mut builder = Principal::builder(principal.id());
        for (name, value) in principal.attributes() {
            builder = builder.with_attribute(name.clone(), value.clone());
        }
        for (name, value) in principal.claimed() {
            builder = builder.with_claimed(name.clone(), value.clone());
        }
        builder
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate))
    }

    fn with_credential(id: &str, kind: CredentialKind) -> Principal {
        principal(id, &[]).with_credential(CredentialDescriptor::new(kind))
    }

    #[tokio::test]
    async fn a_certificate_principal_is_a_certificate_entity_that_no_user_matches() {
        let for_user = CedarAuthorizer::new(
            r#"permit (principal == User::"admin", action == Action::"archive", resource);"#,
        )
        .unwrap();
        let for_certificate = CedarAuthorizer::new(
            r#"permit (principal == Certificate::"admin", action == Action::"archive", resource);"#,
        )
        .unwrap();
        let archive = || AccessRequest::new("archive", Resource::new("Note", 7));

        // Every credential, and none at all, is a user's, a user's certificate
        // included (ADR-023 Decisions 6): the principal's kind decides, not the credential's.
        let users = [
            principal("admin", &[]),
            with_credential("admin", CredentialKind::Certificate),
            with_credential("admin", CredentialKind::JsonWebToken),
            with_credential("admin", CredentialKind::OpaqueToken),
            with_credential("admin", CredentialKind::ApiKey),
            with_credential("admin", CredentialKind::SignedKey),
        ];
        for user in &users {
            assert!(allows(&for_user, user, archive()).await, "{user:?}");
            assert!(!allows(&for_certificate, user, archive()).await, "{user:?}");
        }
        let admin = certificate("admin", &[]);
        assert!(!allows(&for_user, &admin, archive()).await);
        assert!(allows(&for_certificate, &admin, archive()).await);
        // Another certificate's name is another entity.
        assert!(!allows(&for_certificate, &certificate("ops", &[]), archive()).await);

        // Serde never restores a credential, so a stored or forwarded caller is a user.
        let restored: Principal =
            serde_json::from_value(serde_json::to_value(&admin).unwrap()).unwrap();
        assert!(restored.credential().is_none());
        assert!(allows(&for_user, &restored, archive()).await);
        assert!(!allows(&for_certificate, &restored, archive()).await);
    }

    #[tokio::test]
    async fn a_certificate_principal_matches_is_certificate_and_holds_its_roles() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal is Certificate, action == Action::"GET", resource is Route)
                 when { principal.subject like "*,O=Shop" && principal.id == "orders" };
               permit (principal in Role::"Maintenance", action == Action::"archive", resource);"#,
        )
        .unwrap();
        let get = || AccessRequest::new("GET", route("/api/orders"));
        let archive = || AccessRequest::new("archive", Resource::new("Note", 7));

        assert!(allows(&authorizer, &certificate("orders", &[]), get()).await);
        assert!(!allows(&authorizer, &certificate("orders", &[]), archive()).await);
        // A user with the same id and attributes is not a certificate.
        let user = Principal::builder("orders")
            .with_attribute("subject", "CN=orders,O=Shop")
            .build();
        assert!(!allows(&authorizer, &user, get()).await);

        let maintainer = certificate("orders", &["Maintenance"]);
        assert!(allows(&authorizer, &maintainer, archive()).await);
    }

    #[tokio::test]
    async fn with_a_schema_a_certificate_principal_needs_the_certificate_type() {
        // `SCHEMA` declares no `Certificate`: the request does not validate, so denied.
        let without =
            CedarAuthorizer::new(r#"permit (principal, action == Action::"archive", resource);"#)
                .unwrap()
                .with_schema(SCHEMA)
                .unwrap();
        let archive = || {
            AccessRequest::new(
                "archive",
                Resource::new("Note", 1).with_attribute("owner", "u-1"),
            )
        };
        assert!(allows(&without, &principal("admin", &[]), archive()).await);
        assert!(!allows(&without, &certificate("admin", &[]), archive()).await);

        // Declared: only its declared attributes are kept, so an undeclared one (`serial`,
        // `san_dns`, …) does not fail the request, and a declared one reaches the policy.
        let with_certificate = format!(
            "{SCHEMA}\nentity Certificate in [Role] {{ id: String, subject: String, not_after: Long }};\n\
             action rotate appliesTo {{ principal: [Certificate], resource: [Note] }};"
        );
        let with = CedarAuthorizer::new(
            r#"permit (principal is Certificate, action == Action::"rotate", resource)
                 when { principal.subject == "CN=admin,O=Shop" && principal.not_after > 0 };"#,
        )
        .unwrap()
        .with_schema(&with_certificate)
        .unwrap();
        let rotate = || {
            AccessRequest::new(
                "rotate",
                Resource::new("Note", 1).with_attribute("owner", "u-1"),
            )
        };
        assert!(allows(&with, &certificate("admin", &[]), rotate()).await);
        assert!(!allows(&with, &certificate("ops", &[]), rotate()).await);
        // `rotate` applies to certificates only.
        assert!(!allows(&with, &principal("admin", &[]), rotate()).await);

        // A policy reading an undeclared attribute fails validation at startup.
        let error = CedarAuthorizer::new(
            r#"permit (principal is Certificate, action == Action::"rotate", resource)
                 when { principal.serial == "01:A4" };"#,
        )
        .unwrap()
        .with_schema(&with_certificate)
        .unwrap_err();
        assert!(matches!(error, PolicyError::Validation(_)), "{error}");
    }

    #[tokio::test]
    async fn in_a_namespace_a_certificate_principal_is_namespaced() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal == Shop::Certificate::"admin", action == Shop::Action::"archive", resource);"#,
        )
        .unwrap()
        .in_namespace("Shop");
        let archive = || AccessRequest::new("archive", Resource::new("Note", 7));
        assert!(allows(&authorizer, &certificate("admin", &[]), archive()).await);
        assert!(!allows(&authorizer, &principal("admin", &[]), archive()).await);

        // With a schema, the declared attributes are read from the namespace too.
        let schema = "namespace Shop {
            entity Role;
            entity Note;
            entity Certificate in [Role] { id: String, subject: String };
            action archive appliesTo { principal: [Certificate], resource: [Note] };
        }";
        let with = CedarAuthorizer::new(
            r#"permit (principal is Shop::Certificate, action == Shop::Action::"archive", resource)
                 when { principal.subject == "CN=admin,O=Shop" };"#,
        )
        .unwrap()
        .in_namespace("Shop")
        .with_schema(schema)
        .unwrap();
        assert!(allows(&with, &certificate("admin", &[]), archive()).await);
        assert!(!allows(&with, &certificate("ops", &[]), archive()).await);
    }

    #[tokio::test]
    async fn membership_grants_a_whole_resource_but_only_the_named_actions() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Reader", action == Action::"GET", resource in Resource::"urn:shop:orders");"#,
        )
        .unwrap();
        let reader = principal("u-1", &["Reader"]);

        assert!(
            allows(
                &authorizer,
                &reader,
                AccessRequest::new("GET", route("/api/orders/{id}"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &reader,
                AccessRequest::new("DELETE", route("/api/orders/{id}"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &principal("u-2", &["Stranger"]),
                AccessRequest::new("GET", route("/api/orders"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_route_template_matches_exactly() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal, action, resource == Route::"/api/orders/{id}");"#,
        )
        .unwrap();
        let anyone = principal("u-1", &[]);

        assert!(
            allows(
                &authorizer,
                &anyone,
                AccessRequest::new("GET", route("/api/orders/{id}"))
            )
            .await
        );
        // What the glob-based RBAC used to over-grant: neither a deeper route nor a
        // sibling with the same prefix is covered.
        assert!(
            !allows(
                &authorizer,
                &anyone,
                AccessRequest::new("GET", route("/api/orders/{id}/refunds"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &anyone,
                AccessRequest::new("GET", route("/api/orders-admin/{id}"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_forbid_overrides_a_permit() {
        let authorizer = CedarAuthorizer::new(
            r#"
            permit (principal, action, resource);
            forbid (principal in Role::"Suspended", action, resource);
            "#,
        )
        .unwrap();
        assert!(
            allows(
                &authorizer,
                &principal("u-1", &[]),
                AccessRequest::new("GET", route("/x"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &principal("u-2", &["Suspended"]),
                AccessRequest::new("GET", route("/x"))
            )
            .await
        );
    }

    fn scoped(id: &str, scopes: Option<&[&str]>, actions: Option<&[&str]>) -> Principal {
        use jenny_core::domain::{CredentialDescriptor, CredentialKind};
        let mut credential = CredentialDescriptor::new(CredentialKind::SignedKey).with_id("k");
        if let Some(scopes) = scopes {
            credential = credential.with_scopes(scopes.iter().copied());
        }
        if let Some(actions) = actions {
            credential = credential.with_actions(actions.iter().copied());
        }
        principal(id, &["Admin"]).with_credential(credential)
    }

    fn note_in(id: i64, scope: &str) -> Resource {
        Resource::new("Note", id).within(Resource::new(SCOPE_TYPE, scope))
    }

    #[tokio::test]
    async fn a_credentials_scopes_override_a_permit() {
        let recording = jenny_core::testing::metrics::recording();
        let authorizer =
            CedarAuthorizer::new(r#"permit (principal in Role::"Admin", action, resource);"#)
                .unwrap();
        let key = scoped("u-scoped-4711", Some(&["p-1"]), None);
        assert!(
            allows(
                &authorizer,
                &key,
                AccessRequest::new("archive", note_in(1, "p-1"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &key,
                AccessRequest::new("archive", note_in(2, "p-2"))
            )
            .await
        );
        // A resource with no scope at all is outside every one.
        assert!(!allows(&authorizer, &key, AccessRequest::new("GET", route("/x"))).await);
        // The scope itself is in scope.
        assert!(
            allows(
                &authorizer,
                &key,
                AccessRequest::new("GET", Resource::new(SCOPE_TYPE, "p-1"))
            )
            .await
        );
        // An empty list allows nothing.
        let nothing = scoped("u-2", Some(&[]), None);
        assert!(
            !allows(
                &authorizer,
                &nothing,
                AccessRequest::new("archive", note_in(1, "p-1"))
            )
            .await
        );

        assert!(
            recording
                .points("jenny.authz.denials")
                .iter()
                .any(|p| { p.attribute("policy") == Some("jenny::credential-scopes") })
        );
    }

    #[tokio::test]
    async fn a_credentials_actions_override_a_permit() {
        let authorizer =
            CedarAuthorizer::new(r#"permit (principal in Role::"Admin", action, resource);"#)
                .unwrap();
        let reader = scoped("u-1", None, Some(&["GET"]));
        assert!(allows(&authorizer, &reader, AccessRequest::new("GET", route("/x"))).await);
        assert!(
            !allows(
                &authorizer,
                &reader,
                AccessRequest::new("DELETE", route("/x"))
            )
            .await
        );

        let both = scoped("u-1", Some(&["p-1"]), Some(&["archive"]));
        assert!(
            allows(
                &authorizer,
                &both,
                AccessRequest::new("archive", note_in(1, "p-1"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &both,
                AccessRequest::new("delete", note_in(1, "p-1"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &both,
                AccessRequest::new("archive", note_in(1, "p-2"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_credential_never_grants_what_the_policies_do_not() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Admin", action == Action::"GET", resource);"#,
        )
        .unwrap();
        let key = scoped("u-1", Some(&["p-1"]), Some(&["GET", "archive"]));
        assert!(
            !allows(
                &authorizer,
                &key,
                AccessRequest::new("archive", note_in(1, "p-1"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn principals_without_a_restricted_credential_are_unaffected() {
        use jenny_core::domain::{CredentialDescriptor, CredentialKind};
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Admin", action, resource);
               permit (principal is System, action, resource);"#,
        )
        .unwrap();
        let request = || AccessRequest::new("archive", note_in(1, "p-1"));
        let plain = principal("u-1", &["Admin"]);
        let unrestricted = principal("u-1", &["Admin"])
            .with_credential(CredentialDescriptor::new(CredentialKind::SignedKey));
        let jwt = principal("u-1", &["Admin"])
            .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken).with_id("t"));
        for who in [plain, unrestricted, jwt, Principal::system("svc", "tasks")] {
            assert!(allows(&authorizer, &who, request()).await, "{who}");
            assert!(
                allows(&authorizer, &who, AccessRequest::new("GET", route("/x"))).await,
                "{who}"
            );
        }
    }

    #[tokio::test]
    async fn a_service_with_a_schema_works_with_scoped_credentials() {
        // The schema declares `Scope` as a parent, and nothing about `context.credential`.
        let schema = format!("{SCHEMA}\nentity Scope;\n").replace(
            "entity Resource in [Adapter];",
            "entity Resource in [Adapter, Scope];",
        );
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Admin", action == Action::"GET", resource in Adapter::"urn:shop");"#,
        )
        .unwrap()
        .with_schema(&schema)
        .unwrap()
        .with_entities(
            r#"[{ "uid": { "type": "Resource", "id": "urn:shop:orders" }, "attrs": {},
                  "parents": [{ "type": "Adapter", "id": "urn:shop" }, { "type": "Scope", "id": "orders" }] }]"#,
        )
        .unwrap();
        let get =
            || AccessRequest::new("GET", route("/api/orders")).with_context("path", "/api/orders");
        assert!(allows(&authorizer, &principal("u-1", &["Admin"]), get()).await);
        assert!(allows(&authorizer, &scoped("u-1", Some(&["orders"]), None), get()).await);
        assert!(!allows(&authorizer, &scoped("u-1", Some(&["billing"]), None), get()).await);
        assert!(allows(&authorizer, &scoped("u-1", None, Some(&["GET"])), get()).await);
        assert!(!allows(&authorizer, &scoped("u-1", None, Some(&["DELETE"])), get()).await);
    }

    #[tokio::test]
    async fn scopes_follow_the_namespace() {
        let authorizer = CedarAuthorizer::new(r#"permit (principal, action, resource);"#)
            .unwrap()
            .in_namespace("Shop");
        let key = scoped("u-1", Some(&["p-1"]), Some(&["archive"]));
        assert!(
            allows(
                &authorizer,
                &key,
                AccessRequest::new("archive", note_in(1, "p-1"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &key,
                AccessRequest::new("archive", note_in(1, "p-2"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_forbid_that_fails_to_evaluate_denies() {
        // `resource.locked` does not exist on a route, so this forbid errors. Cedar would
        // skip it and let the permit through.
        let authorizer = CedarAuthorizer::new(
            r#"
            permit (principal, action, resource);
            forbid (principal, action, resource) when { resource.locked };
            "#,
        )
        .unwrap();
        assert!(
            !allows(
                &authorizer,
                &principal("u-1", &[]),
                AccessRequest::new("GET", route("/x"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn domain_rules_read_resource_attributes_and_claims() {
        let authorizer = CedarAuthorizer::new(
            r#"
            permit (principal, action == Action::"archive", resource is Note)
              when { resource.owner == principal.id };
            permit (principal, action == Action::"audit", resource is Note)
              when { principal has tenant && resource.tenant == principal.tenant };
            "#,
        )
        .unwrap();
        let alice = Principal::builder("alice")
            .with_attribute("tenant", "acme")
            .build();
        let note = |owner: &str| {
            Resource::new("Note", 1)
                .with_attribute("owner", owner)
                .with_attribute("tenant", "acme")
        };

        assert!(
            allows(
                &authorizer,
                &alice,
                AccessRequest::new("archive", note("alice"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &alice,
                AccessRequest::new("archive", note("bob"))
            )
            .await
        );
        assert!(
            allows(
                &authorizer,
                &alice,
                AccessRequest::new("audit", note("bob"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn the_context_is_visible_to_policies() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal, action, resource) when { context.path == "/api/orders/7" };"#,
        )
        .unwrap();
        let anyone = principal("u-1", &[]);
        let request = |path: &str| {
            AccessRequest::new("GET", route("/api/orders/{id}")).with_context("path", path)
        };

        assert!(allows(&authorizer, &anyone, request("/api/orders/7")).await);
        assert!(!allows(&authorizer, &anyone, request("/api/orders/8")).await);
    }

    #[tokio::test]
    async fn static_entities_supply_a_role_hierarchy() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Role::"Dispatch", action, resource);"#,
        )
        .unwrap()
        .with_entities(
            r#"[{ "uid": { "type": "Role", "id": "Support" }, "attrs": {}, "parents": [{ "type": "Role", "id": "Dispatch" }] }]"#,
        )
        .unwrap();

        assert!(
            allows(
                &authorizer,
                &principal("u-1", &["Support"]),
                AccessRequest::new("GET", route("/x"))
            )
            .await
        );
        assert!(
            !allows(
                &authorizer,
                &principal("u-2", &["Customer"]),
                AccessRequest::new("GET", route("/x"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_schema_catches_typos_at_startup() {
        let err = CedarAuthorizer::new(r#"permit (principal in Rol::"Admin", action, resource);"#)
            .unwrap()
            .with_schema(SCHEMA)
            .unwrap_err();
        assert!(matches!(err, PolicyError::Validation(_)), "{err}");

        let err = CedarAuthorizer::new(
            r#"permit (principal, action == Action::"archive", resource is Note) when { resource.ownr == principal.id };"#,
        )
        .unwrap()
        .with_schema(SCHEMA)
        .unwrap_err();
        assert!(matches!(err, PolicyError::Validation(_)), "{err}");
    }

    #[tokio::test]
    async fn with_a_schema_only_declared_claims_reach_the_principal() {
        let authorizer = CedarAuthorizer::new(
            r#"
            permit (principal, action == Action::"GET", resource)
              when { principal has tenant && principal.tenant == "acme" };
            "#,
        )
        .unwrap()
        .with_schema(SCHEMA)
        .unwrap();

        // `email` is not declared on `User`; without the filter the entity would fail
        // schema conformance and every request would be denied.
        let alice = Principal::builder("alice")
            .with_attribute("tenant", "acme")
            .with_attribute("email", "alice@example.com")
            .build();
        let request = AccessRequest::new("GET", route("/api/orders/{id}"))
            .with_context("path", "/api/orders/1");
        assert!(allows(&authorizer, &alice, request.clone()).await);

        let bob = Principal::builder("bob")
            .with_attribute("tenant", "other")
            .build();
        assert!(!allows(&authorizer, &bob, request).await);
    }

    /// The service's schema once jenny generates `User`: everything else in [`SCHEMA`].
    const SCHEMA_WITHOUT_USER: &str = r#"
        entity Role in [Role];
        entity Team;
        entity Adapter;
        entity Resource in [Adapter];
        entity Route in [Resource];
        entity Note { owner: String };
        type Http = { path: String };
        action "GET", "DELETE" appliesTo { principal: [User], resource: [Route], context: Http };
        action archive appliesTo { principal: [User], resource: [Note] };
    "#;

    /// The same, with the actions open to certificate principals too.
    const SCHEMA_WITHOUT_USER_FOR_CERTIFICATES: &str = r#"
        entity Role in [Role];
        entity Team;
        entity Adapter;
        entity Resource in [Adapter];
        entity Route in [Resource];
        entity Note { owner: String };
        type Http = { path: String };
        action "GET", "DELETE" appliesTo {
            principal: [User, Certificate], resource: [Route], context: Http
        };
        action archive appliesTo { principal: [User, Certificate], resource: [Note] };
    "#;

    fn identity() -> IdentitySchema {
        serde_json::from_value(json!({
            "roles": { "type": { "set": "string" }, "from": [{ "claim": "roles" }] },
            "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
            "team": { "type": { "entity": "Team" }, "from": [{ "claim": "team" }] },
            "teams": { "type": { "set": { "entity": "Team" } }, "from": [{ "claim": "teams" }] },
            "office": {
                "type": { "record": { "lead": { "entity": "Team" }, "floor": "long" } },
                "from": [{ "claim": "office" }],
            },
            "salary": { "type": "long", "from": [{ "claim": "salary" }], "cedar": false },
            "display_name": { "type": "string", "user_editable": true },
        }))
        .unwrap()
    }

    /// A principal as `IdentityAuthenticator` would return it, plus a claimed value.
    fn identified() -> Principal {
        let raw = Principal::builder("alice")
            .with_attribute("roles", ["Dispatch"])
            .with_attribute("email", "alice@example.com")
            .with_attribute("email_verified", true)
            .with_attribute("team", "ops")
            .with_attribute("teams", ["ops", "dev"])
            .with_attribute(
                "office",
                json!({ "lead": "ops", "floor": 3, "room": "secret" }),
            )
            .with_attribute("salary", 100)
            .with_attribute("tenant", "acme")
            .build();
        let resolved = identity().resolve(raw);
        let mut builder = Principal::builder(resolved.id())
            .with_claimed("display_name", "Alice")
            // Not user_editable, so never shown to Cedar as claimed.
            .with_claimed("email", "forged@example.com");
        for (name, value) in resolved.attributes() {
            builder = builder.with_attribute(name.clone(), value.clone());
        }
        // Not declared at all: never shown to Cedar either.
        builder.with_attribute("tenant", "acme").build()
    }

    const IDENTITY_POLICIES: &str = r#"
        @id("email") permit (principal, action == Action::"GET", resource)
          when { principal has email && principal.email == "alice@example.com" };
        @id("team") permit (principal, action == Action::"DELETE", resource)
          when { principal has team && principal.team == Team::"ops"
                 && principal has teams && principal.teams.contains(Team::"dev")
                 && principal has office && principal.office has lead
                 && principal.office.lead == Team::"ops"
                 && principal.office has floor && principal.office.floor == 3 };
        @id("claimed") permit (principal, action == Action::"archive", resource)
          when { principal has claimed && principal.claimed has display_name
                 && principal.claimed.display_name == "Alice" };
    "#;

    async fn identity_decisions(authorizer: &CedarAuthorizer, who: &Principal) -> [bool; 3] {
        let get = AccessRequest::new("GET", route("/api/orders/{id}"))
            .with_context("path", "/api/orders/1");
        let delete = AccessRequest::new("DELETE", route("/api/orders/{id}"))
            .with_context("path", "/api/orders/1");
        let archive = AccessRequest::new(
            "archive",
            Resource::new("Note", 1).with_attribute("owner", "x"),
        );
        [
            allows(authorizer, who, get).await,
            allows(authorizer, who, delete).await,
            allows(authorizer, who, archive).await,
        ]
    }

    #[tokio::test]
    async fn identity_attributes_reach_cedar_with_their_types_with_and_without_a_schema() {
        let without = CedarAuthorizer::new(IDENTITY_POLICIES)
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap();
        let with = CedarAuthorizer::new(IDENTITY_POLICIES)
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(SCHEMA_WITHOUT_USER)
            .unwrap();
        let namespaced_policies = IDENTITY_POLICIES
            .replace("Team::", "Shop::Team::")
            .replace("Action::", "Shop::Action::");
        let namespaced = CedarAuthorizer::new(&namespaced_policies)
            .unwrap()
            .in_namespace("Shop")
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(&format!("namespace Shop {{ {SCHEMA_WITHOUT_USER} }}"))
            .unwrap();
        let alice = identified();
        for authorizer in [&without, &with, &namespaced] {
            assert_eq!(
                identity_decisions(authorizer, &alice).await,
                [true, true, true]
            );
            // Nothing declared, nothing granted.
            let nobody = Principal::builder("bob").build();
            assert_eq!(
                identity_decisions(authorizer, &nobody).await,
                [false, false, false]
            );
        }
        // An email that was not verified never became an attribute.
        let unverified = identity().resolve(
            Principal::builder("carol")
                .with_attribute("email", "alice@example.com")
                .with_attribute("email_verified", false)
                .build(),
        );
        assert!(!identity_decisions(&with, &unverified).await[0]);
    }

    #[tokio::test]
    async fn without_a_service_schema_only_declared_attributes_id_and_claimed_reach_cedar() {
        let authorizer = CedarAuthorizer::new(
            r#"
            @id("tenant") permit (principal, action == Action::"GET", resource)
              when { principal has tenant };
            @id("salary") permit (principal, action == Action::"DELETE", resource)
              when { principal has salary };
            @id("forged") permit (principal, action == Action::"archive", resource)
              when { principal has claimed && principal.claimed has email };
            @id("id") permit (principal, action == Action::"PUT", resource)
              when { principal.id == "alice" && principal in Role::"Dispatch"
                     && principal has roles && principal.roles.contains("Dispatch") };
            "#,
        )
        .unwrap()
        .with_identity_schema(&identity())
        .unwrap();
        let alice = identified();
        assert_eq!(
            identity_decisions(&authorizer, &alice).await,
            [false, false, false]
        );
        let put = AccessRequest::new("PUT", route("/api/orders/{id}"));
        assert!(allows(&authorizer, &alice, put).await);

        // System principals are not resolved: they keep what they carry.
        let system = Principal::system("svc", "tasks");
        let get = AccessRequest::new("GET", route("/api/orders/{id}"));
        let tenant_system = CedarAuthorizer::new(
            r#"permit (principal is System, action, resource) when { principal.id == "svc/tasks" };"#,
        )
        .unwrap()
        .with_identity_schema(&identity())
        .unwrap();
        assert!(allows(&tenant_system, &system, get).await);
    }

    #[test]
    fn a_policy_reads_a_user_editable_attribute_only_as_claimed() {
        let validate = |policy: &str| {
            CedarAuthorizer::new(policy)
                .unwrap()
                .with_identity_schema(&identity())
                .unwrap()
                .with_schema(SCHEMA_WITHOUT_USER)
        };
        validate(
            r#"permit (principal, action == Action::"GET", resource)
               when { principal has claimed && principal.claimed has display_name
                      && principal.claimed.display_name == "Alice" };"#,
        )
        .unwrap();
        let error = validate(
            r#"permit (principal, action == Action::"GET", resource)
               when { principal.display_name == "Alice" };"#,
        )
        .unwrap_err();
        assert!(matches!(error, PolicyError::Validation(_)), "{error}");
        // And one that Cedar may not see is not there at all.
        let error = validate(
            r#"permit (principal, action == Action::"GET", resource)
               when { principal.salary > 0 };"#,
        )
        .unwrap_err();
        assert!(matches!(error, PolicyError::Validation(_)), "{error}");
    }

    #[tokio::test]
    async fn identity_attributes_reach_cedar_for_a_certificate_principal_without_claimed() {
        let without = CedarAuthorizer::new(IDENTITY_POLICIES)
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap();
        let with = CedarAuthorizer::new(IDENTITY_POLICIES)
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(SCHEMA_WITHOUT_USER_FOR_CERTIFICATES)
            .unwrap();
        let alice = as_machine(&identified());
        for authorizer in [&without, &with] {
            // Typed attributes as a user's, but no claimed values.
            assert_eq!(
                identity_decisions(authorizer, &alice).await,
                [true, true, false]
            );
        }

        // The generated types keep the two apart.
        let only_users = CedarAuthorizer::new(
            r#"permit (principal is User, action == Action::"GET", resource);"#,
        )
        .unwrap()
        .with_identity_schema(&identity())
        .unwrap()
        .with_schema(SCHEMA_WITHOUT_USER_FOR_CERTIFICATES)
        .unwrap();
        let get = || {
            AccessRequest::new("GET", route("/api/orders/{id}"))
                .with_context("path", "/api/orders/1")
        };
        assert!(allows(&only_users, &identified(), get()).await);
        assert!(!allows(&only_users, &alice, get()).await);
        // A user's certificate is that user, claimed values and all.
        let users_certificate =
            identified().with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert!(allows(&only_users, &users_certificate, get()).await);
        assert_eq!(
            identity_decisions(&without, &users_certificate).await,
            identity_decisions(&without, &identified()).await
        );

        // A certificate's `claimed` is not declared, so a policy reading it fails validation.
        let error = CedarAuthorizer::new(
            r#"permit (principal is Certificate, action == Action::"GET", resource)
                 when { principal.claimed has display_name };"#,
        )
        .unwrap()
        .with_identity_schema(&identity())
        .unwrap()
        .with_schema(SCHEMA_WITHOUT_USER_FOR_CERTIFICATES)
        .unwrap_err();
        assert!(matches!(error, PolicyError::Validation(_)), "{error}");
    }

    #[test]
    fn a_service_schema_that_declares_certificate_is_refused_with_an_identity_schema() {
        let error = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(&format!(
                "{SCHEMA_WITHOUT_USER} entity Certificate in [Role];"
            ))
            .unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, PolicyError::Schema(_)), "{message}");
        assert!(message.contains("declares `Certificate`"), "{message}");
    }

    #[test]
    fn a_service_schema_that_declares_user_is_refused() {
        let error = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(&format!("{SCHEMA_WITHOUT_USER} entity User in [Role];"))
            .unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, PolicyError::Schema(_)), "{message}");
        assert!(message.contains("declares `User`"), "{message}");
        assert!(
            message.contains("security.identity.attributes"),
            "{message}"
        );

        let error = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .in_namespace("Shop")
            .with_identity_schema(&identity())
            .unwrap()
            .with_schema(&format!(
                "namespace Shop {{ {SCHEMA_WITHOUT_USER} entity User in [Role]; }}"
            ))
            .unwrap_err();
        assert!(
            error.to_string().contains("declares `Shop::User`"),
            "{error}"
        );

        // And the identity schema comes first.
        let error = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .with_schema(SCHEMA)
            .unwrap()
            .with_identity_schema(&identity())
            .unwrap_err();
        assert!(error.to_string().contains("before with_schema"), "{error}");
    }

    #[test]
    fn the_generated_types_validate_the_example_policies() {
        let schema = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/http.cedarschema"
        ))
        .unwrap();
        // The schema the docs ship, with its hand-written `User` and `Certificate` taken
        // out.
        let cut = |schema: &str, declaration: &str| {
            let start = schema.find(declaration).unwrap();
            let end = start + schema[start..].find("};").unwrap() + 2;
            (
                format!("{}{}", &schema[..start], &schema[end..]),
                start,
                end,
            )
        };
        let (without_user, start, end) = cut(&schema, "entity User in [Role] {");
        let (without_user, _, _) = cut(&without_user, "entity Certificate in [Role] {");
        let identity: IdentitySchema = serde_json::from_value(json!({
            "roles": { "type": { "set": "string" }, "from": [{ "claim": "roles" }] },
            "email": { "type": "string", "from": [{ "claim": "email", "if": "email_verified" }] },
            "display_name": { "type": "string", "user_editable": true },
        }))
        .unwrap();
        // The generated type has the hand-written one's shape.
        assert!(schema[start..end].contains("id: String"));
        assert!(schema[start..end].contains("email?: String"));
        assert!(identity.cedar_schema(None).contains(r#""email"?: String"#));

        CedarAuthorizer::from_path(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/shop.cedar"
        ))
        .unwrap()
        .with_identity_schema(&identity)
        .unwrap()
        .with_schema(&without_user)
        .unwrap();
    }

    #[tokio::test]
    async fn with_a_schema_a_request_that_does_not_conform_is_denied() {
        let authorizer = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .with_schema(SCHEMA)
            .unwrap();
        let anyone = principal("u-1", &[]);

        // The schema requires `context.path` for HTTP actions...
        assert!(!allows(&authorizer, &anyone, AccessRequest::new("GET", route("/x"))).await);
        // ...does not know this action...
        assert!(
            !allows(
                &authorizer,
                &anyone,
                AccessRequest::new("PURGE", route("/x")).with_context("path", "/x")
            )
            .await
        );
        // ...and requires a note's owner.
        assert!(
            !allows(
                &authorizer,
                &anyone,
                AccessRequest::new("archive", Resource::new("Note", 1))
            )
            .await
        );
        assert!(
            allows(
                &authorizer,
                &anyone,
                AccessRequest::new(
                    "archive",
                    Resource::new("Note", 1).with_attribute("owner", "u-1")
                )
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_namespace_qualifies_every_jenny_type() {
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal in Shop::Role::"Reader", action == Shop::Action::"GET", resource is Shop::Route);"#,
        )
        .unwrap()
        .in_namespace("Shop");
        assert!(
            allows(
                &authorizer,
                &principal("u-1", &["Reader"]),
                AccessRequest::new("GET", Resource::new("Route", "/x"))
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_schema_fragment_is_merged_inside_the_namespace() {
        let schema = r#"
            namespace Shop {
                entity Role;
                entity User in [Role];
                entity Adapter;
                entity Resource in [Adapter];
            }
        "#;
        let fragment = "entity GrpcService in [Resource];\n\
            action \"/a.v1.B/C\" appliesTo { principal: [User], resource: [GrpcService], \
            context: { path: String } };";
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal, action == Shop::Action::"/a.v1.B/C", resource is Shop::GrpcService);"#,
        )
        .unwrap()
        .in_namespace("Shop")
        .with_schema_fragment(fragment)
        .unwrap()
        .with_schema(schema)
        .unwrap();
        let request = AccessRequest::new(
            "/a.v1.B/C",
            Resource::new("GrpcService", "a.v1.B").within(
                Resource::new("Resource", "urn:a:b").within(Resource::new("Adapter", "urn:a")),
            ),
        )
        .with_context("path", "/a.v1.B/C");
        assert!(allows(&authorizer, &principal("u-1", &[]), request).await);
        // Once a schema is loaded, a fragment comes too late.
        assert!(authorizer.add_schema_fragment(fragment).is_err());
    }

    #[test]
    fn policies_are_named_by_their_id_annotation_or_their_position() {
        let authorizer = CedarAuthorizer::new(
            r#"
            @id("admins")
            permit (principal in Role::"Admin", action, resource);
            permit (principal, action == Action::"GET", resource);
            "#,
        )
        .unwrap();
        let ids: Vec<String> = authorizer
            .policies()
            .policies()
            .map(|p| p.id().to_string())
            .collect();
        assert_eq!(ids, ["admins", "policies#1"]);
    }

    #[test]
    fn malformed_policies_are_rejected() {
        assert!(matches!(
            CedarAuthorizer::new("permit (principal, action").unwrap_err(),
            PolicyError::Policies { .. }
        ));
        assert!(matches!(
            CedarAuthorizer::new("permit (principal == ?principal, action").unwrap_err(),
            PolicyError::Policies { .. }
        ));
    }

    const TEMPLATES: &str = r#"
        @id("readers")
        permit (principal == ?principal, action == Action::"GET", resource in ?resource);
        permit (principal in ?principal, action == Action::"DELETE", resource);
        @id("staff")
        permit (principal in Role::"Staff", action == Action::"GET", resource);
    "#;

    #[tokio::test]
    async fn templates_load_are_listed_and_grant_nothing_unlinked() {
        let authorizer = CedarAuthorizer::new(TEMPLATES).unwrap();
        assert_eq!(authorizer.template_ids(), ["readers", "policies#template1"]);
        // `policies()` keeps returning the static policies only.
        let ids: Vec<String> = authorizer
            .policies()
            .policies()
            .map(|p| p.id().to_string())
            .collect();
        assert_eq!(ids, ["staff"]);

        // Nothing is linked, so only the static policy grants.
        let anyone = principal("u-1", &[]);
        for action in ["GET", "DELETE"] {
            assert!(
                !allows(
                    &authorizer,
                    &anyone,
                    AccessRequest::new(action, route("/x"))
                )
                .await,
                "{action}"
            );
        }
        let staff = principal("u-2", &["Staff"]);
        assert!(allows(&authorizer, &staff, AccessRequest::new("GET", route("/x"))).await);
    }

    #[test]
    fn templates_are_validated_against_the_schema() {
        let templates = r#"
            @id("readers")
            permit (principal == ?principal, action == Action::"GET", resource in ?resource);
        "#;
        let authorizer = CedarAuthorizer::new(templates)
            .unwrap()
            .with_schema(SCHEMA)
            .unwrap();
        assert_eq!(authorizer.template_ids(), ["readers"]);

        let typo = r#"
            @id("readers")
            permit (principal == ?principal, action == Action::"GET", resource in ?resource)
              when { resource.ownr == "x" };
        "#;
        let err = CedarAuthorizer::new(typo)
            .unwrap()
            .with_schema(SCHEMA)
            .unwrap_err();
        assert!(matches!(err, PolicyError::Validation(_)), "{err}");
    }

    #[test]
    fn ids_are_unique_across_files_policies_and_templates() {
        let load = |files: &[(&str, &str)]| {
            parse_documents(
                &files
                    .iter()
                    .map(|(origin, text)| PolicyText::new(*origin, *text))
                    .collect::<Vec<_>>(),
            )
        };
        let policy = r#"@id("x") permit (principal, action, resource);"#;
        let template = r#"@id("x") permit (principal == ?principal, action, resource);"#;

        for files in [
            vec![("a.cedar", policy), ("b.cedar", policy)],
            vec![("a.cedar", template), ("b.cedar", template)],
            vec![("a.cedar", policy), ("b.cedar", template)],
            vec![("a.cedar", template), ("b.cedar", policy)],
            vec![("a.cedar", &format!("{policy}\n{template}"))],
            vec![("a.cedar", &format!("{policy}\n{policy}"))],
        ] {
            let err = load(&files).unwrap_err();
            assert!(err.to_string().contains('x'), "{files:?}: {err}");
        }
        // Positional names include the file, so unnamed policies never collide.
        let unnamed = "permit (principal, action, resource);";
        assert!(load(&[("a.cedar", unnamed), ("b.cedar", unnamed)]).is_ok());
    }

    // --- reloading ---------------------------------------------------------------------

    /// Captures what is logged on this thread, for tests on a current-thread runtime.
    /// Every test that reaches the reload's log callsites runs under one, so that none
    /// caches their interest as disabled for the others (see `profiles`' tests).
    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn install() -> (Self, tracing::subscriber::DefaultGuard) {
            let captured = Self::default();
            let writer = captured.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .finish();
            let guard = tracing::subscriber::set_default(subscriber);
            tracing::callsite::rebuild_interest_cache();
            (captured, guard)
        }

        /// What was logged since the last call.
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

    /// Documents a test can change, as a source.
    #[derive(Clone, Debug)]
    struct Swappable(Arc<std::sync::Mutex<Result<PolicyDocuments, String>>>);

    impl Swappable {
        fn new(documents: PolicyDocuments) -> Self {
            Self(Arc::new(std::sync::Mutex::new(Ok(documents))))
        }
        fn set(&self, documents: PolicyDocuments) {
            *self.0.lock().unwrap() = Ok(documents);
        }
        fn fail(&self, reason: &str) {
            *self.0.lock().unwrap() = Err(reason.to_string());
        }
    }

    #[async_trait]
    impl PolicySource for Swappable {
        async fn load(&self) -> Result<PolicyDocuments, PolicyError> {
            self.0
                .lock()
                .unwrap()
                .clone()
                .map_err(|detail| PolicyError::Policies {
                    origin: "test".to_string(),
                    detail,
                })
        }
    }

    fn one(text: &str) -> PolicyDocuments {
        PolicyDocuments::new([PolicyText::new("p.cedar", text)])
    }

    const GRANT_GET: &str =
        r#"@id("get") permit (principal, action == Action::"GET", resource is Route);"#;
    const GRANT_DELETE: &str =
        r#"@id("delete") permit (principal, action == Action::"DELETE", resource is Route);"#;

    async fn decisions(authorizer: &CedarAuthorizer) -> [bool; 2] {
        let who = principal("u-1", &[]);
        [
            allows(authorizer, &who, AccessRequest::new("GET", route("/x"))).await,
            allows(authorizer, &who, AccessRequest::new("DELETE", route("/x"))).await,
        ]
    }

    #[tokio::test]
    async fn a_policy_file_changed_on_disk_changes_a_decision_without_a_restart() {
        let (log, _guard) = Captured::install();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p.cedar");
        std::fs::write(&file, GRANT_GET).unwrap();
        let authorizer = CedarAuthorizer::from_source(PolicyFiles::new([dir.path()]));
        assert!(!authorizer.is_loaded());

        let Refresh::Applied { digest } = authorizer.refresh().await.unwrap() else {
            panic!("the first refresh applies");
        };
        assert!(authorizer.is_loaded());
        assert_eq!(authorizer.digest().as_deref(), Some(digest.as_str()));
        let logged = log.take();
        assert!(
            logged.contains("INFO") && logged.contains(&digest),
            "{logged}"
        );
        assert_eq!(decisions(&authorizer).await, [true, false]);

        // Unchanged content is not applied again.
        assert_eq!(authorizer.refresh().await.unwrap(), Refresh::Unchanged);
        assert!(!log.take().contains("loaded"));

        std::fs::write(&file, GRANT_DELETE).unwrap();
        assert!(matches!(
            authorizer.refresh().await.unwrap(),
            Refresh::Applied { .. }
        ));
        assert_eq!(decisions(&authorizer).await, [false, true]);
    }

    #[tokio::test]
    async fn before_its_first_load_a_sourced_authorizer_is_unavailable_then_decides() {
        let (_log, _guard) = Captured::install();
        let authorizer = CedarAuthorizer::from_source(Swappable::new(one(GRANT_GET)));
        let who = principal("u-1", &[]);
        let get = AccessRequest::new("GET", route("/x"));
        let delete = AccessRequest::new("DELETE", route("/x"));

        let error = authorizer.authorize(&who, &get).await.unwrap_err();
        assert!(error.is_unavailable(), "{error:?}");
        assert_eq!(error.retry_after(), Some(DEFAULT_RELOAD_INTERVAL));
        assert!(error.reason().contains("no policies"), "{error}");

        // Watching says how often it looks; a stop that is ready ends it at once.
        authorizer.watch(Duration::from_secs(3), async {}).await;
        let error = authorizer.authorize(&who, &delete).await.unwrap_err();
        assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));

        authorizer.refresh().await.unwrap();
        assert!(authorizer.authorize(&who, &get).await.is_ok());
        let error = authorizer.authorize(&who, &delete).await.unwrap_err();
        assert!(matches!(error, AuthorizationError::Denied(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_set_that_does_not_load_keeps_the_previous_decisions_and_is_logged_once() {
        let (log, _guard) = Captured::install();
        let source = Swappable::new(one(GRANT_GET));
        let authorizer = CedarAuthorizer::from_source(source.clone());
        authorizer.refresh().await.unwrap();
        let digest = authorizer.digest();
        log.take();

        let broken = [
            ("parse error", one("permit (principal, action")),
            (
                "schema violation",
                one(r#"permit (principal in Rol::"Admin", action, resource);"#).with_schema(SCHEMA),
            ),
            (
                "duplicate id",
                PolicyDocuments::new([
                    PolicyText::new("a.cedar", GRANT_GET),
                    PolicyText::new("b.cedar", GRANT_GET),
                ]),
            ),
            ("invalid entities", one(GRANT_GET).with_entities("{")),
        ];
        for (what, documents) in broken {
            source.set(documents);
            assert!(authorizer.refresh().await.is_err(), "{what}");
            assert_eq!(decisions(&authorizer).await, [true, false], "{what}");
            assert_eq!(authorizer.digest(), digest, "{what}");
            let logged = log.take();
            assert!(
                logged.contains("ERROR") && logged.contains("keeping the policies in force"),
                "{what}: {logged}"
            );

            // The same failure again is not logged at `error` again.
            assert!(authorizer.refresh().await.is_err(), "{what}");
            let logged = log.take();
            assert!(!logged.contains("ERROR"), "{what}: {logged}");
        }

        source.fail("the source is down");
        assert!(authorizer.refresh().await.is_err());
        assert_eq!(decisions(&authorizer).await, [true, false]);
        assert!(log.take().contains("the source is down"));

        // Fixed, it applies.
        source.set(one(GRANT_DELETE));
        assert!(matches!(
            authorizer.refresh().await.unwrap(),
            Refresh::Applied { .. }
        ));
        assert_eq!(decisions(&authorizer).await, [false, true]);
    }

    #[tokio::test]
    async fn a_source_that_never_loaded_allows_nothing() {
        let (log, _guard) = Captured::install();
        let source = Swappable::new(one("permit (principal, action"));
        let authorizer = CedarAuthorizer::from_source(source.clone());
        assert!(authorizer.refresh().await.is_err());
        assert!(!authorizer.is_loaded());
        assert!(
            log.take()
                .contains("no policies are in force, every request is refused as unavailable")
        );
        assert_eq!(decisions(&authorizer).await, [false, false]);
        assert!(log.take().contains("no policies have been loaded"));

        source.set(one(GRANT_GET));
        authorizer.refresh().await.unwrap();
        assert_eq!(decisions(&authorizer).await, [true, false]);
    }

    #[tokio::test]
    async fn a_source_supplies_schema_and_entities_and_keeps_the_builder_settings() {
        let (_log, _guard) = Captured::install();
        let schema = r#"namespace Shop {
            entity Role in [Role];
            entity User in [Role] { id: String };
            entity Adapter;
            entity Resource in [Adapter];
            entity Route in [Resource];
            type Http = { path: String };
            action "GET" appliesTo { principal: [User], resource: [Route], context: Http };
        }"#;
        let entities = r#"[{ "uid": { "type": "Shop::Role", "id": "Support" }, "attrs": {},
            "parents": [{ "type": "Shop::Role", "id": "Dispatch" }] }]"#;
        let source = Swappable::new(
            one(r#"permit (principal in Shop::Role::"Dispatch", action == Shop::Action::"GET", resource);"#)
                .with_schema(schema)
                .with_entities(entities),
        );
        let authorizer = CedarAuthorizer::from_source(source.clone()).in_namespace("Shop");
        authorizer.refresh().await.unwrap();

        let request = || AccessRequest::new("GET", route("/x")).with_context("path", "/x");
        assert!(allows(&authorizer, &principal("u-1", &["Support"]), request()).await);
        assert!(!allows(&authorizer, &principal("u-2", &["Customer"]), request()).await);

        // A source's schema and entities are its own; the builders refuse them.
        let sourced = || CedarAuthorizer::from_source(source.clone());
        assert!(matches!(
            sourced().with_schema(schema).unwrap_err(),
            PolicyError::Schema(_)
        ));
        assert!(matches!(
            sourced().with_entities(entities).unwrap_err(),
            PolicyError::Entities(_)
        ));
    }

    /// A policy and the static entities it relies on, changed together: the old set
    /// grants through `Role::"X"`, the new one through `Role::"Y"`, and the principal's
    /// role `A` is in whichever the entities of the same set say. Either whole set
    /// allows; a mix of one set's policy with the other's entities denies, so a single
    /// denial would show a half-applied swap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_authorization_during_a_swap_sees_the_old_or_the_new_set_never_a_mix() {
        let set = |role: &str| {
            PolicyDocuments::new([PolicyText::new(
                "a.cedar",
                format!(r#"@id("grant") permit (principal in Role::"{role}", action, resource);"#),
            )])
            .with_entities(format!(
                r#"[{{ "uid": {{ "type": "Role", "id": "A" }}, "attrs": {{}},
                     "parents": [{{ "type": "Role", "id": "{role}" }}] }}]"#
            ))
        };
        let (old, new) = (set("X"), set("Y"));
        let source = Swappable::new(old.clone());
        let authorizer = Arc::new(CedarAuthorizer::from_source(source.clone()));
        authorizer.refresh().await.unwrap();

        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // The readers run until the swapper has swapped often enough, not for a fixed
        // count: on a loaded machine a fixed count can end before the swapper ran at all.
        const SWAPS: usize = 20;
        let stop = Arc::new(AtomicBool::new(false));
        let swaps = Arc::new(AtomicUsize::new(0));
        let swapper = {
            let (authorizer, stop, swaps) = (authorizer.clone(), stop.clone(), swaps.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    source.set(if swaps.load(Ordering::Relaxed) % 2 == 0 {
                        new.clone()
                    } else {
                        old.clone()
                    });
                    authorizer.refresh().await.unwrap();
                    swaps.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let (authorizer, swaps) = (authorizer.clone(), swaps.clone());
                tokio::spawn(async move {
                    let who = principal("u-1", &["A"]);
                    let mut reads = 0;
                    while reads < 300 || swaps.load(Ordering::Relaxed) < SWAPS {
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "the set was swapped {} times in 60 s",
                            swaps.load(Ordering::Relaxed)
                        );
                        let request = AccessRequest::new("GET", route("/x"));
                        assert!(allows(&authorizer, &who, request).await, "saw a mixed set");
                        reads += 1;
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.await.unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        swapper.await.unwrap();
        assert!(swaps.load(Ordering::Relaxed) >= SWAPS);
    }

    #[tokio::test(start_paused = true)]
    async fn watching_applies_settled_changes_and_stops_when_asked() {
        let (log, _guard) = Captured::install();
        let source = Swappable::new(one(GRANT_GET));
        let authorizer = Arc::new(CedarAuthorizer::from_source(source.clone()));
        authorizer.refresh().await.unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let interval = Duration::from_secs(4);
        let watching = {
            let authorizer = authorizer.clone();
            tokio::spawn(async move {
                authorizer
                    .watch(interval, async {
                        let _ = stopped.await;
                    })
                    .await;
            })
        };

        source.set(one(GRANT_DELETE));
        // Seen on the first look, applied once a second look a moment later agrees.
        tokio::time::sleep(interval + Duration::from_millis(500)).await;
        assert_eq!(decisions(&authorizer).await, [true, false]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(decisions(&authorizer).await, [false, true]);

        // A broken set keeps the last good one, and is logged.
        source.set(one("permit (principal, action"));
        tokio::time::sleep(interval * 2).await;
        assert_eq!(decisions(&authorizer).await, [false, true]);
        assert!(log.take().contains("ERROR"));

        // Put back as it was: nothing to apply, but the failure is over, so the same
        // breakage again is an error again.
        source.set(one(GRANT_DELETE));
        tokio::time::sleep(interval * 2).await;
        assert!(log.take().contains("load again"));
        source.set(one("permit (principal, action"));
        tokio::time::sleep(interval * 2).await;
        assert_eq!(decisions(&authorizer).await, [false, true]);
        assert!(log.take().contains("ERROR"));

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), watching)
            .await
            .expect("the watch stops when asked")
            .unwrap();
        source.set(one(GRANT_GET));
        tokio::time::sleep(interval * 3).await;
        assert_eq!(
            decisions(&authorizer).await,
            [false, true],
            "nothing reloads after the watch stopped"
        );
    }

    #[tokio::test]
    async fn a_static_authorizer_never_reloads() {
        let authorizer = CedarAuthorizer::new(GRANT_GET).unwrap();
        assert!(authorizer.is_loaded());
        assert_eq!(authorizer.digest(), None);
        assert_eq!(authorizer.refresh().await.unwrap(), Refresh::Unchanged);
        // Returns at once rather than waiting for a stop that never comes.
        authorizer
            .watch(Duration::from_millis(1), std::future::pending())
            .await;
        assert_eq!(decisions(&authorizer).await, [true, false]);
    }

    #[test]
    fn a_policy_directory_is_loaded_in_file_name_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("b.cedar"),
            "permit (principal, action, resource);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("a.cedar"),
            "forbid (principal, action, resource);",
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a policy").unwrap();

        let authorizer = CedarAuthorizer::from_path(dir.path()).unwrap();
        let ids: Vec<String> = authorizer
            .policies()
            .policies()
            .map(|p| p.id().to_string())
            .collect();
        assert_eq!(ids, ["a.cedar#0", "b.cedar#0"]);
    }

    #[test]
    fn declared_attributes_follow_common_types() {
        // Only the JSON form can give an entity a named type as its shape.
        let fragment = cedar::SchemaFragment::from_json_str(
            r#"{ "": {
                "commonTypes": { "Claims": { "type": "Record", "attributes": {
                    "tenant": { "type": "String" },
                    "email": { "type": "String", "required": false }
                } } },
                "entityTypes": {
                    "User": { "shape": { "type": "Claims" } },
                    "Plain": { "shape": { "type": "Record", "attributes": { "a": { "type": "Long" } } } }
                },
                "actions": {}
            } }"#,
        )
        .unwrap();
        let json: Value = serde_json::from_str(&fragment.to_json_string().unwrap()).unwrap();
        assert_eq!(
            declared_attributes(&json, "", "User"),
            HashSet::from(["tenant".to_string(), "email".to_string()])
        );
        assert_eq!(
            declared_attributes(&json, "", "Plain"),
            HashSet::from(["a".to_string()])
        );
        assert!(declared_attributes(&json, "", "Missing").is_empty());

        let (fragment, _) = cedar::SchemaFragment::from_cedarschema_str(
            "namespace Shop { entity User { tenant: String }; }",
        )
        .unwrap();
        let json: Value = serde_json::from_str(&fragment.to_json_string().unwrap()).unwrap();
        assert_eq!(
            declared_attributes(&json, "Shop", "User"),
            HashSet::from(["tenant".to_string()])
        );
    }

    // --- stored scopes -----------------------------------------------------------------

    use jenny_core::domain::scope::{Membership, Scope, ScopeId};
    use jenny_core::memory::Memory;
    use jenny_core::port::outbound::HealthCheck;
    use jenny_core::port::{Store, StoreScopes};

    fn sid(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    /// `acme` ⊃ `sales` ⊃ `emea`, and `emea` in `partners` too; `u-emea` a member of
    /// `emea`, `my-notes/tasks` of `sales`.
    async fn stored_scopes() -> Arc<StoreScopes> {
        let scopes = Arc::new(StoreScopes::new(
            Memory::<Scope>::new(),
            Memory::<Membership>::new(),
        ));
        for scope in [
            Scope::new(sid("acme")),
            Scope::new(sid("partners")),
            Scope::new(sid("sales")).with_parent(sid("acme")),
            Scope::new(sid("emea"))
                .with_parent(sid("sales"))
                .with_parent(sid("partners")),
        ] {
            Store::<Scope>::insert(scopes.as_ref(), scope)
                .await
                .unwrap();
        }
        for (member, scope) in [
            (Member::user("u-emea"), "emea"),
            (Member::system("my-notes", "tasks"), "sales"),
        ] {
            let mut membership = Membership::new(member);
            membership.join(sid(scope));
            Store::<Membership>::insert(scopes.as_ref(), membership)
                .await
                .unwrap();
        }
        scopes
    }

    /// Members of a scope may read what is in it.
    const SCOPE_POLICIES: &str = r#"
        @id("acme") permit (principal, action == Action::"read", resource)
          when { principal in Scope::"acme" && resource in Scope::"acme" };
        @id("partners") permit (principal, action == Action::"read", resource)
          when { principal in Scope::"partners" && resource in Scope::"partners" };
    "#;

    async fn scoped_authorizer(policies: &str, scopes: Arc<StoreScopes>) -> CedarAuthorizer {
        let authorizer = CedarAuthorizer::new(policies)
            .unwrap()
            .with_scopes(scopes, ScopeSettings::default())
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        authorizer
    }

    async fn reads(authorizer: &CedarAuthorizer, who: &Principal, scope: &str) -> bool {
        allows(
            authorizer,
            who,
            AccessRequest::new("read", note_in(1, scope)),
        )
        .await
    }

    #[tokio::test]
    async fn a_certificate_and_a_user_of_the_same_id_share_no_membership() {
        let scopes = stored_scopes().await;
        let mut membership = Membership::new(Member::certificate("ops"));
        membership.join(sid("partners"));
        Store::<Membership>::insert(scopes.as_ref(), membership)
            .await
            .unwrap();
        let authorizer = scoped_authorizer(SCOPE_POLICIES, scopes).await;

        // The user u-emea's memberships never reach a certificate named u-emea.
        assert!(reads(&authorizer, &principal("u-emea", &[]), "acme").await);
        assert!(!reads(&authorizer, &certificate("u-emea", &[]), "acme").await);
        assert!(!reads(&authorizer, &certificate("u-emea", &[]), "emea").await);
        // The certificate ops's memberships reach it, and never the user ops.
        assert!(reads(&authorizer, &certificate("ops", &[]), "partners").await);
        assert!(!reads(&authorizer, &principal("ops", &[]), "partners").await);
        for kind in [
            CredentialKind::Certificate,
            CredentialKind::JsonWebToken,
            CredentialKind::ApiKey,
            CredentialKind::SignedKey,
            CredentialKind::OpaqueToken,
        ] {
            assert!(
                !reads(&authorizer, &with_credential("ops", kind), "partners").await,
                "{kind}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_follows_stored_scopes_across_levels_and_parents_for_resources_and_principals() {
        let (_log, _guard) = Captured::install();
        let authorizer = scoped_authorizer(SCOPE_POLICIES, stored_scopes().await).await;
        let member = principal("u-emea", &[]);
        let outsider = principal("u-other", &[]);
        // The request names only the note's nearest scope, and none of the principal's.
        assert!(
            reads(&authorizer, &member, "emea").await,
            "emea ⊂ sales ⊂ acme"
        );
        assert!(
            reads(&authorizer, &member, "acme").await,
            "a member of emea is in acme"
        );
        assert!(
            reads(&authorizer, &member, "partners").await,
            "the second parent"
        );
        assert!(!reads(&authorizer, &outsider, "emea").await);
        // Not every scope is above emea.
        let tasks = Principal::system("my-notes", "tasks");
        assert!(reads(&authorizer, &tasks, "sales").await, "a system member");
        assert!(!reads(&authorizer, &tasks, "partners").await);
        // A user whose id is the system principal's has none of its memberships.
        assert!(!reads(&authorizer, &principal("my-notes/tasks", &[]), "sales").await);
        // An unknown scope is only what the request says.
        assert!(!reads(&authorizer, &member, "elsewhere").await);
        let nested = Resource::new("Note", 1).within(
            Resource::new(SCOPE_TYPE, "elsewhere").within(Resource::new(SCOPE_TYPE, "acme")),
        );
        assert!(
            allows(&authorizer, &member, AccessRequest::new("read", nested)).await,
            "the request's parents are kept beside the stored ones"
        );

        // Without stored scopes, the same request sees none of this.
        let plain = CedarAuthorizer::new(SCOPE_POLICIES).unwrap();
        assert!(!reads(&plain, &member, "emea").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn with_a_schema_and_a_namespace_scopes_are_typed_and_qualified() {
        let (_log, _guard) = Captured::install();
        let schema = r#"
            namespace Shop {
                entity Role;
                entity Scope in [Scope];
                entity User in [Role, Scope] { id: String };
                entity System in [Role, Scope] { id: String };
                entity Note in [Scope];
                action read appliesTo { principal: [User, System], resource: [Note] };
            }
        "#;
        let policies = r#"permit (principal, action == Shop::Action::"read", resource)
            when { principal in Shop::Scope::"acme" && resource in Shop::Scope::"acme" };"#;
        let authorizer = CedarAuthorizer::new(policies)
            .unwrap()
            .in_namespace("Shop")
            .with_scopes(stored_scopes().await, ScopeSettings::default())
            .unwrap()
            .with_schema(schema)
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        assert!(reads(&authorizer, &principal("u-emea", &[]), "emea").await);
        assert!(
            reads(
                &authorizer,
                &Principal::system("my-notes", "tasks"),
                "sales"
            )
            .await
        );
        assert!(!reads(&authorizer, &principal("u-other", &[]), "emea").await);

        // A schema that leaves `Scope` out, or does not nest it, or keeps `User` out.
        for (schema, names) in [
            (
                "entity Role; entity User in [Role];",
                "must declare `Scope`",
            ),
            (
                "entity Role; entity Scope; entity User in [Role, Scope];",
                "`Scope` must be declared a member of `Scope`",
            ),
            (
                "entity Role; entity Scope in [Scope]; entity User in [Role];",
                "`User` must be declared a member of `Scope`",
            ),
            (
                "entity Role; entity Scope in [Scope]; entity User in [Role, Scope];
                 entity Certificate in [Role];",
                "`Certificate` must be declared a member of `Scope`",
            ),
        ] {
            let error = CedarAuthorizer::new("permit (principal, action, resource);")
                .unwrap()
                .with_scopes(stored_scopes().await, ScopeSettings::default())
                .unwrap()
                .with_schema(schema)
                .unwrap_err()
                .to_string();
            assert!(error.contains(names), "{error}");
        }
        // Attached after the schema: refused, so the schema is checked.
        let late = CedarAuthorizer::new("permit (principal, action, resource);")
            .unwrap()
            .with_schema("entity Role; entity User in [Role];")
            .unwrap()
            .with_scopes(stored_scopes().await, ScopeSettings::default());
        assert!(late.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_generated_user_type_is_a_member_of_scopes() {
        let (_log, _guard) = Captured::install();
        let identity = identity();
        let authorizer = CedarAuthorizer::new(SCOPE_POLICIES)
            .unwrap()
            .with_identity_schema(&identity)
            .unwrap()
            .with_scopes(stored_scopes().await, ScopeSettings::default())
            .unwrap()
            .with_schema(
                r#"entity Role; entity Team; entity Scope in [Scope]; entity Note in [Scope];
                   action read appliesTo { principal: [User], resource: [Note] };"#,
            )
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        assert!(reads(&authorizer, &principal("u-emea", &[]), "emea").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_static_entity_wins_over_a_stored_scope() {
        let (_log, _guard) = Captured::install();
        // Stored, sales is in acme; the static entity says it is in nothing.
        let only_acme = r#"permit (principal, action == Action::"read", resource)
            when { principal in Scope::"acme" && resource in Scope::"acme" };"#;
        let authorizer = CedarAuthorizer::new(only_acme)
            .unwrap()
            .with_entities(
                r#"[{ "uid": { "type": "Scope", "id": "sales" }, "attrs": {}, "parents": [] }]"#,
            )
            .unwrap()
            .with_scopes(stored_scopes().await, ScopeSettings::default())
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let member = principal("u-emea", &[]);
        assert!(
            !reads(&authorizer, &member, "emea").await,
            "sales is no longer in acme"
        );
        assert!(!reads(&authorizer, &member, "acme").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_scope_a_static_entity_names_gets_its_stored_ancestors() {
        let (_log, _guard) = Captured::install();
        // The notes resource is in `emea` by a static entity, as `entities.json` can say.
        let authorizer = CedarAuthorizer::new(
            r#"permit (principal, action == Action::"GET", resource)
                 when { principal in Scope::"acme" && resource in Scope::"acme" };"#,
        )
        .unwrap()
        .with_entities(
            r#"[{ "uid": { "type": "Resource", "id": "urn:shop:orders" }, "attrs": {},
                  "parents": [{ "type": "Adapter", "id": "urn:shop" }, { "type": "Scope", "id": "emea" }] }]"#,
        )
        .unwrap()
        .with_scopes(stored_scopes().await, ScopeSettings::default())
        .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let get = || AccessRequest::new("GET", route("/api/orders"));
        assert!(allows(&authorizer, &principal("u-emea", &[]), get()).await);
        assert!(!allows(&authorizer, &principal("u-other", &[]), get()).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_scoped_key_works_with_and_without_stored_scopes() {
        let (_log, _guard) = Captured::install();
        let policies = r#"permit (principal in Role::"Admin", action, resource);"#;
        let key = scoped("u-key", Some(&["acme"]), None);
        let plain = CedarAuthorizer::new(policies).unwrap();
        let stored = scoped_authorizer(policies, stored_scopes().await).await;
        // Named by the request: both.
        let in_acme = || AccessRequest::new("archive", note_in(1, "acme"));
        assert!(allows(&plain, &key, in_acme()).await);
        assert!(allows(&stored, &key, in_acme()).await);
        // Nested under acme only in the store: the store completes the request's parents.
        let in_emea = || AccessRequest::new("archive", note_in(2, "emea"));
        assert!(!allows(&plain, &key, in_emea()).await);
        assert!(allows(&stored, &key, in_emea()).await);
        assert!(
            !allows(
                &stored,
                &key,
                AccessRequest::new("archive", note_in(3, "partners"))
            )
            .await
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_write_here_applies_at_once_and_one_elsewhere_after_the_refresh() {
        use jenny_core::port::{Context, Events};
        use jenny_core::scopes::ScopeAdmin;
        let (_log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        let authorizer = Arc::new(scoped_authorizer(SCOPE_POLICIES, scopes.clone()).await);
        let admin = ScopeAdmin::new(
            scopes.clone(),
            Events::new(Arc::new(jenny_core::testing::RecordedEvents::default())),
        )
        .with_listener(authorizer.clone());
        let cx = Context::new()
            .with_principal(principal("admin", &[]))
            .with_authorizer(Arc::new(
                CedarAuthorizer::new("permit (principal, action, resource);").unwrap(),
            ));
        let newcomer = principal("u-new", &[]);
        assert!(!reads(&authorizer, &newcomer, "sales").await);
        admin
            .add_member(&sid("sales"), Member::user("u-new"), &cx)
            .await
            .unwrap();
        assert!(reads(&authorizer, &newcomer, "sales").await, "at once");

        // Written by another replica, straight into the store.
        let mut membership = Membership::new(Member::user("u-elsewhere"));
        membership.join(sid("acme"));
        Store::<Membership>::insert(scopes.as_ref(), membership)
            .await
            .unwrap();
        let elsewhere = principal("u-elsewhere", &[]);
        assert!(!reads(&authorizer, &elsewhere, "sales").await, "not yet");
        authorizer.refresh_scopes().await.unwrap();
        assert!(
            reads(&authorizer, &elsewhere, "sales").await,
            "after the refresh"
        );
    }

    /// Scopes in memory that fail every read once told to.
    #[derive(Default)]
    struct Flaky {
        inner: Option<StoreScopes>,
        failing: std::sync::atomic::AtomicBool,
        hanging: std::sync::atomic::AtomicBool,
    }

    impl Flaky {
        fn over(inner: StoreScopes) -> Self {
            Self {
                inner: Some(inner),
                failing: Default::default(),
                hanging: Default::default(),
            }
        }

        fn fail(&self, failing: bool) {
            self.failing
                .store(failing, std::sync::atomic::Ordering::SeqCst);
        }

        fn check(&self) -> jenny_core::domain::DomainResult<&StoreScopes> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(jenny_core::domain::DomainError::internal(
                    "the store is down",
                ));
            }
            Ok(self.inner.as_ref().unwrap())
        }
    }

    macro_rules! flaky_store {
        ($aggregate:ty) => {
            #[async_trait]
            impl Store<$aggregate> for Flaky {
                async fn find(
                    &self,
                    id: &<$aggregate as jenny_core::domain::Aggregate>::Id,
                ) -> jenny_core::domain::DomainResult<Option<jenny_core::port::Loaded<$aggregate>>>
                {
                    Store::<$aggregate>::find(self.check()?, id).await
                }
                async fn insert(
                    &self,
                    aggregate: $aggregate,
                ) -> jenny_core::domain::DomainResult<jenny_core::port::Loaded<$aggregate>> {
                    Store::<$aggregate>::insert(self.check()?, aggregate).await
                }
                async fn save(
                    &self,
                    aggregate: jenny_core::port::Loaded<$aggregate>,
                ) -> jenny_core::domain::DomainResult<jenny_core::port::Loaded<$aggregate>> {
                    Store::<$aggregate>::save(self.check()?, aggregate).await
                }
                async fn remove(
                    &self,
                    id: &<$aggregate as jenny_core::domain::Aggregate>::Id,
                    expected: Option<jenny_core::port::Version>,
                ) -> jenny_core::domain::DomainResult<$aggregate> {
                    Store::<$aggregate>::remove(self.check()?, id, expected).await
                }
                async fn list(
                    &self,
                    criteria: &jenny_core::domain::Criteria,
                ) -> jenny_core::domain::DomainResult<Vec<$aggregate>> {
                    if self.hanging.load(std::sync::atomic::Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    Store::<$aggregate>::list(self.check()?, criteria).await
                }
            }
        };
    }
    flaky_store!(Scope);
    flaky_store!(Membership);
    impl Scopes for Flaky {}

    #[tokio::test(flavor = "current_thread")]
    async fn as_a_scope_tree_it_walks_the_stored_parents() {
        use jenny_core::port::ScopeTree;
        let tree: Arc<dyn ScopeTree> =
            Arc::new(scoped_authorizer(SCOPE_POLICIES, stored_scopes().await).await);
        let ancestors = |id: &str| {
            let mut found: Vec<String> = tree
                .ancestors(&sid(id))
                .unwrap()
                .into_iter()
                .map(String::from)
                .collect();
            assert_eq!(found[0], id, "itself first");
            found.sort();
            found
        };
        assert_eq!(ancestors("emea"), ["acme", "emea", "partners", "sales"]);
        assert_eq!(ancestors("sales"), ["acme", "sales"]);
        assert_eq!(ancestors("acme"), ["acme"]);
        assert_eq!(ancestors("unknown"), ["unknown"]);
        assert_eq!(tree.is_within(&sid("emea"), &sid("acme")), Ok(true));
        assert_eq!(tree.is_within(&sid("emea"), &sid("emea")), Ok(true));
        assert_eq!(
            tree.is_within(&sid("acme"), &sid("emea")),
            Ok(false),
            "not above"
        );
        assert_eq!(tree.is_within(&sid("sales"), &sid("partners")), Ok(false));

        // Without stored scopes, a scope is within itself only.
        let plain = CedarAuthorizer::new(SCOPE_POLICIES).unwrap();
        assert_eq!(plain.ancestors(&sid("emea")), Ok(vec![sid("emea")]));
        assert_eq!(plain.is_within(&sid("emea"), &sid("acme")), Ok(false));
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_stale_snapshot_ends_scope_filtered_feeds() {
        use futures::StreamExt;
        use jenny_core::memory::MemoryFeed;
        use jenny_core::port::{
            Context, EventEnvelope, EventFeed, FeedFilter, FeedItem, FeedRequest, ScopeTree,
        };
        let (_log, _guard) = Captured::install();
        let inner = Arc::try_unwrap(stored_scopes().await).unwrap();
        let flaky = Arc::new(Flaky::over(inner));
        let settings =
            ScopeSettings::new(Duration::from_secs(10), Duration::from_secs(60)).unwrap();
        let authorizer = Arc::new(
            CedarAuthorizer::new(SCOPE_POLICIES)
                .unwrap()
                .with_scopes(flaky.clone(), settings)
                .unwrap(),
        );
        assert!(
            authorizer.ancestors(&sid("emea")).is_err(),
            "stale before the first load"
        );
        authorizer.refresh_scopes().await.unwrap();
        let feed = MemoryFeed::new().with_scope_tree(authorizer.clone());
        let follow = |filter| {
            let feed = feed.clone();
            async move {
                feed.subscribe(
                    FeedRequest::new(["note.updated"], filter).unwrap(),
                    &Context::new(),
                )
                .await
                .unwrap()
            }
        };
        let mut acme = follow(FeedFilter::Scope(sid("acme"))).await;
        let mut note = follow(FeedFilter::Resource("n-1".into())).await;
        let event = || {
            EventEnvelope::new("note.updated", b"{}".to_vec())
                .with_resource(Some("n-1".into()))
                .with_scopes([sid("emea")])
        };
        feed.publish(&event());
        assert!(
            matches!(acme.next().await, Some(FeedItem::Event { .. })),
            "emea ⊂ acme"
        );
        assert!(matches!(note.next().await, Some(FeedItem::Event { .. })));

        flaky.fail(true);
        assert!(authorizer.refresh_scopes().await.is_err());
        tokio::time::advance(Duration::from_secs(61)).await;
        let stale = authorizer.ancestors(&sid("emea")).unwrap_err();
        assert!(stale.reason().contains("stale"), "{stale}");
        feed.publish(&event());
        assert_eq!(acme.next().await, Some(FeedItem::ScopesStale));
        assert_eq!(acme.next().await, None);
        assert!(
            matches!(note.next().await, Some(FeedItem::Event { .. })),
            "unaffected"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn past_max_staleness_every_request_is_unavailable_and_readiness_fails_until_a_refresh() {
        let (log, _guard) = Captured::install();
        let recording = jenny_core::testing::metrics::recording();
        let inner = Arc::try_unwrap(stored_scopes().await).unwrap();
        let flaky = Arc::new(Flaky::over(inner));
        let settings =
            ScopeSettings::new(Duration::from_secs(10), Duration::from_secs(60)).unwrap();
        let authorizer = Arc::new(
            CedarAuthorizer::new(SCOPE_POLICIES)
                .unwrap()
                .with_scopes(flaky.clone(), settings)
                .unwrap(),
        );
        let check = ScopesCheck::new(authorizer.clone());
        let member = principal("u-scopes-stale", &[]);
        let mut membership = Membership::new(Member::user("u-scopes-stale"));
        membership.join(sid("emea"));
        Store::<Membership>::insert(flaky.as_ref(), membership)
            .await
            .unwrap();

        let read_emea = AccessRequest::new("read", note_in(1, "emea"));
        // Never loaded: unavailable until the next refresh, and not ready.
        let error = authorizer.authorize(&member, &read_emea).await.unwrap_err();
        assert_eq!(
            error.retry_after(),
            Some(Duration::from_secs(10)),
            "{error:?}"
        );
        assert!(error.reason().contains("not loaded"), "{error}");
        assert!(check.check().await.unwrap_err().contains("not loaded"));
        authorizer.refresh_scopes().await.unwrap();
        assert!(reads(&authorizer, &member, "emea").await);
        assert!(check.check().await.is_ok());
        // Fresh, a request the policies do not allow is still a denial.
        let error = authorizer
            .authorize(&principal("u-elsewhere", &[]), &read_emea)
            .await
            .unwrap_err();
        assert!(matches!(error, AuthorizationError::Denied(_)), "{error:?}");
        log.take();

        // The store goes down: the scopes in force serve until max_staleness.
        flaky.fail(true);
        assert!(authorizer.refresh_scopes().await.is_err());
        assert!(authorizer.refresh_scopes().await.is_err());
        let logged = log.take();
        assert_eq!(
            logged.matches("could not read the scopes").count(),
            2,
            "{logged}"
        );
        assert_eq!(logged.matches("WARN").count(), 1, "logged once: {logged}");
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(reads(&authorizer, &member, "emea").await);
        tokio::time::advance(Duration::from_secs(2)).await;
        // Stale: every request is unavailable, with the refresh interval as the hint.
        for (who, request) in [
            (&member, read_emea.clone()),
            (&member, AccessRequest::new("read", route("/x"))),
            (&principal("u-elsewhere", &[]), read_emea.clone()),
        ] {
            let error = authorizer.authorize(who, &request).await.unwrap_err();
            assert_eq!(
                error,
                AuthorizationError::unavailable(
                    error.reason().to_string(),
                    Duration::from_secs(10)
                ),
                "{error:?}"
            );
            assert!(error.reason().contains("stale"), "{error}");
        }
        assert!(check.check().await.unwrap_err().contains("stale"));
        let logged = log.take();
        assert_eq!(logged.matches("ERROR").count(), 1, "logged once: {logged}");
        assert!(
            logged.contains("every request is refused as unavailable"),
            "{logged}"
        );
        assert!(
            recording
                .points("jenny.authz.denials")
                .iter()
                .any(|p| p.attribute("policy") == Some(STALE_SCOPES))
        );

        // Back: both recover.
        flaky.fail(false);
        authorizer.refresh_scopes().await.unwrap();
        assert!(reads(&authorizer, &member, "emea").await);
        assert!(check.check().await.is_ok());
        assert!(log.take().contains("scopes loaded"));

        // keep_scopes_fresh refreshes on its interval, and stops when asked.
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let keeping = tokio::spawn({
            let authorizer = authorizer.clone();
            async move {
                authorizer
                    .keep_scopes_fresh(async move {
                        let _ = stopping.await;
                    })
                    .await;
            }
        });
        for _ in 0..6 {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(10)).await;
        }
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            authorizer.scopes_age().unwrap() < Duration::from_secs(10),
            "60 s on, refreshed within the last interval: {:?}",
            authorizer.scopes_age()
        );
        assert!(check.check().await.is_ok());
        stop.send(()).unwrap();
        keeping.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_read_that_hangs_fails_the_refresh_after_the_interval() {
        let (_log, _guard) = Captured::install();
        let flaky = Arc::new(Flaky::over(Arc::try_unwrap(stored_scopes().await).unwrap()));
        let settings =
            ScopeSettings::new(Duration::from_secs(10), Duration::from_secs(60)).unwrap();
        let authorizer = CedarAuthorizer::new(SCOPE_POLICIES)
            .unwrap()
            .with_scopes(flaky.clone(), settings)
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        flaky
            .hanging
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let error = authorizer.refresh_scopes().await.unwrap_err();
        assert!(matches!(error, ScopesError::Timeout(_)), "{error}");
        // The scopes in force still serve.
        assert!(reads(&authorizer, &principal("u-emea", &[]), "acme").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stored_cycle_fails_the_refresh_and_keeps_the_scopes_in_force() {
        let (log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        let authorizer = scoped_authorizer(SCOPE_POLICIES, scopes.clone()).await;
        let member = principal("u-emea", &[]);
        assert!(reads(&authorizer, &member, "acme").await);
        log.take();

        // Written around the use cases: acme in emea, which is in acme.
        let mut acme = Store::<Scope>::find(scopes.as_ref(), &sid("acme"))
            .await
            .unwrap()
            .unwrap();
        acme.add_parent(sid("emea")).unwrap();
        Store::<Scope>::save(scopes.as_ref(), acme).await.unwrap();
        let error = authorizer.refresh_scopes().await.unwrap_err();
        assert!(matches!(error, ScopesError::Cycle(_)), "{error}");
        let logged = log.take();
        assert!(
            logged.contains("ERROR") && logged.contains("cycle"),
            "{logged}"
        );
        // Still the old hierarchy, and still answering.
        assert!(reads(&authorizer, &member, "acme").await);
        assert!(!reads(&authorizer, &principal("u-other", &[]), "acme").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_policy_reload_keeps_the_scopes_and_a_source_needs_scope_in_its_schema() {
        let (_log, _guard) = Captured::install();
        let source = Swappable::new(one(SCOPE_POLICIES));
        let authorizer = CedarAuthorizer::from_source(source.clone());
        authorizer
            .use_scopes(stored_scopes().await, ScopeSettings::default())
            .unwrap();
        assert!(
            authorizer
                .use_scopes(stored_scopes().await, ScopeSettings::default())
                .is_err()
        );
        authorizer.refresh().await.unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let member = principal("u-emea", &[]);
        assert!(reads(&authorizer, &member, "acme").await);
        // A new policy set: the scopes stay.
        source.set(one(&format!("{SCOPE_POLICIES}\n{GRANT_GET}")));
        assert!(matches!(
            authorizer.refresh().await.unwrap(),
            Refresh::Applied { .. }
        ));
        assert!(reads(&authorizer, &member, "acme").await);
        // A schema without `Scope` is not applied.
        source.set(one(SCOPE_POLICIES).with_schema("entity User; entity Note;"));
        assert!(authorizer.refresh().await.is_err());
        assert!(reads(&authorizer, &member, "acme").await);
    }

    // Delegation (ADR-025, #46).

    use jenny_core::delegation::{Delegation, NewLink};
    use jenny_core::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
    use jenny_core::port::{DelegableTemplates, StorePolicyLinks};

    /// A delegable reader with `?principal`, and one without; a template that is not
    /// delegable; and an admin `forbid` on `partners`.
    const DELEGATION_POLICIES: &str = r#"
        @id("scope-reader")
        @delegable
        @description("Read what is in a scope")
        permit (principal in ?principal, action == Action::"read", resource in ?resource);

        @id("public-reader")
        @delegable
        permit (principal, action == Action::"read", resource is Note in ?resource);

        @id("admins-only")
        permit (principal == ?principal, action, resource in ?resource);

        @id("guarded")
        forbid (principal, action, resource in Scope::"partners");
    "#;

    fn link(
        id: &str,
        template: &str,
        scope: &str,
        resource: &str,
        to: Option<Grantee>,
    ) -> PolicyLink {
        PolicyLink::new(
            PolicyLinkId::new(id).unwrap(),
            template,
            sid(scope),
            sid(resource),
            to,
            Member::user("delegate"),
        )
        .unwrap()
    }

    /// `stored_scopes`, an authorizer over them and a store of links, attached and loaded.
    async fn linked_authorizer(
        policies: &str,
    ) -> (
        Arc<StoreScopes>,
        Arc<StorePolicyLinks>,
        Arc<CedarAuthorizer>,
    ) {
        let scopes = stored_scopes().await;
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        let authorizer = CedarAuthorizer::new(policies)
            .unwrap()
            .with_scopes(scopes.clone(), ScopeSettings::default())
            .unwrap()
            .with_policy_links(links.clone())
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        (scopes, links, Arc::new(authorizer))
    }

    #[test]
    fn a_delegable_template_must_be_a_permit_constraining_resource_in_resource() {
        let refused = [
            (
                "a forbid",
                r#"@id("t") @delegable forbid (principal in ?principal, action, resource in ?resource);"#,
                "only a `permit`",
            ),
            (
                "resource == ?resource",
                r#"@id("t") @delegable permit (principal, action, resource == ?resource);"#,
                "resource in ?resource",
            ),
            (
                "only ?principal",
                r#"@id("t") @delegable permit (principal == ?principal, action, resource in Scope::"acme");"#,
                "resource in ?resource",
            ),
            (
                "a value",
                r#"@id("t") @delegable("yes") permit (principal, action, resource in ?resource);"#,
                "takes no value",
            ),
            (
                "a static policy",
                r#"@id("t") @delegable permit (principal, action, resource in Scope::"acme");"#,
                "not a template",
            ),
        ];
        for (what, text, why) in refused {
            let error = CedarAuthorizer::new(text).expect_err(what).to_string();
            assert!(
                error.contains(why) && error.contains("`t`"),
                "{what}: {error}"
            );
        }
        // `?principal` is optional, and `resource is T in ?resource` narrows further.
        let authorizer = CedarAuthorizer::new(DELEGATION_POLICIES).unwrap();
        assert_eq!(
            authorizer.template_ids(),
            ["scope-reader", "public-reader", "admins-only"]
        );
    }

    #[tokio::test]
    async fn a_reload_with_a_broken_delegable_template_is_refused_and_the_last_set_stays() {
        let (_log, _guard) = Captured::install();
        let source = Swappable::new(one(DELEGATION_POLICIES));
        let authorizer = CedarAuthorizer::from_source(source.clone());
        authorizer.refresh().await.unwrap();
        let digest = authorizer.digest();
        source.set(one(
            r#"@id("t") @delegable forbid (principal, action, resource in ?resource);"#,
        ));
        let refused = authorizer.refresh().await.unwrap_err().to_string();
        assert!(refused.contains("only a `permit`"), "{refused}");
        assert_eq!(authorizer.digest(), digest);
        assert_eq!(authorizer.delegable_templates().await.len(), 2);
    }

    #[tokio::test]
    async fn delegable_templates_are_listed_with_their_description_and_text_and_nothing_else() {
        let authorizer = CedarAuthorizer::new(DELEGATION_POLICIES).unwrap();
        let templates = authorizer.delegable_templates().await;
        assert_eq!(
            templates.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["scope-reader", "public-reader"]
        );
        assert_eq!(
            templates[0].description.as_deref(),
            Some("Read what is in a scope")
        );
        assert!(templates[0].principal_slot && !templates[1].principal_slot);
        assert!(templates[1].description.is_none());
        assert!(
            templates[0].text.contains("resource in ?resource"),
            "{}",
            templates[0].text
        );
        for template in &templates {
            assert!(
                !template.text.contains("forbid") && !template.text.contains("admins-only"),
                "{}",
                template.text
            );
        }
    }

    #[test]
    fn policy_links_need_stored_scopes() {
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        let refused = CedarAuthorizer::new(DELEGATION_POLICIES)
            .unwrap()
            .with_policy_links(links);
        assert!(refused.unwrap_err().to_string().contains("with_scopes"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_link_grants_at_once_here_after_a_refresh_elsewhere_and_unlinking_revokes() {
        use jenny_core::port::{Context, Events};
        let (_log, _guard) = Captured::install();
        let (scopes, links, authorizer) = linked_authorizer(DELEGATION_POLICIES).await;
        let delegation = Delegation::new(
            scopes.clone(),
            links.clone(),
            authorizer.clone(),
            Events::new(Arc::new(jenny_core::testing::RecordedEvents::default())),
        )
        .with_listener(authorizer.clone());
        let cx = Context::new()
            .with_principal(principal("delegate", &[]))
            .with_authorizer(Arc::new(
                CedarAuthorizer::new("permit (principal, action, resource);").unwrap(),
            ));
        let member = principal("u-emea", &[]);
        assert!(!reads(&authorizer, &member, "sales").await);

        let linked = delegation
            .link(
                &sid("sales"),
                NewLink::new("scope-reader").to(Grantee::user("u-emea")),
                &cx,
            )
            .await
            .unwrap();
        assert!(reads(&authorizer, &member, "sales").await, "at once");
        // `emea`, nested in it, is in `partners` too, which an admin's `forbid` guards:
        // see `an_admins_forbid_beats_a_link`.
        assert!(!reads(&authorizer, &member, "acme").await, "not above it");
        assert!(
            !reads(&authorizer, &principal("u-other", &[]), "sales").await,
            "only to its principal"
        );
        assert_eq!(authorizer.link_ids(), [linked.id().to_string()]);
        delegation
            .unlink(&sid("sales"), linked.id(), None, &cx)
            .await
            .unwrap();
        assert!(
            !reads(&authorizer, &member, "sales").await,
            "unlinked at once"
        );
        assert!(authorizer.link_ids().is_empty());

        // Written by another replica, straight into the store: a scope as the grantee.
        links
            .insert(link(
                "link-elsewhere",
                "scope-reader",
                "acme",
                "acme",
                Some(Grantee::Scope(sid("sales"))),
            ))
            .await
            .unwrap();
        let tasks = Principal::system("my-notes", "tasks");
        assert!(!reads(&authorizer, &tasks, "acme").await, "not yet");
        authorizer.refresh_scopes().await.unwrap();
        assert!(
            reads(&authorizer, &tasks, "acme").await,
            "a member of sales, after the refresh"
        );
        assert_eq!(authorizer.link_ids(), ["link-elsewhere"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_link_whose_principal_left_the_scope_stops_granting_and_is_logged_once() {
        use jenny_core::port::{Context, Events};
        use jenny_core::scopes::ScopeAdmin;
        let (log, _guard) = Captured::install();
        let (scopes, links, authorizer) = linked_authorizer(DELEGATION_POLICIES).await;
        links
            .insert(link(
                "link-1",
                "scope-reader",
                "sales",
                "sales",
                Some(Grantee::user("u-emea")),
            ))
            .await
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let member = principal("u-emea", &[]);
        assert!(reads(&authorizer, &member, "sales").await);
        log.take();

        let admin = ScopeAdmin::new(
            scopes.clone(),
            Events::new(Arc::new(jenny_core::testing::RecordedEvents::default())),
        )
        .with_listener(authorizer.clone());
        let cx = Context::new()
            .with_principal(principal("admin", &[]))
            .with_authorizer(Arc::new(
                CedarAuthorizer::new("permit (principal, action, resource);").unwrap(),
            ));
        admin
            .remove_member(&sid("emea"), &Member::user("u-emea"), &cx)
            .await
            .unwrap();
        assert!(
            !reads(&authorizer, &member, "sales").await,
            "dropped at once"
        );
        assert!(authorizer.link_ids().is_empty());
        let logged = log.take();
        assert!(
            logged.contains("WARN")
                && logged.contains("link-1")
                && logged.contains("no longer a member of scope `sales`"),
            "{logged}"
        );

        // Unchanged, it is not logged again; back in the scope, it grants again.
        authorizer.refresh_scopes().await.unwrap();
        admin
            .add_member(&sid("partners"), Member::user("u-other"), &cx)
            .await
            .unwrap();
        assert!(!log.take().contains("WARN"));
        admin
            .add_member(&sid("sales"), Member::user("u-emea"), &cx)
            .await
            .unwrap();
        assert!(reads(&authorizer, &member, "sales").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_admins_forbid_beats_a_link() {
        let (_log, _guard) = Captured::install();
        let (_scopes, links, authorizer) = linked_authorizer(DELEGATION_POLICIES).await;
        // `emea` is in `sales` and in `partners`, which an admin's `forbid` guards.
        links
            .insert(link(
                "link-1",
                "scope-reader",
                "sales",
                "sales",
                Some(Grantee::user("u-emea")),
            ))
            .await
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let member = principal("u-emea", &[]);
        assert!(
            reads(&authorizer, &member, "sales").await,
            "the link grants"
        );
        assert!(
            !reads(&authorizer, &member, "emea").await,
            "but not past the forbid on partners"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_grants_lets_a_link_grant_to_an_outsider_and_without_it_the_link_is_dropped() {
        let (log, _guard) = Captured::install();
        let (scopes, links, authorizer) = linked_authorizer(DELEGATION_POLICIES).await;
        let outsider = principal("u-outside", &[]);
        // Written around the use case, which would have refused it.
        links
            .insert(link(
                "link-out",
                "scope-reader",
                "acme",
                "acme",
                Some(Grantee::user("u-outside")),
            ))
            .await
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        assert!(!reads(&authorizer, &outsider, "acme").await);
        assert!(log.take().contains("link-out"));

        let mut acme = Store::<Scope>::find(scopes.as_ref(), &sid("acme"))
            .await
            .unwrap()
            .unwrap();
        *acme = Scope::new(sid("acme")).with_open_grants(true);
        Store::<Scope>::save(scopes.as_ref(), acme).await.unwrap();
        authorizer.refresh_scopes().await.unwrap();
        assert!(
            reads(&authorizer, &outsider, "acme").await,
            "with open_grants"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_link_is_dropped_when_its_template_scope_or_resource_goes_and_the_rest_stay() {
        let (log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        let source = Swappable::new(one(DELEGATION_POLICIES));
        let authorizer = CedarAuthorizer::from_source(source.clone())
            .with_scopes(scopes.clone(), ScopeSettings::default())
            .unwrap()
            .with_policy_links(links.clone())
            .unwrap();
        authorizer.refresh().await.unwrap();
        for link in [
            link("link-ok", "public-reader", "acme", "acme", None),
            link(
                "link-reader",
                "scope-reader",
                "acme",
                "sales",
                Some(Grantee::user("u-emea")),
            ),
            link(
                "link-not-delegable",
                "admins-only",
                "acme",
                "acme",
                Some(Grantee::user("u-emea")),
            ),
            link("link-no-scope", "public-reader", "gone", "gone", None),
            link("link-outside", "public-reader", "sales", "partners", None),
            link(
                "link-no-slot",
                "public-reader",
                "acme",
                "acme",
                Some(Grantee::user("u-emea")),
            ),
            link("link-unfilled", "scope-reader", "acme", "acme", None),
        ] {
            links.insert(link).await.unwrap();
        }
        authorizer.refresh_scopes().await.unwrap();
        assert_eq!(authorizer.link_ids(), ["link-ok", "link-reader"]);
        let logged = log.take();
        for (dropped, why) in [
            ("link-not-delegable", "gone or no longer delegable"),
            ("link-no-scope", "scope `gone` is gone"),
            ("link-outside", "no longer `sales` or nested in it"),
            ("link-no-slot", "no longer has a `?principal` slot"),
            ("link-unfilled", "does not fill"),
        ] {
            assert!(
                logged.contains(dropped) && logged.contains(why),
                "{dropped}: {logged}"
            );
        }
        let anyone = principal("u-anyone", &[]);
        assert!(reads(&authorizer, &anyone, "sales").await, "link-ok");

        // The template goes in a reload: its links go, the others stay.
        source.set(one(&DELEGATION_POLICIES.replace(
            "@id(\"public-reader\")\n        @delegable",
            "@id(\"public-reader\")",
        )));
        authorizer.refresh().await.unwrap();
        assert_eq!(authorizer.link_ids(), ["link-reader"]);
        assert!(!reads(&authorizer, &anyone, "sales").await);
        assert!(reads(&authorizer, &principal("u-emea", &[]), "sales").await);
        assert!(log.take().contains("link-ok"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn with_a_schema_a_link_that_does_not_validate_is_dropped_alone() {
        let (log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        // The schema has no `System`: a link to a system principal cannot validate.
        let policies = r#"
            @id("reader") @delegable
            permit (principal in ?principal, action == Action::"read", resource in ?resource);
        "#;
        let schema = r#"
            entity Role;
            entity Scope in [Scope];
            entity User in [Role, Scope];
            entity Note in [Scope];
            action read appliesTo { principal: [User], resource: [Note, Scope] };
        "#;
        let authorizer = CedarAuthorizer::new(policies)
            .unwrap()
            .with_scopes(scopes.clone(), ScopeSettings::default())
            .unwrap()
            .with_policy_links(links.clone())
            .unwrap()
            .with_schema(schema)
            .unwrap();
        for link in [
            link(
                "link-user",
                "reader",
                "sales",
                "sales",
                Some(Grantee::user("u-emea")),
            ),
            link(
                "link-system",
                "reader",
                "sales",
                "sales",
                Some(Grantee::Member(Member::system("my-notes", "tasks"))),
            ),
        ] {
            links.insert(link).await.unwrap();
        }
        authorizer.refresh_scopes().await.unwrap();
        let logged = log.take();
        assert_eq!(authorizer.link_ids(), ["link-user"], "{logged}");
        assert!(
            logged.contains("link-system") && logged.contains("does not validate"),
            "{logged}"
        );
        assert!(reads(&authorizer, &principal("u-emea", &[]), "sales").await);
    }

    // Merging (ADR-025, #47).

    #[tokio::test]
    async fn the_policies_naming_a_scope_are_found_through_cedars_literals_not_its_text() {
        use jenny_core::port::{PolicyReference, ScopePolicies};
        let (_log, _guard) = Captured::install();
        let policies = r#"
            @id("head") permit (principal, action, resource in Scope::"sales");
            @id("body") forbid (principal, action, resource) when { principal in Scope::"sales" };
            @id("text") permit (principal, action, resource) when { context.path == "Scope::\"sales\"" };
            @id("other") forbid (principal, action, resource in Scope::"acme");
            @id("template") @delegable
            permit (principal in ?principal, action, resource in ?resource)
              unless { resource in Scope::"sales" };
        "#;
        let (_scopes, links, authorizer) = linked_authorizer(policies).await;
        links
            .insert(link(
                "link-1",
                "template",
                "acme",
                "sales",
                Some(Grantee::user("u-emea")),
            ))
            .await
            .unwrap();
        authorizer.refresh_scopes().await.unwrap();
        let reference = |policy: &str, scope: &str, forbid: bool| PolicyReference {
            policy: policy.to_string(),
            scope: sid(scope),
            forbid,
        };
        let naming = authorizer
            .policies_naming(&[sid("sales")].into_iter().collect())
            .await
            .unwrap();
        assert_eq!(
            naming,
            [
                reference("body", "sales", true),
                reference("head", "sales", false),
                reference("link-1", "sales", false),
                reference("template", "sales", false),
            ]
        );
        let both = authorizer
            .policies_naming(&[sid("sales"), sid("acme")].into_iter().collect())
            .await
            .unwrap();
        assert!(both.contains(&reference("other", "acme", true)), "{both:?}");

        // A template whose id is what the throwaway link could have been is still read.
        let tricky = CedarAuthorizer::new(
            r#"@id("jenny::literals") permit (principal in ?principal, action, resource)
                 when { resource in Scope::"sales" };"#,
        )
        .unwrap();
        assert_eq!(
            tricky
                .policies_naming(&[sid("sales")].into_iter().collect())
                .await
                .unwrap(),
            [reference("jenny::literals", "sales", false)]
        );

        // In a namespace, `Shop::Scope` is the type that counts.
        let namespaced = CedarAuthorizer::new(
            r#"@id("ns") permit (principal, action, resource in Shop::Scope::"sales");
               @id("bare") permit (principal, action, resource in Scope::"sales");"#,
        )
        .unwrap()
        .in_namespace("Shop");
        assert_eq!(
            namespaced
                .policies_naming(&[sid("sales")].into_iter().collect())
                .await
                .unwrap(),
            [reference("ns", "sales", false)]
        );
    }

    fn merging_admin(
        scopes: Arc<StoreScopes>,
        authorizer: &Arc<CedarAuthorizer>,
    ) -> jenny_core::scopes::ScopeAdmin {
        jenny_core::scopes::ScopeAdmin::new(
            scopes,
            jenny_core::port::Events::new(Arc::new(jenny_core::testing::RecordedEvents::default())),
        )
        .with_listener(authorizer.clone())
        .with_scope_policies(authorizer.clone())
    }

    fn anyone_may() -> jenny_core::port::Context {
        jenny_core::port::Context::new()
            .with_principal(principal("admin", &[]))
            .with_authorizer(Arc::new(
                CedarAuthorizer::new("permit (principal, action, resource);").unwrap(),
            ))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn after_a_merge_a_policy_on_b_covers_as_former_members_and_child_scopes_at_once() {
        let (_log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        // `acme` ⊃ `sales` ⊃ `emea`; `my-notes/tasks` is a member of `sales`.
        let policies = r#"
            @id("partners") permit (principal, action == Action::"read", resource)
              when { principal in Scope::"partners" && resource in Scope::"partners" };
        "#;
        let authorizer = Arc::new(scoped_authorizer(policies, scopes.clone()).await);
        let admin = merging_admin(scopes.clone(), &authorizer);
        let tasks = Principal::system("my-notes", "tasks");
        // `emea` is in `partners` already, but `tasks` is not.
        assert!(!reads(&authorizer, &tasks, "emea").await);

        admin
            .merge(&sid("sales"), &sid("partners"), &anyone_may())
            .await
            .unwrap();
        assert!(reads(&authorizer, &tasks, "emea").await, "at once");
        assert!(reads(&authorizer, &tasks, "partners").await);
        // A resource that still names `sales` is the service's to migrate.
        assert!(!reads(&authorizer, &tasks, "sales").await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_merge_is_refused_while_a_forbid_guards_an_ancestor_b_is_not_under() {
        let (_log, _guard) = Captured::install();
        let scopes = stored_scopes().await;
        let policies = r#"
            @id("acme-guard") forbid (principal, action, resource in Scope::"acme")
              when { principal has id && principal.id == "u-banned" };
            @id("acme-readers") permit (principal, action == Action::"read", resource in Scope::"acme");
        "#;
        let authorizer = Arc::new(scoped_authorizer(policies, scopes.clone()).await);
        let admin = merging_admin(scopes.clone(), &authorizer);
        let cx = anyone_may();
        let refused = admin.merge(&sid("sales"), &sid("partners"), &cx).await;
        let Err(jenny_core::domain::DomainError::Conflict { detail }) = refused else {
            panic!("{refused:?}");
        };
        assert!(
            detail.contains("acme-guard on Scope::\"acme\"") && !detail.contains("acme-readers"),
            "{detail}"
        );
        assert!(
            Store::<Scope>::find(scopes.as_ref(), &sid("sales"))
                .await
                .unwrap()
                .is_some()
        );

        // With `partners` nested under `acme`, the forbid still covers what moves.
        admin
            .add_parent(&sid("partners"), sid("acme"), None, &cx)
            .await
            .unwrap();
        admin
            .merge(&sid("sales"), &sid("partners"), &cx)
            .await
            .unwrap();
        assert!(!reads(&authorizer, &principal("u-banned", &[]), "emea").await);
        assert!(reads(&authorizer, &principal("u-other", &[]), "emea").await);
    }
}
