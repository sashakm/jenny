//! Delegable templates and their stored links in the authorizer's snapshot, and the
//! policies that name a scope (ADR-025).
//!
//! See [Delegation](super#delegation) in the authorizer's documentation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;

use async_trait::async_trait;
use cedar_policy as cedar;

use jenny_core::domain::policy_link::{DelegableTemplate, Grantee, PolicyLink};
use jenny_core::domain::scope::{MemberKind, ScopeId};
use jenny_core::domain::{DomainError, DomainResult};
use jenny_core::port::{DelegableTemplates, PolicyReference, ScopePolicies};
use tracing::error;

use super::scopes::ScopeIndex;
use super::{
    CERTIFICATE_TYPE, CedarAuthorizer, PRINCIPAL_TYPE, PolicyError, SCOPE_TYPE, SYSTEM_TYPE,
    Snapshot,
};

/// The annotation that makes a template delegable: `@delegable`, without a value.
pub const DELEGABLE_ANNOTATION: &str = "delegable";

/// The annotation whose value a delegate is shown with a delegable template.
pub const DESCRIPTION_ANNOTATION: &str = "description";

/// Whether `template` is delegable: annotated `@delegable`. That it is a `permit` with
/// `resource in ?resource` was checked when it loaded ([`check_delegable`]).
pub(super) fn is_delegable(template: &cedar::Template) -> bool {
    template.annotation(DELEGABLE_ANNOTATION).is_some()
}

fn has_principal_slot(template: &cedar::Template) -> bool {
    template
        .slots()
        .any(|slot| *slot == cedar::SlotId::principal())
}

/// Fails when a template annotated `@delegable` is not a `permit` whose head constrains
/// `resource in ?resource` (`resource is T in ?resource` too), when `@delegable` carries a
/// value, or when a static policy is annotated with it. Read from Cedar's head
/// constraints, never from the text.
pub(super) fn check_delegable(
    policies: &cedar::PolicySet,
    origin: &str,
) -> Result<(), PolicyError> {
    let refused = |id: &cedar::PolicyId, why: &str| PolicyError::Policies {
        origin: origin.to_string(),
        detail: format!("`{id}` is annotated `@{DELEGABLE_ANNOTATION}`, but {why}"),
    };
    for template in policies.templates() {
        let Some(value) = template.annotation(DELEGABLE_ANNOTATION) else {
            continue;
        };
        if !value.is_empty() {
            return Err(refused(
                template.id(),
                "the annotation takes no value: write `@delegable`",
            ));
        }
        if template.effect() != cedar::Effect::Permit {
            return Err(refused(
                template.id(),
                "only a `permit` can be delegable: dropping a linked `forbid` would widen access",
            ));
        }
        match template.resource_constraint() {
            cedar::TemplateResourceConstraint::In(None)
            | cedar::TemplateResourceConstraint::IsIn(_, None) => {}
            _ => {
                return Err(refused(
                    template.id(),
                    "its head does not constrain `resource in ?resource`, so a link could grant \
                     outside the delegate's scope",
                ));
            }
        }
    }
    if let Some(policy) = policies
        .policies()
        .find(|policy| policy.annotation(DELEGABLE_ANNOTATION).is_some())
    {
        return Err(refused(
            policy.id(),
            "it is not a template: only a template with `resource in ?resource` can be linked",
        ));
    }
    Ok(())
}

impl Snapshot {
    /// The delegable templates in force.
    pub(super) fn delegable_templates(&self) -> Vec<DelegableTemplate> {
        self.base
            .templates()
            .filter(|template| is_delegable(template))
            .map(|template| DelegableTemplate {
                id: template.id().to_string(),
                description: template
                    .annotation(DESCRIPTION_ANNOTATION)
                    .map(ToOwned::to_owned),
                text: template.to_string(),
                principal_slot: has_principal_slot(template),
            })
            .collect()
    }

