//! Scopes and memberships (ADR-025): groupings of resources and principals that nest.
//!
//! A [`Scope`] has zero or more parent scopes, so scopes nest (a team inside a
//! department) and a scope can sit in several at once. A root scope, one without
//! parents, is a tenant. A [`Membership`] holds the scopes a principal is a direct member
//! of. Cedar sees both as entity parents: `Scope::"<id>"` is a member of its parents, and
//! a principal of the scopes it is a member of, so `principal in Scope::"acme"` and
//! `resource in Scope::"acme"` hold for everything nested under `acme`.
//!
//! A resource names the scope it is in itself, as a parent of its own:
//!
//! ```
//! use jenny_core::port::outbound::Resource;
//!
//! let note = Resource::new("Note", 7).within(Resource::new("Scope", "editorial"));
//! ```
//!
//! These are plain data. They are written through the use cases in
//! [`crate::scopes`], which ask Cedar first, keep the hierarchy acyclic and raise the
//! events below with each write, and read through the [`Scopes`](crate::port::Scopes)
//! port.
//!
//! ```
//! use jenny_core::domain::scope::{Member, Membership, Scope, ScopeId};
//!
//! let acme = ScopeId::new("acme")?;
//! let sales = Scope::new(ScopeId::new("acme.sales")?).with_parent(acme.clone());
//! assert!(sales.parents().contains(&acme));
//!
//! let mut membership = Membership::new(Member::user("u-1"));
//! assert!(membership.join(sales.id().clone()).is_some());
//! assert!(membership.join(sales.id().clone()).is_none()); // already a member
//! # Ok::<(), jenny_core::domain::DomainError>(())
//! ```

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::{Aggregate, DomainError, DomainEvent, DomainResult, Principal, PrincipalKind};

/// The entity type a scope is to Cedar, and the kind a resource names it with:
/// `Scope::"<id>"`.
pub const SCOPE_KIND: &str = "Scope";

/// The longest scope id accepted.
pub const MAX_SCOPE_ID_LENGTH: usize = 128;

/// A scope's id: 1 to 128 ASCII letters, digits, `-`, `_` and `.`, neither starting nor
/// ending with `.`. Stored data that breaks this fails to load.
///
/// The characters are those every store can key on (a NATS key among them) and a URL
/// path segment carries as it is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ScopeId(String);

impl ScopeId {
    /// [`Invalid`](DomainError::Invalid) when `id` breaks the rules above.
    pub fn new(id: impl Into<String>) -> DomainResult<Self> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= MAX_SCOPE_ID_LENGTH
            && !id.starts_with('.')
            && !id.ends_with('.')
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if valid {
            Ok(Self(id))
        } else {
            Err(DomainError::invalid(format!(
                "`{id}` is not a scope id: use 1 to {MAX_SCOPE_ID_LENGTH} letters, digits, \
                 `-`, `_` and `.`, neither first nor last a `.`"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What `#[event(scopes = <field>)]` and `#[aggregate(scopes = <field>)]` read a field
/// through: a [`ScopeId`], an `Option<ScopeId>`, a `Vec`, slice, array, `BTreeSet` or
/// `HashSet` of them, or a reference to any of these.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` holds no scope ids",
    label = "`scopes = …` needs a field holding a `ScopeId`, an `Option<ScopeId>` or a collection of them"
)]
pub trait ScopeList {
    fn scope_list(&self) -> Vec<ScopeId>;
}

impl ScopeList for ScopeId {
    fn scope_list(&self) -> Vec<ScopeId> {
        vec![self.clone()]
    }
}

impl ScopeList for Option<ScopeId> {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.iter().cloned().collect()
    }
}

impl ScopeList for [ScopeId] {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.to_vec()
    }
}

impl<const N: usize> ScopeList for [ScopeId; N] {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.to_vec()
    }
}

impl ScopeList for Vec<ScopeId> {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.clone()
    }
}

impl ScopeList for BTreeSet<ScopeId> {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.iter().cloned().collect()
    }
}

impl<S> ScopeList for std::collections::HashSet<ScopeId, S> {
    fn scope_list(&self) -> Vec<ScopeId> {
        self.iter().cloned().collect()
    }
}

impl<T: ScopeList + ?Sized> ScopeList for &T {
    fn scope_list(&self) -> Vec<ScopeId> {
        (**self).scope_list()
    }
}

