//! Where a team sits, and the resource Cedar is asked about: the one step a scoped
//! service must not forget.
//!
//! Tenants are root scopes and teams are scopes nested in exactly one tenant (ADR-025).
//! Every use case asks Cedar about its resource *inside its team's scope*
//! ([`resource`]): Cedar then sees the ticket `in` the team and, as jenny completes each
//! stored scope with its parents, in the tenant above. That is what a signed key scoped
//! to the tenant is tested against (ADR-023), and what `resource in Scope::"…"` would
//! test in a policy. A resource left out of its scope is in no scope at all.
//!
//! The policies also need the team and tenant as values, to say "the caller is a member
//! of *this* resource's tenant" without naming one: Cedar's `in` needs something to test
//! against. So the resource carries them as the attributes `team` and `tenant`
//! (`policies/schema.cedarschema`). They are read from the stored scopes on every
//! request, never from the request, so a caller cannot borrow another team's rights by
//! naming it.
//!
//! A tenant's admins are the members of one more scope, `<tenant>.admins`, nested in the
//! tenant but no team ([`ADMINS`]): the resource names it as the attribute `admins`.
//! Being an admin is a membership the operator grants per tenant, not a role a token
//! carries, so an agent of one team whose token happens to say `TenantAdmin` is no
//! admin of anything.
//!
//! A ticket is found before it is authorized, so an id that names no ticket answers
//! 404 to anyone, and one that does answers 403 to whom it is not for. Ticket ids are
//! random UUIDs: that tells a caller nothing they could not have guessed.

use jenny::domain::scope::SCOPE_KIND;
use jenny::domain::{Scope, ScopeId};
use jenny::{AccessRequest, Context, DomainError, DomainResult, Resource, Store};
use serde_json::{Value, json};

use crate::domain::port::Scopes;

/// The Cedar type of a ticket.
pub const TICKET: &str = "Ticket";
/// The Cedar type of a team's tickets as a whole: what listing them asks about.
pub const TICKETS: &str = "Tickets";
/// The Cedar type of an agent.
pub const AGENT: &str = "Agent";
/// The Cedar type of a team's agents as a whole.
pub const AGENTS: &str = "Agents";

/// The last segment of a tenant's admin scope: `acme.admins` holds acme's admins. It is
/// never a team.
pub const ADMINS: &str = "admins";

/// The actions, as `policies/schema.cedarschema` declares them.
pub mod action {
    pub const OPEN: &str = "ticket.open";
    pub const READ: &str = "ticket.read";
    pub const LIST: &str = "ticket.list";
    pub const UPDATE: &str = "ticket.update";
    pub const COMMENT: &str = "ticket.comment";
    pub const ESCALATE: &str = "ticket.escalate";
    pub const RESOLVE: &str = "ticket.resolve";
    pub const ATTACH: &str = "ticket.attach";
    pub const NOTIFY: &str = "ticket.notify";
    pub const MANAGE_AGENT: &str = "agent.manage";
    pub const LIST_AGENTS: &str = "agent.list";
}

/// Where a scope sits, as the policies see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// The scope itself.
    pub team: ScopeId,
    /// Its tenant: the root above it.
    pub tenant: ScopeId,
    /// Whether it is a team: it exists, and is nested directly in a tenant.
    pub is_team: bool,
}

impl Placement {
    /// The scope whose members administer the tenant: `<tenant>.admins`.
    pub fn admins(&self) -> String {
        format!("{}.{ADMINS}", self.tenant)
    }

    /// A scope that does not exist, or is no team: its own tenant, so no one is a
    /// member of its tenant but a member of it, and a scope that does not exist has no
    /// members. Cedar refuses everyone, so nothing is learnt about scopes one may not
    /// see.
    fn nowhere(scope: &ScopeId) -> Self {
        Self {
            team: scope.clone(),
            tenant: scope.clone(),
            is_team: false,
        }
    }
}

/// Where `team` sits: its tenant, and whether it is a team at all.
///
/// A team has exactly one parent, a root scope, and is not the tenant's admin scope.
/// Read on every request: a team moved to
/// another tenant (`PUT /j/scopes/{id}/parents`) takes its tickets with it at once.
pub async fn place(scopes: &dyn Scopes, team: &ScopeId) -> DomainResult<Placement> {
    let Some(found) = Store::<Scope>::find(scopes, team).await? else {
        return Ok(Placement::nowhere(team));
    };
    let mut parents = found.parents().iter();
    let (Some(tenant), None) = (parents.next(), parents.next()) else {
        return Ok(Placement::nowhere(team));
    };
    match Store::<Scope>::find(scopes, tenant).await? {
        Some(root) if root.is_root() && team.as_str() != format!("{tenant}.{ADMINS}") => {
            Ok(Placement {
                team: team.clone(),
                tenant: tenant.clone(),
                is_team: true,
            })
        }
        _ => Ok(Placement::nowhere(team)),
    }
}

