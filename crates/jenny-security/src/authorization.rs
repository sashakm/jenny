//! Policy-based authorization behind the [`Authorizer`] port, evaluated by
//! [Cedar](https://www.cedarpolicy.com).
//!
//! Policies are plain Cedar. What this module adds is the translation from jenny's
//! engine-neutral [`AccessRequest`] to a Cedar request:
//!
//! | Cedar | Built from |
//! |---|---|
//! | `principal` | `User::"<Principal::id>"`, or `System::"<service>/<component>"` for a [system principal](Principal::system), a member of `Role::"<name>"` for each of [`Principal::roles`]. Its attributes are the principal's claims plus `id`, and its [claimed values](Principal::claimed) as the record `claimed`; with an [identity schema](self#identity-attributes), only the declared ones. |
//! | `action` | `Action::"<AccessRequest::action>"`: the HTTP method for the REST gate, a verb such as `"archive"` for a use case |
//! | `resource` | `<Resource::kind>::"<Resource::id>"`, a member of each of its parents, with its attributes |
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
//! ### With a schema
//!
//! [`with_schema`](CedarAuthorizer::with_schema) validates every policy against a Cedar
//! schema when the service starts, so a typo in an entity type or attribute name fails
//! the deployment instead of quietly never matching. From then on every request is
//! checked against the schema too, and the principal only carries the claims the schema
//! declares for `User`. Undeclared claims are dropped rather than failing every request.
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
//! stays out of policies. A system principal is not affected.
//!
//! ```cedar
//! permit (principal, action == Action::"GET", resource)
//!   when { principal has email && principal.email like "*@example.com" };
//! permit (principal, action == Action::"PATCH", resource)
//!   when { principal has claimed && principal.claimed has display_name };
//! ```
//!
//! With [`with_schema`](CedarAuthorizer::with_schema) after it, the `User` entity type is
//! generated from the identity schema ([`IdentitySchema::cedar_schema`]) and merged into
//! the service's, which declares everything else (`Role`, the entity types attributes
//! refer to) and must not declare `User` itself. So a policy that reads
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
//! ### Denials fail closed
//!
//! Anything that keeps a request from being evaluated (an id Cedar cannot represent, a
//! request the schema rejects) is a denial, logged at `error`. Cedar skips a policy whose
//! evaluation errors. For a `permit` that only withholds a grant, but a skipped `forbid`
//! would grant more than the policies say, so this adapter denies when a `forbid` errors.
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
//! authorizer built from a source denies everything, so a service makes that load part
//! of its startup and fails when it fails (jenny-server does, in `bind`).
//!
//! ### Templates
//!
//! Policy templates (`?principal`, `?resource`) are accepted, named by their `@id` like
//! policies, and validated against the schema. Unlinked, a template matches nothing.
//! [`template_ids`](CedarAuthorizer::template_ids) lists them. An `@id` must be unique
//! across every policy and template of every file, or the load fails.

mod source;

use std::collections::{BTreeSet, HashMap, HashSet};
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

use jenny_core::domain::{AuthorizationError, Principal, PrincipalKind};
use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};

use crate::identity::{AttributeType, CedarValue, IdentitySchema};

pub use source::{
    DEFAULT_RELOAD_INTERVAL, PoliciesConfig, PolicyDocuments, PolicyFiles, PolicySource,
    PolicyText, ReloadConfig,
};

/// The entity type of the calling [`Principal`] when it is a user.
pub const PRINCIPAL_TYPE: &str = "User";
/// The entity type of the calling [`Principal`] when it is the service itself
/// ([`PrincipalKind::System`]).
pub const SYSTEM_TYPE: &str = "System";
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
/// use jenny_core::domain::Principal;
/// use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};
/// use jenny_security::CedarAuthorizer;
///
/// # #[tokio::main] async fn main() -> anyhow::Result<()> {
/// let authorizer = CedarAuthorizer::new(r#"
///     permit (principal in Role::"Dispatch", action == Action::"GET", resource is Route);
///     permit (principal, action == Action::"archive", resource is Note)
///       when { resource.owner == principal.id };
/// "#)?;
///
/// let dispatcher = Principal::builder("u-1").with_attribute("roles", ["Dispatch"]).build();
/// let route = Resource::new("Route", "/api/orders/{id}");
/// assert!(authorizer.authorize(&dispatcher, &AccessRequest::new("GET", route.clone())).await.is_ok());
/// assert!(authorizer.authorize(&dispatcher, &AccessRequest::new("DELETE", route)).await.is_err());
///
/// let own_note = Resource::new("Note", 7).with_attribute("owner", "u-1");
/// assert!(authorizer.authorize(&dispatcher, &AccessRequest::new("archive", own_note)).await.is_ok());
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
}