impl TryFrom<String> for ScopeId {
    type Error = DomainError;

    fn try_from(id: String) -> DomainResult<Self> {
        Self::new(id)
    }
}

impl From<ScopeId> for String {
    fn from(id: ScopeId) -> String {
        id.0
    }
}

impl fmt::Display for ScopeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A grouping of resources and principals, nested in its parents. See the
/// [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    id: ScopeId,
    #[serde(default)]
    parents: BTreeSet<ScopeId>,
    /// Whether delegates may grant to any principal, not only to the scope's members
    /// (ADR-025, *Decisions* 5; used by delegation, #46).
    #[serde(default)]
    open_grants: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl Scope {
    /// A root scope (a tenant) without a display name, `open_grants` off.
    pub fn new(id: ScopeId) -> Self {
        Self {
            id,
            parents: BTreeSet::new(),
            open_grants: false,
            name: None,
        }
    }

    /// Nest it in `parent` too.
    pub fn with_parent(mut self, parent: ScopeId) -> Self {
        self.parents.insert(parent);
        self
    }

    pub fn with_open_grants(mut self, open_grants: bool) -> Self {
        self.open_grants = open_grants;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn id(&self) -> &ScopeId {
        &self.id
    }

    /// The scopes it is directly nested in; empty for a root scope.
    pub fn parents(&self) -> &BTreeSet<ScopeId> {
        &self.parents
    }

    /// Whether it has no parents: a tenant.
    pub fn is_root(&self) -> bool {
        self.parents.is_empty()
    }

    pub fn open_grants(&self) -> bool {
        self.open_grants
    }

    /// The display name, if it has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Nest it in `parent` as well: `None` when it already was. A scope cannot be its own
    /// parent ([`Conflict`](DomainError::Conflict)); a longer cycle needs the other
    /// scopes to see, which the [use case](crate::scopes::ScopeAdmin::add_parent) checks.
    pub fn add_parent(&mut self, parent: ScopeId) -> DomainResult<Option<ScopeParentAdded>> {
        if parent == self.id {
            return Err(DomainError::conflict(format!(
                "scope {} cannot be its own parent",
                self.id
            )));
        }
        Ok(self
            .parents
            .insert(parent.clone())
            .then(|| ScopeParentAdded {
                scope: self.id.clone(),
                parent,
            }))
    }

    /// Take it out of `parent`: `None` when it was not in it.
    pub fn remove_parent(&mut self, parent: &ScopeId) -> Option<ScopeParentRemoved> {
        self.parents.remove(parent).then(|| ScopeParentRemoved {
            scope: self.id.clone(),
            parent: parent.clone(),
        })
    }

    /// What creating it raises.
    pub fn created(&self) -> ScopeCreated {
        ScopeCreated {
            scope: self.id.clone(),
            parents: self.parents.iter().cloned().collect(),
            open_grants: self.open_grants,
            name: self.name.clone(),
        }
    }
}

impl Aggregate for Scope {
    type Id = ScopeId;
    const KIND: &'static str = "scope";

    fn id(&self) -> ScopeId {
        self.id.clone()
    }

    /// The scope itself: Cedar's `in` is reflexive, and the scopes above it are reached
    /// through the stored parents, so a feed on any of them sees its changes (ADR-022).
    fn scopes(&self) -> Vec<ScopeId> {
        vec![self.id.clone()]
    }
}

/// Whether a member is a user, the service itself or a client certificate. The kind is
/// part of a membership's key, so no user id can claim a system principal's memberships
/// (ADR-033), and no certificate a user's of the same id (ADR-023).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberKind {
    /// A `User` principal.
    User,
    /// A `System` principal: the service itself, `<service>/<component>`.
    System,
    /// A caller that authenticated with a client certificate: `Certificate` in Cedar
    /// (ADR-023), keyed `certificate.<id>`.
    Certificate,
}

impl MemberKind {
    fn key(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
            Self::Certificate => "certificate",
        }
    }
}

/// A principal that can be a member of scopes: its [kind](MemberKind) and id.
///
/// Its `Display` form is the key its [`Membership`] is stored under: `user.<id>`,
/// `system.<id>` or `certificate.<id>` when the id is only ASCII letters, digits, `-` and
/// `_`, and `user=<hex>`, `system=<hex>` or `certificate=<hex>` (its UTF-8 bytes)
/// otherwise, so any principal id is a key every store accepts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawMember")]
pub struct Member {
    kind: MemberKind,
    id: String,
}