// ANCHOR: resource
/// The resource `kind` `id`, inside its team.
///
/// **This is the line.** `within(Scope team)` puts the resource in its team's scope;
/// jenny adds the tenant above it from the stored scopes. The attributes give the
/// policies the team, the tenant and the tenant's admin scope as entities.
pub fn resource(kind: &str, id: &str, placement: &Placement) -> Resource {
    Resource::new(kind, id)
        .within(Resource::new(SCOPE_KIND, &placement.team))
        .with_attribute("team", entity(placement.team.as_str()))
        .with_attribute("tenant", entity(placement.tenant.as_str()))
        .with_attribute("admins", entity(&placement.admins()))
}
// ANCHOR_END: resource

/// A `Scope` entity reference, in Cedar's JSON form.
fn entity(scope: &str) -> Value {
    json!({ "__entity": { "type": SCOPE_KIND, "id": scope } })
}

// ANCHOR: authorize
/// Ask Cedar whether the caller may `action` the `kind` `id` in `team`, and answer where
/// the team is.
pub async fn authorize(
    scopes: &dyn Scopes,
    action: &str,
    kind: &str,
    id: &str,
    team: &ScopeId,
    cx: &Context,
) -> DomainResult<Placement> {
    let placement = place(scopes, team).await?;
    cx.authorize(&AccessRequest::new(action, resource(kind, id, &placement)))
        .await?;
    Ok(placement)
}
// ANCHOR_END: authorize

/// [`authorize`] for what names a team in its path (opening, listing, registering an
/// agent): it must be a team, which is said only once Cedar has allowed the request.
///
/// Team ids are lower-case: scope ids are case-sensitive and the stores' text filters
/// are not (ADR-015), so with lower-case ids only, `team = acme.support` matches that
/// team's tickets and no others.
pub async fn authorize_in_team(
    scopes: &dyn Scopes,
    action: &str,
    kind: &str,
    id: &str,
    team: &ScopeId,
    cx: &Context,
) -> DomainResult<()> {
    if team.as_str().bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(DomainError::invalid(format!(
            "`{team}` is not a team: team ids are lower-case"
        )));
    }
    let placement = authorize(scopes, action, kind, id, team, cx).await?;
    if !placement.is_team {
        return Err(DomainError::invalid(format!(
            "`{team}` is not a team: a team is a scope nested directly in its tenant"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use jenny::domain::Membership;
    use jenny::memory::Memory;
    use jenny::port::StoreScopes;

    use super::*;

    fn sid(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    async fn tree() -> StoreScopes {
        let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
        for scope in [
            Scope::new(sid("acme")),
            Scope::new(sid("acme.support")).with_parent(sid("acme")),
            Scope::new(sid("acme.support.tier2")).with_parent(sid("acme.support")),
            Scope::new(sid("acme.admins")).with_parent(sid("acme")),
        ] {
            Store::<Scope>::insert(&scopes, scope).await.unwrap();
        }
        scopes
    }

    #[tokio::test]
    async fn a_team_is_nested_directly_in_its_tenant() {
        let scopes = tree().await;
        let team = place(&scopes, &sid("acme.support")).await.unwrap();
        assert_eq!(team.tenant, sid("acme"));
        assert!(team.is_team);
        for not_a_team in ["acme", "acme.support.tier2", "acme.admins", "nowhere"] {
            let placed = place(&scopes, &sid(not_a_team)).await.unwrap();
            assert!(!placed.is_team, "{not_a_team}");
            assert_eq!(placed.tenant, sid(not_a_team), "its own tenant");
        }
    }

    #[test]
    fn the_resource_is_inside_its_team_with_team_and_tenant_as_entities() {
        let placement = Placement {
            team: sid("acme.support"),
            tenant: sid("acme"),
            is_team: true,
        };
        let resource = resource(TICKET, "t-1", &placement);
        assert_eq!(resource.parents(), [Resource::new("Scope", "acme.support")]);
        assert_eq!(
            resource.attributes()["tenant"],
            json!({ "__entity": { "type": "Scope", "id": "acme" } })
        );
        assert_eq!(
            resource.attributes()["admins"],
            json!({ "__entity": { "type": "Scope", "id": "acme.admins" } })
        );
    }
}