/// Everything one evaluation needs. Immutable once built: a change builds a new one.
#[derive(Clone, Debug)]
struct Snapshot {
    /// Policies, templates and (later) template links.
    policies: cedar::PolicySet,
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
}

#[derive(Clone, Debug)]
struct Schema {
    schema: cedar::Schema,
    /// The attributes the schema declares for the principal type: the claims that are kept.
    principal_attributes: HashSet<String>,
    /// The same, for `System`.
    system_attributes: HashSet<String>,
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
    /// Nothing is loaded yet, and until a refresh succeeds every request is denied: call
    /// [`refresh`](Self::refresh) at startup and treat its error as a startup error.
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
    /// with or without a service schema. See [Identity attributes](self#identity-attributes).
    ///
    /// Call it before [`with_schema`](Self::with_schema), which merges the `User` type
    /// the schema generates ([`IdentitySchema::cedar_schema`]) into the service's, or, for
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
                     `User` type it generates, and before an authorizer built from a source \
                     first loads"
                        .to_string(),
                ));
            }
            snapshot.identity = Some(schema.clone());
            Ok(())
        })
    }

    /// Put jenny's entity types (`User`, `Role`, `Action`, and resource kinds without a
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
    /// After [`with_identity_schema`](Self::with_identity_schema), the `User` type it
    /// generates is merged in, and a schema that declares `User` itself is refused. An
    /// authorizer [built from a source](Self::from_source) takes its schema from the
    /// source and refuses this.
    pub fn with_schema(self, schema: &str) -> Result<Self, PolicyError> {
        if self.source.is_some() {
            return Err(PolicyError::Schema(
                "an authorizer built from a policy source takes its schema from the source"
                    .to_string(),
            ));
        }
        self.edit(|snapshot| snapshot.set_schema(schema))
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
        let current = self.current.load_full();
        let result = loaded.and_then(|documents| {
            let digest = documents.digest();
            if current.digest.as_deref() == Some(digest.as_str()) {
                return Ok((Refresh::Unchanged, current.clone()));
            }
            let snapshot = Arc::new(Snapshot::build(
                &documents,
                digest.clone(),
                current.namespace.clone(),
                current.identity.clone(),
            )?);
            self.current.store(snapshot.clone());
            Ok((Refresh::Applied { digest }, snapshot))
        });
        match result {
            Ok((refresh, snapshot)) => {
                let recovered = failure.take().is_some();
                match &refresh {
                    Refresh::Applied { digest } => info!(
                        digest = %digest,
                        policies = snapshot.policies.policies().count(),
                        templates = snapshot.policies.templates().count(),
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
                    "no policies are in force, every request is denied"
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
            policies,
            actions,
            schema: None,
            entities_json: None,
            entities: cedar::Entities::empty(),
            namespace: None,
            identity: None,
            digest: None,
            loaded: true,
        }
    }

    /// A snapshot from a source's documents, with the settings the authorizer was
    /// built with. The same steps as the builders, in the order they require.
    fn build(
        documents: &PolicyDocuments,
        digest: String,
        namespace: Option<String>,
        identity: Option<IdentitySchema>,
    ) -> Result<Self, PolicyError> {
        let mut snapshot = Self::new(parse_documents(&documents.policies)?);
        snapshot.namespace = namespace;
        snapshot.identity = identity;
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
        let principal_attributes = match &self.identity {
            None => declared_attributes(&described, namespace, PRINCIPAL_TYPE),
            Some(identity) => {
                if described[namespace]["entityTypes"]
                    .get(PRINCIPAL_TYPE)
                    .is_some()
                {
                    return Err(PolicyError::Schema(format!(
                        "the service's schema declares `{}`, which jenny generates from the \
                         identity attributes (`security.identity.attributes`); remove it from \
                         the service's schema",
                        self.type_name(PRINCIPAL_TYPE)
                            .map(|name| name.to_string())
                            .unwrap_or_else(|_| PRINCIPAL_TYPE.to_string())
                    )));
                }
                let generated = identity.cedar_schema(self.namespace.as_deref());
                let (generated, _) = cedar::SchemaFragment::from_cedarschema_str(&generated)
                    .map_err(|e| {
                        PolicyError::Schema(format!("the generated `User` type: {e}\n{generated}"))
                    })?;
                let described = generated
                    .to_json_string()
                    .ok()
                    .and_then(|json| serde_json::from_str::<Value>(&json).ok())
                    .unwrap_or_default();
                fragments.push(generated);
                declared_attributes(&described, namespace, PRINCIPAL_TYPE)
            }
        };
        let schema = cedar::Schema::from_schema_fragments(fragments)
            .map_err(|e| PolicyError::Schema(e.to_string()))?;

        // Templates included: the validator checks them as written, slots and all.
        let result = cedar::Validator::new(schema.clone())
            .validate(&self.policies, cedar::ValidationMode::Strict);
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

    /// The Cedar request for `request`, and the entities it is evaluated against.
    fn query(
        &self,
        principal: &Principal,
        request: &AccessRequest,
    ) -> Result<(cedar::Request, cedar::Entities), String> {
        if !self.loaded {
            return Err("no policies have been loaded from the policy source yet".to_string());
        }
        let schema = self.schema();

        // The kind picks the entity type, so no id can pass a user off as the service.
        let principal_type = match principal.kind() {
            PrincipalKind::User => PRINCIPAL_TYPE,
            PrincipalKind::System => SYSTEM_TYPE,
        };
        let principal_uid = self.uid(principal_type, principal.id())?;
        let roles = principal
            .roles()
            .iter()
            .map(|role| self.uid(ROLE_TYPE, role))
            .collect::<Result<Vec<_>, _>>()?;

        let principal_entity = match (&self.identity, principal.kind()) {
            (Some(identity), PrincipalKind::User) => {
                self.identified_entity(identity, &principal_uid, principal, &roles)?
            }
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
                    let declared = match principal.kind() {
                        PrincipalKind::User => &schema.principal_attributes,
                        PrincipalKind::System => &schema.system_attributes,
                    };
                    attributes.retain(|key, _| declared.contains(key));
                }
                self.entity(&principal_uid, attributes, &roles)?
            }
        };

        let mut contributed = vec![principal_entity];
        contributed.extend(
            roles
                .iter()
                .map(|role| cedar::Entity::new_no_attrs(role.clone(), HashSet::new())),
        );
        let resource_uid = self.resource_entities(request.resource(), &mut contributed)?;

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

    /// Push `resource` and its ancestors onto `entities`, returning its uid.
    fn resource_entities(
        &self,
        resource: &Resource,
        entities: &mut Vec<cedar::Entity>,
    ) -> Result<cedar::EntityUid, String> {
        let uid = self.uid(resource.kind(), resource.id())?;
        let parents = resource
            .parents()
            .iter()
            .map(|parent| self.resource_entities(parent, entities))
            .collect::<Result<Vec<_>, _>>()?;
        entities.push(self.entity(&uid, resource.attributes().clone(), &parents)?);
        Ok(uid)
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
    /// conformed to its type, so an entity attribute is a reference to an entity.
    fn identified_entity(
        &self,
        identity: &IdentitySchema,
        uid: &cedar::EntityUid,
        principal: &Principal,
        roles: &[cedar::EntityUid],
    ) -> Result<cedar::Entity, String> {
        let (attributes, claimed) = identity.cedar_view(principal);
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
            AuthorizationError(format!(
                "{principal} may not {} {}",
                request.action(),
                request.resource()
            ))
        };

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
    Ok(policies)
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
    fn the_generated_user_type_validates_the_example_policies() {
        let schema = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/data/cedar/http.cedarschema"
        ))
        .unwrap();
        // The schema the docs ship, with its hand-written `User` taken out.
        let start = schema.find("entity User in [Role] {").unwrap();
        let end = start + schema[start..].find("};").unwrap() + 2;
        let without_user = format!("{}{}", &schema[..start], &schema[end..]);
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
    async fn a_source_that_never_loaded_denies_everything() {
        let (log, _guard) = Captured::install();
        let source = Swappable::new(one("permit (principal, action"));
        let authorizer = CedarAuthorizer::from_source(source.clone());
        assert!(authorizer.refresh().await.is_err());
        assert!(!authorizer.is_loaded());
        assert!(
            log.take()
                .contains("no policies are in force, every request is denied")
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

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let (authorizer, stop) = (authorizer.clone(), stop.clone());
            tokio::spawn(async move {
                let mut swaps = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    source.set(if swaps % 2 == 0 {
                        new.clone()
                    } else {
                        old.clone()
                    });
                    authorizer.refresh().await.unwrap();
                    swaps += 1;
                    tokio::task::yield_now().await;
                }
                swaps
            })
        };
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let authorizer = authorizer.clone();
                tokio::spawn(async move {
                    let who = principal("u-1", &["A"]);
                    for _ in 0..300 {
                        let request = AccessRequest::new("GET", route("/x"));
                        assert!(allows(&authorizer, &who, request).await, "saw a mixed set");
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.await.unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(swapper.await.unwrap() > 1, "the set was swapped meanwhile");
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
}