#[derive(Deserialize)]
struct RawMember {
    kind: MemberKind,
    id: String,
}

impl TryFrom<RawMember> for Member {
    type Error = DomainError;

    fn try_from(raw: RawMember) -> DomainResult<Self> {
        if raw.id.is_empty() {
            return Err(DomainError::invalid("a member's id must not be empty"));
        }
        Ok(Self {
            kind: raw.kind,
            id: raw.id,
        })
    }
}

impl Member {
    /// The user `id`. An empty id is refused when it is stored or loaded.
    pub fn user(id: impl Into<String>) -> Self {
        Self {
            kind: MemberKind::User,
            id: id.into(),
        }
    }

    /// The system principal `<service>/<component>`, as
    /// [`Principal::system`](super::Principal::system) makes it.
    pub fn system(service: &str, component: &str) -> Self {
        Self {
            kind: MemberKind::System,
            id: format!("{service}/{component}"),
        }
    }

    /// The machine certificate `id`
    /// ([`PrincipalKind::Certificate`]), never the
    /// user `id`.
    pub fn certificate(id: impl Into<String>) -> Self {
        Self {
            kind: MemberKind::Certificate,
            id: id.into(),
        }
    }

    /// The member `principal` is, by its kind: a machine certificate never gets the
    /// same-id user's memberships, while a user who authenticated with a certificate a
    /// listed CA issued is that user (ADR-023 Decisions 6).
    pub fn of(principal: &Principal) -> Self {
        Self {
            kind: match principal.kind() {
                PrincipalKind::System => MemberKind::System,
                PrincipalKind::Certificate => MemberKind::Certificate,
                PrincipalKind::User => MemberKind::User,
            },
            id: principal.id().to_string(),
        }
    }

    pub fn kind(&self) -> MemberKind {
        self.kind
    }

    /// The principal's id.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl fmt::Display for Member {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plain = self
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        if plain && !self.id.is_empty() {
            write!(f, "{}.{}", self.kind.key(), self.id)
        } else {
            write!(f, "{}=", self.kind.key())?;
            self.id.bytes().try_for_each(|byte| write!(f, "{byte:02x}"))
        }
    }
}

/// The scopes one principal is a direct member of, stored under its [`Member`] key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    member: Member,
    #[serde(default)]
    scopes: BTreeSet<ScopeId>,
}

impl Membership {
    /// A member of no scope yet.
    pub fn new(member: Member) -> Self {
        Self {
            member,
            scopes: BTreeSet::new(),
        }
    }

    pub fn member(&self) -> &Member {
        &self.member
    }

    /// The scopes it is a direct member of.
    pub fn scopes(&self) -> &BTreeSet<ScopeId> {
        &self.scopes
    }

    /// Whether it is a direct member of `scope`.
    pub fn is_member_of(&self, scope: &ScopeId) -> bool {
        self.scopes.contains(scope)
    }

    /// Join `scope`: `None` when it was a member already.
    pub fn join(&mut self, scope: ScopeId) -> Option<MemberAdded> {
        self.scopes.insert(scope.clone()).then(|| MemberAdded {
            scope,
            member: self.member.clone(),
        })
    }

    /// Leave `scope`: `None` when it was not a member.
    pub fn leave(&mut self, scope: &ScopeId) -> Option<MemberRemoved> {
        self.scopes.remove(scope).then(|| MemberRemoved {
            scope: scope.clone(),
            member: self.member.clone(),
        })
    }
}

impl Aggregate for Membership {
    type Id = Member;
    const KIND: &'static str = "membership";

    fn id(&self) -> Member {
        self.member.clone()
    }

    /// The scopes the member belongs to, as [`Membership::scopes`] (the inherent method
    /// a call on a `Membership` resolves to) lists them (ADR-022).
    fn scopes(&self) -> Vec<ScopeId> {
        self.scopes.iter().cloned().collect()
    }
}

/// `scope.created`: a scope was created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopeCreated {
    pub scope: ScopeId,
    pub parents: Vec<ScopeId>,
    pub open_grants: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `scope.parent_added`: `scope` was nested in `parent`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopeParentAdded {
    pub scope: ScopeId,
    pub parent: ScopeId,
}

