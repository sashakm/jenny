//! Links of delegable Cedar templates (ADR-025): what a delegate granted, to whom, and
//! where.
//!
//! An admin writes a Cedar template that says what may be granted, and marks it
//! `@delegable`. A delegate links it: names the template, the scope the grant applies to
//! (`?resource`) and, when the template has the slot, to whom (`?principal`). A
//! [`PolicyLink`] is that link, kept on a store like any aggregate, and turned into a
//! Cedar policy by the authorizer.
//!
//! ```cedar
//! @id("scope-reader")
//! @delegable
//! @description("Read everything in a scope")
//! permit (principal in ?principal, action == Action::"read", resource in ?resource);
//! ```
//!
//! ```
//! use jenny_core::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
//! use jenny_core::domain::scope::{Member, ScopeId};
//!
//! let sales = ScopeId::new("acme.sales")?;
//! let link = PolicyLink::new(
//!     PolicyLinkId::generate(),
//!     "scope-reader",
//!     sales.clone(),
//!     sales.clone(),
//!     Some(Grantee::Member(Member::user("u-1"))),
//!     Member::user("delegate"),
//! )?;
//! assert_eq!(link.scope(), &sales);
//! # Ok::<(), jenny_core::domain::DomainError>(())
//! ```
//!
//! These are plain data. They are written through the use cases in
//! [`crate::delegation`], which ask Cedar first and refuse a link that would grant outside
//! the delegate's scope, and read through the [`PolicyLinks`](crate::port::PolicyLinks)
//! port.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::scope::{Member, MemberKind, ScopeId};
use super::{Aggregate, DomainError, DomainEvent, DomainResult};

/// The longest link id accepted.
pub const MAX_POLICY_LINK_ID_LENGTH: usize = 64;

/// The longest template id a link may name.
pub const MAX_TEMPLATE_ID_LENGTH: usize = 256;

/// A link's id: 1 to 64 ASCII letters, digits, `-` and `_`. It is also the id of the
/// Cedar policy the link becomes, so the authorizer's logs name the link that granted.
/// Stored data that breaks this fails to load.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PolicyLinkId(String);