    /// Make `policies` the static policies and templates, plus every stored link that is
    /// still valid. Returns the links left out, each with the reason.
    ///
    /// Each link is checked on its own, so one bad link never keeps the others out. With
    /// a schema, the linked set is validated, and a link that fails is left out too.
    pub(super) fn relink(&mut self) -> BTreeMap<String, String> {
        let mut policies = self.base.clone();
        let mut dropped = BTreeMap::new();
        let Some(index) = self.scopes.clone() else {
            self.policies = policies;
            return dropped;
        };
        let mut linked = HashSet::new();
        for link in &index.links {
            match self.link(&mut policies, &index, link) {
                Ok(()) => {
                    linked.insert(link.id().to_string());
                }
                Err(reason) => {
                    dropped.insert(link.id().to_string(), reason);
                }
            }
        }
        if !linked.is_empty()
            && let Some(schema) = self.schema()
        {
            let result = cedar::Validator::new(schema.clone())
                .validate(&policies, cedar::ValidationMode::Strict);
            let mut failing = BTreeMap::new();
            for error in result.validation_errors() {
                let id = error.policy_id().to_string();
                if linked.contains(&id) {
                    failing.entry(id).or_insert_with(|| error.to_string());
                }
            }
            for (id, reason) in failing {
                let _ = policies.unlink(cedar::PolicyId::new(&id));
                dropped.insert(
                    id,
                    format!("it does not validate against the schema: {reason}"),
                );
            }
        }
        self.policies = policies;
        dropped
    }

    /// Link `link` into `policies`, or say why it is not applied.
    fn link(
        &self,
        policies: &mut cedar::PolicySet,
        index: &ScopeIndex,
        link: &PolicyLink,
    ) -> Result<(), String> {
        let template = self
            .base
            .template(&cedar::PolicyId::new(link.template()))
            .filter(|template| is_delegable(template))
            .ok_or_else(|| {
                format!(
                    "its template `{}` is gone or no longer delegable",
                    link.template()
                )
            })?;
        let scope = link.scope().as_str();
        if !index.parents.contains_key(scope) {
            return Err(format!("its scope `{scope}` is gone"));
        }
        let resource = link.resource().as_str();
        if !index.parents.contains_key(resource) || !index.ancestors([resource]).contains(scope) {
            return Err(format!(
                "its resource scope `{resource}` is gone, or no longer `{scope}` or nested in it"
            ));
        }
        let mut slots =
            HashMap::from([(cedar::SlotId::resource(), self.uid(SCOPE_TYPE, resource)?)]);
        match (link.principal(), has_principal_slot(template)) {
            (None, false) => {}
            (Some(principal), true) => {
                if !index.open_grants.contains(scope) && !inside(index, principal, scope) {
                    return Err(format!(
                        "its principal ({principal}) is no longer a member of scope `{scope}`, \
                         nor a scope nested in it"
                    ));
                }
                let uid = match principal {
                    Grantee::Member(member) => match member.kind() {
                        MemberKind::User => self.uid(PRINCIPAL_TYPE, member.id())?,
                        MemberKind::System => self.uid(SYSTEM_TYPE, member.id())?,
                        MemberKind::Certificate => self.uid(CERTIFICATE_TYPE, member.id())?,
                    },
                    Grantee::Scope(grantee) => self.uid(SCOPE_TYPE, grantee.as_str())?,
                };
                slots.insert(cedar::SlotId::principal(), uid);
            }
            (None, true) => {
                return Err(format!(
                    "its template `{}` now grants to `?principal`, which the link does not fill",
                    link.template()
                ));
            }
            (Some(_), false) => {
                return Err(format!(
                    "its template `{}` no longer has a `?principal` slot",
                    link.template()
                ));
            }
        }
        policies
            .link(
                cedar::PolicyId::new(link.template()),
                cedar::PolicyId::new(link.id().as_str()),
                slots,
            )
            .map_err(|e| format!("Cedar refused it: {e}"))
    }
}

/// Whether `principal` is a member of `scope` (directly or through a nested scope), or a
/// scope nested in it.
fn inside(index: &ScopeIndex, principal: &Grantee, scope: &str) -> bool {
    match principal {
        Grantee::Member(member) => index.memberships.get(member).is_some_and(|direct| {
            index
                .ancestors(direct.iter().map(String::as_str))
                .contains(scope)
        }),
        Grantee::Scope(grantee) => {
            index.parents.contains_key(grantee.as_str())
                && index.ancestors([grantee.as_str()]).contains(scope)
        }
    }
}