/// `scope.parent_removed`: `scope` was taken out of `parent`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopeParentRemoved {
    pub scope: ScopeId,
    pub parent: ScopeId,
}

/// `scope.deleted`: a scope without children or members was deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopeDeleted {
    pub scope: ScopeId,
}

/// `scope.member_added`: `member` became a direct member of `scope`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemberAdded {
    pub scope: ScopeId,
    pub member: Member,
}

/// `scope.member_removed`: `member` is no longer a direct member of `scope`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemberRemoved {
    pub scope: ScopeId,
    pub member: Member,
}

/// `scope.merged`: the scope `from` was merged into `into`. Its child scopes and members
/// moved to `into`, and `from` was removed with this event, which stands in for
/// `scope.deleted` for it: a consumer of `scope.deleted` handles this one too.
///
/// The lists hold what the run that completed the merge moved. When an earlier run was
/// interrupted, what it had moved already raised its own `scope.parent_*` and
/// `scope.member_*` events, and is not listed again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopesMerged {
    pub from: ScopeId,
    pub into: ScopeId,
    pub moved_children: Vec<ScopeId>,
    pub moved_members: Vec<Member>,
}

macro_rules! named {
    ($($event:ty => $name:literal),* $(,)?) => {
        $(impl DomainEvent for $event {
            fn name(&self) -> &str {
                $name
            }
        })*
    };
}