impl PolicyLinkId {
    /// [`Invalid`](DomainError::Invalid) when `id` breaks the rules above.
    pub fn new(id: impl Into<String>) -> DomainResult<Self> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= MAX_POLICY_LINK_ID_LENGTH
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        if valid {
            Ok(Self(id))
        } else {
            Err(DomainError::invalid(format!(
                "`{id}` is not a policy link id: use 1 to {MAX_POLICY_LINK_ID_LENGTH} letters, \
                 digits, `-` and `_`"
            )))
        }
    }

    /// A new, random id: `link-<32 hex digits>`.
    pub fn generate() -> Self {
        Self(format!("link-{}", uuid::Uuid::new_v4().simple()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PolicyLinkId {
    type Error = DomainError;

    fn try_from(id: String) -> DomainResult<Self> {
        Self::new(id)
    }
}

impl From<PolicyLinkId> for String {
    fn from(id: PolicyLinkId) -> String {
        id.0
    }
}

impl fmt::Display for PolicyLinkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who a link grants to, filling the template's `?principal`: a principal
/// (`User::"<id>"`, `System::"<id>"`, `Certificate::"<id>"`) or a scope
/// (`Scope::"<id>"`, so every member of it).
///
/// In JSON, `{"kind": "user", "id": "u-1"}`, `{"kind": "system", "id": "my-notes/tasks"}`,
/// `{"kind": "certificate", "id": "billing-batch"}` or `{"kind": "scope", "id": "acme.sales"}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawGrantee", into = "RawGrantee")]
pub enum Grantee {
    /// A user, system or certificate principal.
    Member(Member),
    /// Every member of a scope, and of the scopes nested in it.
    Scope(ScopeId),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GranteeKind {
    User,
    System,
    Scope,
    Certificate,
}

#[derive(Serialize, Deserialize)]
struct RawGrantee {
    kind: GranteeKind,
    id: String,
}

impl TryFrom<RawGrantee> for Grantee {
    type Error = DomainError;

    fn try_from(raw: RawGrantee) -> DomainResult<Self> {
        Self::parse(raw.kind, raw.id)
    }
}

impl From<Grantee> for RawGrantee {
    fn from(grantee: Grantee) -> Self {
        match grantee {
            Grantee::Member(member) => RawGrantee {
                kind: match member.kind() {
                    MemberKind::User => GranteeKind::User,
                    MemberKind::System => GranteeKind::System,
                    MemberKind::Certificate => GranteeKind::Certificate,
                },
                id: member.id().to_string(),
            },
            Grantee::Scope(scope) => RawGrantee {
                kind: GranteeKind::Scope,
                id: scope.into(),
            },
        }
    }
}

impl Grantee {
    /// The user `id`.
    pub fn user(id: impl Into<String>) -> Self {
        Self::Member(Member::user(id))
    }

    fn parse(kind: GranteeKind, id: String) -> DomainResult<Self> {
        if id.is_empty() {
            return Err(DomainError::invalid("a grantee's id must not be empty"));
        }
        Ok(match kind {
            GranteeKind::User => Self::Member(Member::user(id)),
            GranteeKind::System => match id.split_once('/') {
                Some((service, component)) if !service.is_empty() && !component.is_empty() => {
                    Self::Member(Member::system(service, component))
                }
                _ => {
                    return Err(DomainError::invalid(
                        "a system grantee is `<service>/<component>`",
                    ));
                }
            },
            GranteeKind::Certificate => Self::Member(Member::certificate(id)),
            GranteeKind::Scope => Self::Scope(ScopeId::new(id)?),
        })
    }

    /// The principal, when it is one.
    pub fn member(&self) -> Option<&Member> {
        match self {
            Self::Member(member) => Some(member),
            Self::Scope(_) => None,
        }
    }

    /// The scope, when it is one.
    pub fn scope(&self) -> Option<&ScopeId> {
        match self {
            Self::Member(_) => None,
            Self::Scope(scope) => Some(scope),
        }
    }
}

impl fmt::Display for Grantee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Member(member) => match member.kind() {
                MemberKind::User => write!(f, "user {}", member.id()),
                MemberKind::System => write!(f, "system {}", member.id()),
                MemberKind::Certificate => write!(f, "certificate {}", member.id()),
            },
            Self::Scope(scope) => write!(f, "scope {scope}"),
        }
    }
}

/// A delegable template linked within a scope. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawPolicyLink")]
pub struct PolicyLink {
    id: PolicyLinkId,
    /// The `@id` of the template it links.
    template: String,
    /// The scope it belongs to: the one it was linked in, and counted against.
    scope: ScopeId,
    /// `?resource`: the scope itself or one nested in it.
    resource: ScopeId,
    /// `?principal`, when the template has that slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    principal: Option<Grantee>,
    /// Who linked it.
    created_by: Member,
}

#[derive(Deserialize)]
struct RawPolicyLink {
    id: PolicyLinkId,
    template: String,
    scope: ScopeId,
    resource: ScopeId,
    #[serde(default)]
    principal: Option<Grantee>,
    created_by: Member,
}

impl TryFrom<RawPolicyLink> for PolicyLink {
    type Error = DomainError;

    fn try_from(raw: RawPolicyLink) -> DomainResult<Self> {
        Self::new(
            raw.id,
            raw.template,
            raw.scope,
            raw.resource,
            raw.principal,
            raw.created_by,
        )
    }
}

impl PolicyLink {
    /// A link of `template` within `scope`, granting on `resource` to `principal`.
    /// [`Invalid`](DomainError::Invalid) for an empty or overlong template id; whether
    /// the rest is allowed is the [use case](crate::delegation::Delegation::link)'s to
    /// check.
    pub fn new(
        id: PolicyLinkId,
        template: impl Into<String>,
        scope: ScopeId,
        resource: ScopeId,
        principal: Option<Grantee>,
        created_by: Member,
    ) -> DomainResult<Self> {
        let template = template.into();
        if template.is_empty() || template.len() > MAX_TEMPLATE_ID_LENGTH {
            return Err(DomainError::invalid(format!(
                "a template id has 1 to {MAX_TEMPLATE_ID_LENGTH} characters"
            )));
        }
        Ok(Self {
            id,
            template,
            scope,
            resource,
            principal,
            created_by,
        })
    }

    pub fn id(&self) -> &PolicyLinkId {
        &self.id
    }

    /// The `@id` of the template it links.
    pub fn template(&self) -> &str {
        &self.template
    }

    /// The scope it belongs to.
    pub fn scope(&self) -> &ScopeId {
        &self.scope
    }

    /// `?resource`.
    pub fn resource(&self) -> &ScopeId {
        &self.resource
    }

    /// `?principal`, if the template has that slot.
    pub fn principal(&self) -> Option<&Grantee> {
        self.principal.as_ref()
    }

    /// Who linked it.
    pub fn created_by(&self) -> &Member {
        &self.created_by
    }

    /// Whether it names `scope`: as its own, as `?resource`, or as `?principal`.
    pub fn names_scope(&self, scope: &ScopeId) -> bool {
        &self.scope == scope
            || &self.resource == scope
            || self.principal.as_ref().and_then(Grantee::scope) == Some(scope)
    }

    /// Whether it grants to `member` by name.
    pub fn names_member(&self, member: &Member) -> bool {
        self.principal.as_ref().and_then(Grantee::member) == Some(member)
    }

    /// What linking it raises.
    pub fn linked(&self) -> PolicyLinked {
        PolicyLinked {
            id: self.id.clone(),
            template: self.template.clone(),
            scope: self.scope.clone(),
            resource: self.resource.clone(),
            principal: self.principal.clone(),
            created_by: self.created_by.clone(),
        }
    }

    /// What removing it raises.
    pub fn unlinked(&self) -> PolicyUnlinked {
        PolicyUnlinked {
            id: self.id.clone(),
            template: self.template.clone(),
            scope: self.scope.clone(),
        }
    }
}

impl Aggregate for PolicyLink {
    type Id = PolicyLinkId;
    const KIND: &'static str = "policy_link";

    fn id(&self) -> PolicyLinkId {
        self.id.clone()
    }

    /// The scope it was linked in, and counted against (ADR-022).
    fn scopes(&self) -> Vec<ScopeId> {
        vec![self.scope.clone()]
    }
}

/// A template a delegate may link: a `permit` annotated `@delegable` whose head
/// constrains `resource in ?resource`. What listing a scope's links shows of the policies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelegableTemplate {
    /// Its `@id`, which a link names.
    pub id: String,
    /// Its `@description`, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its Cedar text.
    pub text: String,
    /// Whether it has a `?principal` slot, which a link must then fill (and otherwise
    /// must not).
    pub principal_slot: bool,
}