/// What the [delegation use cases](jenny_core::delegation::Delegation) may link: the
/// delegable templates of the snapshot in force.
#[async_trait]
impl DelegableTemplates for CedarAuthorizer {
    async fn delegable_templates(&self) -> Vec<DelegableTemplate> {
        self.current.load().delegable_templates()
    }
}

/// The entity literals of `template`, anywhere in its head and conditions, read through
/// Cedar's API: a link of it (with throwaway slot values) has the template's condition,
/// whose literals [`cedar::Policy::entity_literals`] lists. Fails when the link cannot
/// be made, so no template is ever taken to name nothing because it could not be read.
fn template_literals(template: &cedar::Template) -> Result<Vec<cedar::EntityUid>, String> {
    let placeholder = |slot: &str| {
        cedar::EntityUid::from_type_name_and_id(
            cedar::EntityTypeName::from_str("JennySlot").expect("a valid type name"),
            cedar::EntityId::new(slot),
        )
    };
    let slots: HashMap<cedar::SlotId, cedar::EntityUid> = template
        .slots()
        .map(|slot| (slot.clone(), placeholder(&slot.to_string())))
        .collect();
    let placeholders: HashSet<cedar::EntityUid> = slots.values().cloned().collect();
    // The set holds only this template, so an id derived from its own cannot collide.
    let mut set = cedar::PolicySet::new();
    let link = cedar::PolicyId::new(format!("{}#literals", template.id()));
    let unreadable =
        |e: &dyn std::fmt::Display| format!("the literals of template `{}`: {e}", template.id());
    set.add_template(template.clone())
        .map_err(|e| unreadable(&e))?;
    set.link(template.id().clone(), link.clone(), slots)
        .map_err(|e| unreadable(&e))?;
    let policy = set
        .policy(&link)
        .ok_or_else(|| unreadable(&"the link is missing"))?;
    Ok(policy
        .entity_literals()
        .into_iter()
        .filter(|uid| !placeholders.contains(uid))
        .collect())
}

impl Snapshot {
    /// The policies, templates and links in force that name one of `scopes`.
    pub(super) fn policies_naming(
        &self,
        scopes: &BTreeSet<ScopeId>,
    ) -> Result<Vec<PolicyReference>, String> {
        let wanted: HashMap<cedar::EntityUid, &ScopeId> = scopes
            .iter()
            .filter_map(|scope| Some((self.uid(SCOPE_TYPE, scope.as_str()).ok()?, scope)))
            .collect();
        let mut found = BTreeSet::new();
        let mut note = |policy: &cedar::PolicyId, forbid: bool, uid: &cedar::EntityUid| {
            if let Some(scope) = wanted.get(uid) {
                found.insert(PolicyReference {
                    policy: policy.to_string(),
                    scope: (*scope).clone(),
                    forbid,
                });
            }
        };
        for policy in self.policies.policies() {
            let forbid = policy.effect() == cedar::Effect::Forbid;
            for uid in policy.entity_literals() {
                note(policy.id(), forbid, &uid);
            }
            // A link's slot values are not in its condition.
            for uid in policy.template_links().unwrap_or_default().values() {
                note(policy.id(), forbid, uid);
            }
        }
        for template in self.base.templates() {
            let forbid = template.effect() == cedar::Effect::Forbid;
            for uid in template_literals(template)? {
                note(template.id(), forbid, &uid);
            }
        }
        Ok(found.into_iter().collect())
    }
}

/// What a [merge](jenny_core::scopes::ScopeAdmin::merge) asks before it runs: which
/// policies, templates and links in force name which scopes.
#[async_trait]
impl ScopePolicies for CedarAuthorizer {
    async fn policies_naming(
        &self,
        scopes: &BTreeSet<ScopeId>,
    ) -> DomainResult<Vec<PolicyReference>> {
        self.current
            .load()
            .policies_naming(scopes)
            .map_err(|reason| {
                error!("could not tell which policies name a scope: {reason}");
                DomainError::internal(format!(
                    "could not tell which policies name a scope: {reason}"
                ))
            })
    }
}