named! {
    ScopeCreated => "scope.created",
    ScopeParentAdded => "scope.parent_added",
    ScopeParentRemoved => "scope.parent_removed",
    ScopeDeleted => "scope.deleted",
    MemberAdded => "scope.member_added",
    MemberRemoved => "scope.member_removed",
    ScopesMerged => "scope.merged",
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    #[test]
    fn scopes_and_memberships_say_where_they_sit_for_feeds() {
        let scope = Scope::new(id("acme.eu")).with_parent(id("acme"));
        assert_eq!(Aggregate::scopes(&scope), [id("acme.eu")], "itself");

        let mut membership = Membership::new(Member::user("u-1"));
        assert!(Aggregate::scopes(&membership).is_empty());
        membership.join(id("globex"));
        membership.join(id("acme"));
        assert_eq!(Aggregate::scopes(&membership), [id("acme"), id("globex")]);
        // The inherent method a call resolves to says the same.
        let inherent: Vec<ScopeId> = membership.scopes().iter().cloned().collect();
        assert_eq!(inherent, Aggregate::scopes(&membership));
    }

    #[test]
    fn scope_ids_are_checked_when_made_and_when_loaded() {
        for good in ["acme", "acme.sales", "a-b_c", "A1", &"x".repeat(128)] {
            assert!(ScopeId::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".acme",
            "acme.",
            "a/b",
            "a b",
            "a:b",
            "ä",
            &"x".repeat(129),
        ] {
            assert!(ScopeId::new(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<Scope>(json!({ "id": "a/b" })).is_err());
        assert!(serde_json::from_value::<Scope>(json!({ "id": "a", "parents": ["b c"] })).is_err());
    }

    #[test]
    fn a_scope_round_trips_and_a_bare_one_loads() {
        let scope = Scope::new(id("sales"))
            .with_parent(id("acme"))
            .with_open_grants(true)
            .with_name("Sales");
        let document = serde_json::to_value(&scope).unwrap();
        assert_eq!(
            document,
            json!({ "id": "sales", "parents": ["acme"], "open_grants": true, "name": "Sales" })
        );
        assert_eq!(serde_json::from_value::<Scope>(document).unwrap(), scope);
        let bare: Scope = serde_json::from_value(json!({ "id": "acme" })).unwrap();
        assert_eq!(bare, Scope::new(id("acme")));
        assert!(bare.is_root() && !bare.open_grants() && bare.name().is_none());
    }

    #[test]
    fn parents_change_once_and_never_to_itself() {
        let mut scope = Scope::new(id("sales"));
        assert_eq!(
            scope.add_parent(id("acme")).unwrap(),
            Some(ScopeParentAdded {
                scope: id("sales"),
                parent: id("acme")
            })
        );
        assert_eq!(scope.add_parent(id("acme")).unwrap(), None);
        assert!(matches!(
            scope.add_parent(id("sales")),
            Err(DomainError::Conflict { .. })
        ));
        assert!(scope.remove_parent(&id("acme")).is_some());
        assert!(scope.remove_parent(&id("acme")).is_none());
        assert!(scope.is_root());
    }

    #[test]
    fn member_keys_tell_users_from_systems_and_suit_every_store() {
        assert_eq!(Member::user("u-1").to_string(), "user.u-1");
        assert_eq!(
            Member::system("my-notes", "tasks").to_string(),
            "system=6d792d6e6f7465732f7461736b73"
        );
        // A user whose id is the system principal's never shares its key.
        assert_ne!(
            Member::user("my-notes/tasks").to_string(),
            Member::system("my-notes", "tasks").to_string()
        );
        assert_eq!(
            Member::user("auth0|42").to_string(),
            "user=61757468307c3432"
        );
        assert_eq!(Member::user("a.b").to_string(), "user=612e62");
        let system = Principal::system("my-notes", "tasks");
        assert_eq!(Member::of(&system), Member::system("my-notes", "tasks"));
        assert_eq!(
            Member::of(&Principal::builder("u-1").build()),
            Member::user("u-1")
        );
        assert!(serde_json::from_value::<Member>(json!({ "kind": "user", "id": "" })).is_err());
    }

    #[test]
    fn a_certificate_member_is_never_the_user_of_its_id() {
        use crate::domain::{CredentialDescriptor, CredentialKind};

        assert_eq!(
            Member::certificate("admin").to_string(),
            "certificate.admin"
        );
        assert_eq!(Member::certificate("a.b").to_string(), "certificate=612e62");
        assert_ne!(Member::certificate("admin"), Member::user("admin"));
        assert_ne!(
            Member::certificate("admin").to_string(),
            Member::user("admin").to_string()
        );

        let certificate = Principal::builder("admin")
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert_eq!(Member::of(&certificate), Member::certificate("admin"));
        assert_eq!(Member::of(&certificate).kind(), MemberKind::Certificate);
        // A user's certificate is the user (ADR-023 Decisions 6).
        let users = Principal::builder("admin")
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert_eq!(Member::of(&users), Member::user("admin"));
        let token = Principal::builder("admin")
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken));
        assert_eq!(Member::of(&token), Member::user("admin"));

        let json = serde_json::to_value(Member::certificate("admin")).unwrap();
        assert_eq!(json, json!({ "kind": "certificate", "id": "admin" }));
        assert_eq!(
            serde_json::from_value::<Member>(json).unwrap(),
            Member::certificate("admin")
        );
    }

    #[test]
    fn a_membership_joins_and_leaves_once_and_round_trips() {
        let mut membership = Membership::new(Member::user("u-1"));
        assert_eq!(
            membership.join(id("sales")),
            Some(MemberAdded {
                scope: id("sales"),
                member: Member::user("u-1")
            })
        );
        assert!(membership.join(id("sales")).is_none());
        assert!(membership.is_member_of(&id("sales")));
        let document = serde_json::to_value(&membership).unwrap();
        assert_eq!(
            document,
            json!({ "member": { "kind": "user", "id": "u-1" }, "scopes": ["sales"] })
        );
        assert_eq!(
            serde_json::from_value::<Membership>(document).unwrap(),
            membership
        );
        assert!(membership.leave(&id("sales")).is_some());
        assert!(membership.leave(&id("sales")).is_none());
        assert_eq!(membership.id().to_string(), "user.u-1");
    }

    #[test]
    fn events_are_named_and_carry_their_ids() {
        let scope = Scope::new(id("sales")).with_parent(id("acme"));
        let created = scope.created();
        assert_eq!(created.name(), "scope.created");
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            json!({ "scope": "sales", "parents": ["acme"], "open_grants": false })
        );
        let added = MemberAdded {
            scope: id("sales"),
            member: Member::user("u-1"),
        };
        assert_eq!(added.name(), "scope.member_added");
        assert_eq!(
            serde_json::to_value(&added).unwrap(),
            json!({ "scope": "sales", "member": { "kind": "user", "id": "u-1" } })
        );
        assert_eq!(ScopeDeleted { scope: id("x") }.name(), "scope.deleted");
    }
}