/// `policy.linked`: a delegable template was linked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PolicyLinked {
    pub id: PolicyLinkId,
    pub template: String,
    pub scope: ScopeId,
    pub resource: ScopeId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<Grantee>,
    pub created_by: Member,
}

/// `policy.unlinked`: a link was removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PolicyUnlinked {
    pub id: PolicyLinkId,
    pub template: String,
    pub scope: ScopeId,
}

impl DomainEvent for PolicyLinked {
    fn name(&self) -> &str {
        "policy.linked"
    }
}

impl DomainEvent for PolicyUnlinked {
    fn name(&self) -> &str {
        "policy.unlinked"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    fn link(principal: Option<Grantee>) -> PolicyLink {
        PolicyLink::new(
            PolicyLinkId::new("link-1").unwrap(),
            "scope-reader",
            id("acme"),
            id("acme.sales"),
            principal,
            Member::user("delegate"),
        )
        .unwrap()
    }

    #[test]
    fn a_link_sits_in_the_scope_it_was_linked_in() {
        assert_eq!(Aggregate::scopes(&link(None)), [id("acme")]);
    }

    #[test]
    fn link_ids_are_checked_and_generated_ones_pass() {
        for good in ["link-1", "a_B-9", &"x".repeat(64)] {
            assert!(PolicyLinkId::new(good).is_ok(), "{good}");
        }
        for bad in ["", "a.b", "a/b", "a b", &"x".repeat(65)] {
            assert!(PolicyLinkId::new(bad).is_err(), "{bad}");
        }
        let generated = PolicyLinkId::generate();
        assert!(PolicyLinkId::new(generated.as_str()).is_ok());
        assert_ne!(generated, PolicyLinkId::generate());
    }

    #[test]
    fn grantees_round_trip_and_refuse_what_names_no_one() {
        for (grantee, document) in [
            (Grantee::user("u-1"), json!({ "kind": "user", "id": "u-1" })),
            (
                Grantee::Member(Member::system("my-notes", "tasks")),
                json!({ "kind": "system", "id": "my-notes/tasks" }),
            ),
            (
                Grantee::Scope(id("acme.sales")),
                json!({ "kind": "scope", "id": "acme.sales" }),
            ),
            (
                Grantee::Member(Member::certificate("u-1")),
                json!({ "kind": "certificate", "id": "u-1" }),
            ),
        ] {
            assert_eq!(serde_json::to_value(&grantee).unwrap(), document);
            assert_eq!(
                serde_json::from_value::<Grantee>(document).unwrap(),
                grantee
            );
        }
        for bad in [
            json!({ "kind": "user", "id": "" }),
            json!({ "kind": "certificate", "id": "" }),
            json!({ "kind": "system", "id": "tasks" }),
            json!({ "kind": "scope", "id": "a b" }),
            json!({ "kind": "role", "id": "Admin" }),
        ] {
            assert!(
                serde_json::from_value::<Grantee>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_link_round_trips_and_one_that_breaks_the_rules_does_not_load() {
        let link = link(Some(Grantee::user("u-1")));
        let document = serde_json::to_value(&link).unwrap();
        assert_eq!(
            document,
            json!({
                "id": "link-1", "template": "scope-reader", "scope": "acme",
                "resource": "acme.sales", "principal": { "kind": "user", "id": "u-1" },
                "created_by": { "kind": "user", "id": "delegate" }
            })
        );
        assert_eq!(
            serde_json::from_value::<PolicyLink>(document.clone()).unwrap(),
            link
        );
        let mut empty = document.clone();
        empty["template"] = json!("");
        assert!(serde_json::from_value::<PolicyLink>(empty).is_err());
        let mut bad_id = document;
        bad_id["id"] = json!("a.b");
        assert!(serde_json::from_value::<PolicyLink>(bad_id).is_err());
        let without = self::link(None);
        assert!(
            serde_json::to_value(&without)
                .unwrap()
                .get("principal")
                .is_none()
        );
    }

    #[test]
    fn a_link_knows_the_scopes_and_members_it_names() {
        let to_user = link(Some(Grantee::user("u-1")));
        assert!(to_user.names_scope(&id("acme")) && to_user.names_scope(&id("acme.sales")));
        assert!(!to_user.names_scope(&id("other")));
        assert!(to_user.names_member(&Member::user("u-1")));
        assert!(!to_user.names_member(&Member::user("u-2")));
        let to_scope = link(Some(Grantee::Scope(id("other"))));
        assert!(to_scope.names_scope(&id("other")));
        assert!(!to_scope.names_member(&Member::user("u-1")));
    }

    #[test]
    fn events_are_named_and_carry_the_link() {
        let link = link(Some(Grantee::Scope(id("acme.sales"))));
        let linked = link.linked();
        assert_eq!(linked.name(), "policy.linked");
        assert_eq!(
            serde_json::to_value(&linked).unwrap(),
            json!({
                "id": "link-1", "template": "scope-reader", "scope": "acme",
                "resource": "acme.sales", "principal": { "kind": "scope", "id": "acme.sales" },
                "created_by": { "kind": "user", "id": "delegate" }
            })
        );
        let unlinked = link.unlinked();
        assert_eq!(unlinked.name(), "policy.unlinked");
        assert_eq!(
            serde_json::to_value(&unlinked).unwrap(),
            json!({ "id": "link-1", "template": "scope-reader", "scope": "acme" })
        );
    }
}
