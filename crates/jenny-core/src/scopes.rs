//! Managing scopes and memberships (ADR-025): the [`ScopeAdmin`] use cases.
//!
//! Each asks Cedar first, through [`Context::authorize`], about an action on
//! `Scope::"<id>"`. jenny has no built-in notion of who administers a scope: the
//! service's policies say who may do what.
//!
//! | Use case | Action | Asked about |
//! |---|---|---|
//! | [`create`](ScopeAdmin::create) | `"create-scope"` | each parent; the new scope itself for a root scope (a tenant) |
//! | [`read`](ScopeAdmin::read) | `"read-scope"` | the scope |
//! | [`add_parent`](ScopeAdmin::add_parent), [`remove_parent`](ScopeAdmin::remove_parent), [`set_parents`](ScopeAdmin::set_parents) | `"update-scope"` | the scope, and each parent added or removed |
//! | [`delete`](ScopeAdmin::delete) | `"delete-scope"` | the scope |
//! | [`add_member`](ScopeAdmin::add_member) | `"add-member"` | the scope |
//! | [`remove_member`](ScopeAdmin::remove_member) | `"remove-member"` | the scope |
//! | [`merge`](ScopeAdmin::merge) | `"merge-scope"` | the scope merged, and the scope it is merged into |
//!
//! Re-parenting asks about the parent as well as the scope, because it moves the
//! scope's members and resources into or out of the parent: whoever administers only
//! the scope must not make its members members of another tenant, nor take its
//! resources out from under the parent's `forbid`s.
//!
//! ```cedar
//! // Admins manage everything; a scope's managers manage what is nested in it.
//! permit (principal in Role::"Admin", action, resource is Scope);
//! permit (
//!   principal in Role::"ScopeManager",
//!   action in [Action::"read-scope", Action::"add-member", Action::"remove-member"],
//!   resource in Scope::"acme"
//! );
//! ```
//!
//! ### Rules
//!
//! - Every write is versioned (ADR-012), and raises its event with it (ADR-016):
//!   `scope.created`, `scope.parent_added`, `scope.parent_removed`, `scope.deleted`,
//!   `scope.member_added`, `scope.member_removed`, `scope.merged`.
//! - A parent must exist. Adding one that would close a cycle, the scope itself
//!   included, is a [`Conflict`](DomainError::Conflict), and nothing is written. Two
//!   replicas adding the two halves of a cycle at once can still store one; the
//!   authorizer's snapshot refuses to load it (logged at `error`) and keeps the last
//!   good one until it is fixed.
//! - A scope with children or members cannot be deleted
//!   ([`Conflict`](DomainError::Conflict)), nor, with
//!   [`with_policy_links`](ScopeAdmin::with_policy_links), one that a policy link names
//!   (as its scope, its `?resource` or its `?principal`): a link left behind would grant
//!   again in a scope created later with the same id, by a delegate who never had a say
//!   in it.
//!   Resources name their scope themselves, so a delete cannot see them: a scope id
//!   deleted and created again adopts whatever still names it. Do not reuse ids.
//! - A change that changes nothing (joining a scope twice) writes and raises nothing.
//!
//! ### Merging
//!
//! [`merge`](ScopeAdmin::merge) moves scope A's child scopes and members to scope B and
//! removes A. Everything that was in A is then in B, as far as jenny's stores go. A merge
//! never rewrites a policy or a link: re-pointing one from A to B could grant A's
//! grantees B's resources, and "the union of A's and B's policies" is never what a merge
//! means (ADR-025). So it is refused, with a [`Conflict`](DomainError::Conflict) and
//! before anything is written, while
//!
//! - A and B are the same scope, or B is nested in A;
//! - a policy link names A, as its scope, its `?resource` or its `?principal`
//!   ([`with_policy_links`](ScopeAdmin::with_policy_links));
//! - a policy or template in force names `Scope::"A"` (the error lists their ids);
//! - a `forbid` names an ancestor P of A that is neither B nor an ancestor of B. A's
//!   subtree leaves P with the merge, and that `forbid` would silently stop covering it.
//!   A `permit` on P does not block a merge: losing it only takes access away.
//!
//! To prepare a merge: unlink the links that name A; edit the policy files that name
//! `Scope::"A"`; and nest B under the ancestors of A whose `forbid`s A relies on (or
//! change those policies). A's own parents are not carried over to B.
//!
//! Resources name their scope themselves ([`Resource::within`]), so jenny cannot move
//! them: a resource that still names A is in no scope once A is gone, and outside B. It
//! is the service's to migrate, for example on the `scope.merged` event. Until then, the
//! refusal above keeps every `forbid` that covered it through A's ancestors in force,
//! since B is under all of them.
//!
//! `Store` has no transaction across aggregates, so the writes are ordered to be safe to
//! run again: each child is re-parented, then each membership moved (each a versioned
//! save raising its own `scope.parent_*` or `scope.member_*` event), then A is removed with
//! `scope.merged`, which stands in for `scope.deleted` for A. A merge interrupted midway is
//! completed by running it again, with nothing it moved lost or duplicated. A concurrent
//! write to anything it moves, or to A, fails it with a
//! [`Conflict`](DomainError::Conflict); run it again. Just before removing A it checks
//! again for children, members, links and the refusals above; like
//! [`delete`](ScopeAdmin::delete), a member or child added to A between that check and
//! the removal is left in a scope that no longer exists.
//!
//! The policies checked are those in force in this replica's authorizer. The rule reads
//! which scopes a policy names, not how: a policy that names an ancestor of A or B only
//! negated (`unless { resource in Scope::"P" }`) is treated like any other. A `permit …
//! unless { resource in Scope::"P" }` with P above A can therefore grant A's subtree once
//! it leaves P, so review such policies before a merge.
//!
//! After every write, the [`ScopeListener`]s given to
//! [`with_listener`](ScopeAdmin::with_listener) are told, which is how this replica's
//! authorizer sees the change at once rather than at its next refresh.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde::Serialize;

use crate::domain::scope::{
    Member, MemberAdded, MemberRemoved, Membership, SCOPE_KIND, Scope, ScopeDeleted, ScopeId,
    ScopeParentAdded, ScopeParentRemoved, ScopesMerged,
};
use crate::domain::{DomainError, DomainResult};
use crate::port::events::Raised;
use crate::port::outbound::{AccessRequest, EventEnvelope, PublishError, Resource};
use crate::port::{
    Context, Events, Loaded, PolicyLinks, ScopeListener, ScopePolicies, Scopes, Store, StoreExt,
    Version,
};

/// The action [`ScopeAdmin::create`] asks about.
pub const CREATE_ACTION: &str = "create-scope";
/// The action [`ScopeAdmin::read`] asks about.
pub const READ_ACTION: &str = "read-scope";
/// The action re-parenting asks about.
pub const UPDATE_ACTION: &str = "update-scope";
/// The action [`ScopeAdmin::delete`] asks about.
pub const DELETE_ACTION: &str = "delete-scope";
/// The action [`ScopeAdmin::add_member`] asks about.
pub const ADD_MEMBER_ACTION: &str = "add-member";
/// The action [`ScopeAdmin::remove_member`] asks about.
pub const REMOVE_MEMBER_ACTION: &str = "remove-member";
/// The action [`ScopeAdmin::merge`] asks about, on both scopes.
pub const MERGE_ACTION: &str = "merge-scope";

/// A scope and its direct members, as [`ScopeAdmin::read`] answers.
#[derive(Clone, Debug, Serialize)]
pub struct ScopeView {
    #[serde(flatten)]
    pub scope: Scope,
    /// Its direct members.
    pub members: Vec<Member>,
    /// The version it was read at.
    #[serde(skip)]
    pub version: Version,
}

/// The scope use cases. See the [module documentation](self).
#[derive(Clone)]
pub struct ScopeAdmin {
    scopes: Arc<dyn Scopes>,
    events: Events,
    listeners: Vec<Arc<dyn ScopeListener>>,
    links: Option<Arc<dyn PolicyLinks>>,
    policies: Option<Arc<dyn ScopePolicies>>,
}

impl std::fmt::Debug for ScopeAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopeAdmin")
            .field("listeners", &self.listeners.len())
            .finish_non_exhaustive()
    }
}

/// `Scope::"<id>"`.
fn scope_resource(id: &ScopeId) -> Resource {
    Resource::new(SCOPE_KIND, id)
}

fn request(action: &str, id: &ScopeId) -> AccessRequest {
    AccessRequest::new(action, scope_resource(id))
}

/// An event that cannot be encoded is a bug in its `Serialize`.
fn encoding(error: PublishError) -> DomainError {
    DomainError::internal(format!("could not encode an event: {error}"))
}

/// What one re-parenting raised: the parents added, then those removed.
struct ParentChanges {
    added: Vec<ScopeParentAdded>,
    removed: Vec<ScopeParentRemoved>,
}

/// What moving one membership from one scope to another raised.
struct MemberMove {
    removed: Option<MemberRemoved>,
    added: Option<MemberAdded>,
}

impl Raised for MemberMove {
    fn envelopes(&self, cx: &Context) -> Result<Vec<EventEnvelope>, PublishError> {
        let mut all = self.removed.envelopes(cx)?;
        all.extend(self.added.envelopes(cx)?);
        Ok(all)
    }
}

/// A write that lost a race in a merge is a conflict: run the merge again.
fn raced(error: DomainError) -> DomainError {
    match error {
        DomainError::Stale { detail } | DomainError::Conflict { detail } => {
            DomainError::conflict(format!(
                "a concurrent write changed what the merge was moving ({detail}); run it again"
            ))
        }
        other => other,
    }
}

impl Raised for ParentChanges {
    fn envelopes(&self, cx: &Context) -> Result<Vec<EventEnvelope>, PublishError> {
        let mut all = self.added.envelopes(cx)?;
        all.extend(self.removed.envelopes(cx)?);
        Ok(all)
    }
}

impl ScopeAdmin {
    /// Use cases over `scopes`, raising their events through `events`.
    pub fn new(scopes: Arc<dyn Scopes>, events: Events) -> Self {
        Self {
            scopes,
            events,
            listeners: Vec::new(),
            links: None,
            policies: None,
        }
    }

    /// Refuse to delete a scope while a link in `links` names it (ADR-025). Give it the
    /// store the [delegation use cases](crate::delegation::Delegation) write to.
    pub fn with_policy_links(mut self, links: Arc<dyn PolicyLinks>) -> Self {
        self.links = Some(links);
        self
    }

    /// Ask `policies` which policies in force name a scope before merging it: Cedar's
    /// authorizer. Without, [`merge`](Self::merge) refuses to run.
    pub fn with_scope_policies(mut self, policies: Arc<dyn ScopePolicies>) -> Self {
        self.policies = Some(policies);
        self
    }

    /// Tell `listener` after every write.
    pub fn with_listener(mut self, listener: Arc<dyn ScopeListener>) -> Self {
        self.listeners.push(listener);
        self
    }

    /// The port underneath.
    pub fn scopes(&self) -> &Arc<dyn Scopes> {
        &self.scopes
    }

    async fn written(&self) {
        for listener in &self.listeners {
            listener.changed().await;
        }
    }

    /// Fails when a parent in `parents` does not exist.
    async fn require_parents<'a>(
        &self,
        parents: impl IntoIterator<Item = &'a ScopeId>,
    ) -> DomainResult<()> {
        let mut missing = Vec::new();
        for parent in parents {
            if Store::<Scope>::find(self.scopes.as_ref(), parent)
                .await?
                .is_none()
            {
                missing.push(parent.to_string());
            }
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(DomainError::invalid(format!(
                "no such parent scope: {}",
                missing.join(", ")
            )))
        }
    }

    /// Fails with a conflict when nesting `scope` in `parents` would close a cycle: when
    /// `scope` is one of them, or an ancestor of one.
    async fn refuse_cycles(
        &self,
        scope: &ScopeId,
        parents: impl IntoIterator<Item = &ScopeId>,
    ) -> DomainResult<()> {
        let mut seen = HashSet::new();
        let mut pending: Vec<ScopeId> = parents.into_iter().cloned().collect();
        while let Some(next) = pending.pop() {
            if &next == scope {
                return Err(DomainError::conflict(format!(
                    "scope {scope} cannot be nested in a scope nested in it: that would be \
                     a cycle"
                )));
            }
            if !seen.insert(next.clone()) {
                continue;
            }
            if let Some(found) = Store::<Scope>::find(self.scopes.as_ref(), &next).await? {
                pending.extend(found.parents().iter().cloned());
            }
        }
        Ok(())
    }
}

impl ScopeAdmin {
    /// Create `scope`, with the parents, `open_grants` and name it carries.
    ///
    /// Asks Cedar for `"create-scope"` on each parent, or on the new scope itself when it
    /// has none (a tenant). Every parent must exist ([`Invalid`](DomainError::Invalid)
    /// otherwise); a scope that exists already is a [`Conflict`](DomainError::Conflict).
    /// Raises `scope.created`.
    pub async fn create(&self, scope: Scope, cx: &Context) -> DomainResult<Loaded<Scope>> {
        if scope.is_root() {
            cx.authorize(&request(CREATE_ACTION, scope.id())).await?;
        }
        for parent in scope.parents() {
            cx.authorize(&request(CREATE_ACTION, parent)).await?;
        }
        if scope.parents().contains(scope.id()) {
            return Err(DomainError::conflict(format!(
                "scope {} cannot be its own parent",
                scope.id()
            )));
        }
        self.require_parents(scope.parents()).await?;
        let created = scope.created();
        let saved = StoreExt::<Scope>::add(self.scopes.as_ref(), scope, created)
            .raising(&self.events, cx)
            .await?;
        self.written().await;
        Ok(saved)
    }

    /// The scope `id` and its direct members. Asks Cedar for `"read-scope"` on it.
    pub async fn read(&self, id: &ScopeId, cx: &Context) -> DomainResult<ScopeView> {
        cx.authorize(&request(READ_ACTION, id)).await?;
        let loaded = StoreExt::<Scope>::load(self.scopes.as_ref(), id).await?;
        let members = self.scopes.members(id).await?;
        let version = loaded.version();
        Ok(ScopeView {
            scope: loaded.into_inner(),
            members,
            version,
        })
    }

    /// Nest `id` in `parent` as well. See [`set_parents`](Self::set_parents).
    pub async fn add_parent(
        &self,
        id: &ScopeId,
        parent: ScopeId,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Scope>> {
        cx.authorize(&request(UPDATE_ACTION, id)).await?;
        self.reparent(id, [parent].into(), BTreeSet::new(), expected, cx)
            .await
    }

    /// Take `id` out of `parent`. See [`set_parents`](Self::set_parents).
    pub async fn remove_parent(
        &self,
        id: &ScopeId,
        parent: ScopeId,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Scope>> {
        cx.authorize(&request(UPDATE_ACTION, id)).await?;
        self.reparent(id, BTreeSet::new(), [parent].into(), expected, cx)
            .await
    }

    /// Make `parents` the parents of `id`, all in one write.
    ///
    /// Asks Cedar for `"update-scope"` on `id`, and on each parent added or removed. A
    /// parent added must exist, and must not close a cycle
    /// ([`Conflict`](DomainError::Conflict)). With `expected`, only if the scope is still
    /// at that version ([`Stale`](DomainError::Stale) otherwise); without, only if it is
    /// still at the version read here, so a concurrent write is `Stale` too. Raises
    /// `scope.parent_added` for each parent added and `scope.parent_removed` for each
    /// removed; when nothing changes, nothing is written.
    pub async fn set_parents(
        &self,
        id: &ScopeId,
        parents: BTreeSet<ScopeId>,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Scope>> {
        cx.authorize(&request(UPDATE_ACTION, id)).await?;
        let current = StoreExt::<Scope>::load(self.scopes.as_ref(), id).await?;
        let added = parents.difference(current.parents()).cloned().collect();
        let removed = current.parents().difference(&parents).cloned().collect();
        // The difference holds only against the version it was taken from: a write in
        // between is a conflict, not a different set of parents than the one asked for.
        let expected = expected.or(Some(current.version()));
        self.reparent(id, added, removed, expected, cx).await
    }

    /// Re-parent `id`, which the caller may already update: asks about the parents.
    async fn reparent(
        &self,
        id: &ScopeId,
        added: BTreeSet<ScopeId>,
        removed: BTreeSet<ScopeId>,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Scope>> {
        for parent in added.iter().chain(&removed) {
            cx.authorize(&request(UPDATE_ACTION, parent)).await?;
        }
        if added.contains(id) {
            return Err(DomainError::conflict(format!(
                "scope {id} cannot be its own parent"
            )));
        }
        self.require_parents(&added).await?;
        self.refuse_cycles(id, &added).await?;
        let changed = StoreExt::<Scope>::change(self.scopes.as_ref(), id, |scope| {
            let mut changes = ParentChanges {
                added: Vec::new(),
                removed: Vec::new(),
            };
            for parent in added {
                changes.added.extend(scope.add_parent(parent)?);
            }
            for parent in &removed {
                changes.removed.extend(scope.remove_parent(parent));
            }
            Ok(changes)
        })
        .expecting(expected)
        .raising(&self.events, cx)
        .await?;
        if !changed.changes.is_empty() {
            self.written().await;
        }
        Ok(changed.aggregate)
    }

    /// Delete the scope `id`. Asks Cedar for `"delete-scope"` on it. Refused with a
    /// [`Conflict`](DomainError::Conflict) while it has children or members, or a policy
    /// link names it. With
    /// `expected`, only at that version. Raises `scope.deleted` with the removal.
    pub async fn delete(
        &self,
        id: &ScopeId,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<()> {
        cx.authorize(&request(DELETE_ACTION, id)).await?;
        StoreExt::<Scope>::load(self.scopes.as_ref(), id).await?;
        let children = self.scopes.children(id).await?;
        if !children.is_empty() {
            return Err(DomainError::conflict(format!(
                "scope {id} still has {} child scope(s), such as {}: move or delete them first",
                children.len(),
                children[0].id()
            )));
        }
        let members = self.scopes.members(id).await?;
        if !members.is_empty() {
            return Err(DomainError::conflict(format!(
                "scope {id} still has {} member(s): remove them first",
                members.len()
            )));
        }
        if let Some(links) = &self.links {
            let naming = links.links_naming_scope(id).await?;
            if !naming.is_empty() {
                return Err(DomainError::conflict(format!(
                    "scope {id} is still named by {} policy link(s), such as {} in scope {}: \
                     unlink them first",
                    naming.len(),
                    naming[0].id(),
                    naming[0].scope()
                )));
            }
        }
        let mut envelopes = ScopeDeleted { scope: id.clone() }
            .envelopes(cx)
            .map_err(encoding)?;
        self.events.enrich(&mut envelopes, cx);
        let (_, unsent) =
            Store::<Scope>::remove_raising(self.scopes.as_ref(), id, expected, envelopes).await?;
        self.events.deliver(unsent, cx).await;
        self.written().await;
        Ok(())
    }

    /// `start` and every scope above it in the store, each once.
    async fn ancestors(
        &self,
        start: impl IntoIterator<Item = ScopeId>,
    ) -> DomainResult<BTreeSet<ScopeId>> {
        let mut seen = BTreeSet::new();
        let mut pending: Vec<ScopeId> = start.into_iter().collect();
        while let Some(next) = pending.pop() {
            if !seen.insert(next.clone()) {
                continue;
            }
            if let Some(found) = Store::<Scope>::find(self.scopes.as_ref(), &next).await? {
                pending.extend(found.parents().iter().cloned());
            }
        }
        Ok(seen)
    }

    /// Fails with a [`Conflict`](DomainError::Conflict) when merging `from` (whose
    /// parents are `parents`) into `into` is refused. See [Merging](self#merging).
    async fn refuse_merge(
        &self,
        from: &ScopeId,
        into: &ScopeId,
        parents: &BTreeSet<ScopeId>,
        policies: &dyn ScopePolicies,
    ) -> DomainResult<()> {
        let above_into = self.ancestors([into.clone()]).await?;
        if above_into.contains(from) {
            return Err(DomainError::conflict(format!(
                "scope {into} is nested in {from}, so {from} cannot be merged into it"
            )));
        }

        if let Some(links) = &self.links {
            let naming = links.links_naming_scope(from).await?;
            if !naming.is_empty() {
                let ids: Vec<String> = naming.iter().map(|link| link.id().to_string()).collect();
                return Err(DomainError::conflict(format!(
                    "scope {from} is still named by policy links {}: unlink them before merging",
                    ids.join(", ")
                )));
            }
        }

        let above_from = self.ancestors(parents.iter().cloned()).await?;
        let mut asked = above_from.clone();
        asked.insert(from.clone());
        let references = policies.policies_naming(&asked).await?;
        let naming: BTreeSet<&str> = references
            .iter()
            .filter(|reference| &reference.scope == from)
            .map(|reference| reference.policy.as_str())
            .collect();
        if !naming.is_empty() {
            return Err(DomainError::conflict(format!(
                "Scope::\"{from}\" is named by the policies {}: change them before merging \
                 (a merge never rewrites a policy)",
                naming.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        let uncovered: BTreeSet<String> = references
            .iter()
            .filter(|reference| {
                reference.forbid
                    && above_from.contains(&reference.scope)
                    && !above_into.contains(&reference.scope)
            })
            .map(|reference| format!("{} on Scope::\"{}\"", reference.policy, reference.scope))
            .collect();
        if !uncovered.is_empty() {
            return Err(DomainError::conflict(format!(
                "merging {from} into {into} would take {from}'s subtree out from under the \
                 forbid policies {}, as {into} is not nested in those scopes: nest {into} \
                 under them, or change the policies, first",
                uncovered.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        Ok(())
    }

    /// Merge the scope `from` into `into`: move its child scopes and members to `into`,
    /// then remove it. See [Merging](self#merging) for when it is refused and how to
    /// prepare one.
    ///
    /// Asks Cedar for `"merge-scope"` on both scopes; both must exist
    /// ([`NotFound`](DomainError::NotFound)). Each child gets `into` in place of `from`
    /// among its parents, and each membership of `from` becomes one of `into`, each a
    /// versioned save raising its `scope.parent_*` or `scope.member_*` event. `from` is
    /// removed last, with `scope.merged`, which is returned.
    pub async fn merge(
        &self,
        from: &ScopeId,
        into: &ScopeId,
        cx: &Context,
    ) -> DomainResult<ScopesMerged> {
        cx.authorize(&request(MERGE_ACTION, from)).await?;
        cx.authorize(&request(MERGE_ACTION, into)).await?;
        let Some(policies) = &self.policies else {
            return Err(DomainError::internal(
                "merging scopes needs to know which policies name them: \
                 ScopeAdmin::with_scope_policies",
            ));
        };
        if from == into {
            return Err(DomainError::conflict(format!(
                "scope {from} cannot be merged into itself"
            )));
        }
        let merged = StoreExt::<Scope>::load(self.scopes.as_ref(), from).await?;
        StoreExt::<Scope>::load(self.scopes.as_ref(), into).await?;
        self.refuse_merge(from, into, merged.parents(), policies.as_ref())
            .await?;

        // Children first, then members, then the removal: a rerun finds nothing left to
        // move and only removes `from`. What was written is told to the listeners even
        // when a later step fails, so this replica sees the state the store is in.
        let mut wrote = false;
        let result = self
            .move_and_remove(
                from,
                into,
                merged.version(),
                policies.as_ref(),
                &mut wrote,
                cx,
            )
            .await;
        if wrote {
            self.written().await;
        }
        result
    }

    /// The writes of [`merge`](Self::merge), once it is allowed. Sets `wrote` once
    /// anything was written.
    async fn move_and_remove(
        &self,
        from: &ScopeId,
        into: &ScopeId,
        version: Version,
        policies: &dyn ScopePolicies,
        wrote: &mut bool,
        cx: &Context,
    ) -> DomainResult<ScopesMerged> {
        let mut moved_children = Vec::new();
        for child in self.scopes.children(from).await? {
            let id = child.id().clone();
            self.refuse_cycles(&id, [into]).await?;
            StoreExt::<Scope>::change(self.scopes.as_ref(), &id, |scope| {
                let mut changes = ParentChanges {
                    added: Vec::new(),
                    removed: Vec::new(),
                };
                changes.removed.extend(scope.remove_parent(from));
                changes.added.extend(scope.add_parent(into.clone())?);
                Ok(changes)
            })
            .raising(&self.events, cx)
            .await
            .map_err(raced)?;
            *wrote = true;
            moved_children.push(id);
        }
        let mut moved_members = Vec::new();
        for member in self.scopes.members(from).await? {
            let changed =
                StoreExt::<Membership>::change(self.scopes.as_ref(), &member, |membership| {
                    Ok(MemberMove {
                        removed: membership.leave(from),
                        added: membership.join(into.clone()),
                    })
                })
                .raising(&self.events, cx)
                .await
                .map_err(raced)?;
            if !changed.changes.is_empty() {
                *wrote = true;
                moved_members.push(member);
            }
        }
        // Whatever joined `from` meanwhile would be left behind by the removal, and the
        // refusals are checked again against what may have changed while it ran (a link
        // made, a parent of `into` removed). This narrows the window to that of `delete`;
        // a write landing between here and the removal can still be missed.
        if !self.scopes.children(from).await?.is_empty()
            || !self.scopes.members(from).await?.is_empty()
        {
            return Err(DomainError::conflict(format!(
                "scope {from} gained children or members during the merge; run it again"
            )));
        }
        let current = StoreExt::<Scope>::load(self.scopes.as_ref(), from).await?;
        self.refuse_merge(from, into, current.parents(), policies)
            .await?;

        let event = ScopesMerged {
            from: from.clone(),
            into: into.clone(),
            moved_children,
            moved_members,
        };
        let mut envelopes = event.envelopes(cx).map_err(encoding)?;
        self.events.enrich(&mut envelopes, cx);
        let (_, unsent) =
            Store::<Scope>::remove_raising(self.scopes.as_ref(), from, Some(version), envelopes)
                .await
                .map_err(raced)?;
        *wrote = true;
        self.events.deliver(unsent, cx).await;
        Ok(event)
    }

    /// Make `member` a direct member of `scope`, which must exist. Asks Cedar for
    /// `"add-member"` on the scope. Raises `scope.member_added`; a member already is one,
    /// and nothing is written.
    pub async fn add_member(
        &self,
        scope: &ScopeId,
        member: Member,
        cx: &Context,
    ) -> DomainResult<Loaded<Membership>> {
        cx.authorize(&request(ADD_MEMBER_ACTION, scope)).await?;
        StoreExt::<Scope>::load(self.scopes.as_ref(), scope).await?;
        if member.id().is_empty() {
            return Err(DomainError::invalid("a member's id must not be empty"));
        }
        let saved = match Store::<Membership>::find(self.scopes.as_ref(), &member).await? {
            None => {
                let mut membership = Membership::new(member);
                let added = membership.join(scope.clone());
                StoreExt::<Membership>::add(self.scopes.as_ref(), membership, added)
                    .raising(&self.events, cx)
                    .await?
            }
            Some(_) => {
                let changed =
                    StoreExt::<Membership>::change(self.scopes.as_ref(), &member, |membership| {
                        Ok(membership.join(scope.clone()))
                    })
                    .raising(&self.events, cx)
                    .await?;
                if changed.changes.is_empty() {
                    return Ok(changed.aggregate);
                }
                changed.aggregate
            }
        };
        self.written().await;
        Ok(saved)
    }

    /// Make `member` no longer a direct member of `scope`. Asks Cedar for
    /// `"remove-member"` on the scope. Raises `scope.member_removed`; one that was not a
    /// member is left alone, and `None` comes back.
    pub async fn remove_member(
        &self,
        scope: &ScopeId,
        member: &Member,
        cx: &Context,
    ) -> DomainResult<Option<Loaded<Membership>>> {
        cx.authorize(&request(REMOVE_MEMBER_ACTION, scope)).await?;
        let Some(found) = Store::<Membership>::find(self.scopes.as_ref(), member).await? else {
            return Ok(None);
        };
        if !found.is_member_of(scope) {
            return Ok(None);
        }
        let changed = StoreExt::<Membership>::change(self.scopes.as_ref(), member, |membership| {
            Ok(membership.leave(scope))
        })
        .raising(&self.events, cx)
        .await?;
        if !changed.changes.is_empty() {
            self.written().await;
        }
        Ok(Some(changed.aggregate))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::domain::{AuthorizationError, Principal};
    use crate::memory::Memory;
    use crate::port::StoreScopes;
    use crate::port::outbound::Authorizer;
    use crate::testing::RecordedEvents;

    /// Allows everything but the requests it was told to deny, and records what it was asked.
    #[derive(Default)]
    struct Recording {
        asked: Mutex<Vec<String>>,
        denied: Mutex<Vec<String>>,
    }

    impl Recording {
        fn deny(&self, action: &str, scope: &str) {
            self.denied
                .lock()
                .unwrap()
                .push(format!("{action} {scope}"));
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.asked.lock().unwrap())
        }
    }

    #[async_trait]
    impl Authorizer for Recording {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            assert_eq!(request.resource().kind(), SCOPE_KIND);
            let asked = format!("{} {}", request.action(), request.resource().id());
            self.asked.lock().unwrap().push(asked.clone());
            if self.denied.lock().unwrap().contains(&asked) {
                return Err(AuthorizationError::denied(asked));
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Counting(AtomicUsize);

    #[async_trait]
    impl ScopeListener for Counting {
        async fn changed(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Fixture {
        admin: ScopeAdmin,
        authorizer: Arc<Recording>,
        events: Arc<RecordedEvents>,
        written: Arc<Counting>,
        cx: Context,
    }

    fn fixture() -> Fixture {
        let authorizer = Arc::new(Recording::default());
        let events = Arc::new(RecordedEvents::default());
        let written = Arc::new(Counting::default());
        let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
        Fixture {
            admin: ScopeAdmin::new(Arc::new(scopes), Events::new(events.clone()))
                .with_listener(written.clone()),
            cx: Context::new()
                .with_principal(Principal::builder("admin").build())
                .with_authorizer(authorizer.clone()),
            authorizer,
            events,
            written,
        }
    }

    fn id(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    impl Fixture {
        /// `acme` ⊃ `sales` ⊃ `emea`, and `partners` beside `acme`.
        async fn tree(&self) {
            for scope in [
                Scope::new(id("acme")),
                Scope::new(id("partners")),
                Scope::new(id("sales")).with_parent(id("acme")),
                Scope::new(id("emea")).with_parent(id("sales")),
            ] {
                self.admin.create(scope, &self.cx).await.unwrap();
            }
            self.authorizer.take();
            self.events.take();
        }

        fn version(&self, scope: &str) -> u64 {
            futures::executor::block_on(Store::<Scope>::find(
                self.admin.scopes().as_ref(),
                &id(scope),
            ))
            .unwrap()
            .unwrap()
            .version()
            .get()
        }
    }

    #[tokio::test]
    async fn creating_asks_about_each_parent_or_the_tenant_itself_and_raises_created() {
        let f = fixture();
        f.admin
            .create(Scope::new(id("acme")).with_name("ACME"), &f.cx)
            .await
            .unwrap();
        f.admin
            .create(Scope::new(id("partners")), &f.cx)
            .await
            .unwrap();
        let saved = f
            .admin
            .create(
                Scope::new(id("sales"))
                    .with_parent(id("acme"))
                    .with_parent(id("partners")),
                &f.cx,
            )
            .await
            .unwrap();
        assert_eq!(saved.version(), Version::FIRST);
        assert_eq!(
            f.authorizer.take(),
            [
                "create-scope acme",
                "create-scope partners",
                "create-scope acme",
                "create-scope partners"
            ]
        );
        assert_eq!(f.events.names(), ["scope.created"; 3]);
        assert_eq!(
            f.events.payloads("scope.created")[2],
            serde_json::json!({ "scope": "sales", "parents": ["acme", "partners"], "open_grants": false })
        );
        assert!(
            f.events
                .envelopes()
                .iter()
                .all(|e| e.correlation_id() == Some(f.cx.request_id()))
        );
        assert_eq!(f.written.0.load(Ordering::SeqCst), 3);

        // A parent that does not exist, a scope that does, a parent that is itself, a
        // parent the caller may not create in: nothing written.
        let missing = f
            .admin
            .create(Scope::new(id("x")).with_parent(id("nowhere")), &f.cx)
            .await;
        assert!(
            matches!(missing, Err(DomainError::Invalid { .. })),
            "{missing:?}"
        );
        let twice = f.admin.create(Scope::new(id("acme")), &f.cx).await;
        assert!(
            matches!(twice, Err(DomainError::Conflict { .. })),
            "{twice:?}"
        );
        let own = f
            .admin
            .create(Scope::new(id("y")).with_parent(id("y")), &f.cx)
            .await;
        assert!(matches!(own, Err(DomainError::Conflict { .. })), "{own:?}");
        f.authorizer.deny(CREATE_ACTION, "partners");
        let denied = f
            .admin
            .create(Scope::new(id("z")).with_parent(id("partners")), &f.cx)
            .await;
        assert!(
            matches!(denied, Err(DomainError::Forbidden { .. })),
            "{denied:?}"
        );
        assert_eq!(f.events.names().len(), 3);
        assert_eq!(f.written.0.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_parent_that_closes_a_cycle_is_refused_and_nothing_is_written() {
        let f = fixture();
        f.tree().await;
        // Self, direct (acme's child), indirect (acme's grandchild).
        for (scope, parent) in [("acme", "acme"), ("acme", "sales"), ("acme", "emea")] {
            let refused = f
                .admin
                .add_parent(&id(scope), id(parent), None, &f.cx)
                .await;
            assert!(
                matches!(refused, Err(DomainError::Conflict { .. })),
                "{scope} in {parent}: {refused:?}"
            );
        }
        let refused = f
            .admin
            .set_parents(&id("sales"), [id("emea")].into(), None, &f.cx)
            .await;
        assert!(
            matches!(refused, Err(DomainError::Conflict { .. })),
            "{refused:?}"
        );
        assert_eq!(f.version("acme"), 1);
        assert_eq!(f.version("sales"), 1);
        assert!(f.events.names().is_empty());
        assert_eq!(f.written.0.load(Ordering::SeqCst), 4);

        // Two parents are not a cycle.
        f.admin
            .add_parent(&id("emea"), id("partners"), None, &f.cx)
            .await
            .unwrap();
        assert_eq!(f.events.names(), ["scope.parent_added"]);
    }

    #[tokio::test]
    async fn reparenting_asks_about_the_scope_and_every_parent_it_touches() {
        let f = fixture();
        f.tree().await;
        let saved = f
            .admin
            .set_parents(
                &id("sales"),
                [id("partners")].into(),
                Some(Version::FIRST),
                &f.cx,
            )
            .await
            .unwrap();
        assert_eq!(saved.version().get(), 2);
        assert_eq!(
            f.authorizer.take(),
            [
                "update-scope sales",
                "update-scope partners",
                "update-scope acme"
            ]
        );
        assert_eq!(
            f.events.names(),
            ["scope.parent_added", "scope.parent_removed"]
        );
        assert_eq!(
            f.events.payloads("scope.parent_removed"),
            [serde_json::json!({ "scope": "sales", "parent": "acme" })]
        );

        // Read at a version that has moved on.
        let stale = f
            .admin
            .remove_parent(&id("sales"), id("partners"), Some(Version::FIRST), &f.cx)
            .await;
        assert!(matches!(stale, Err(DomainError::Stale { .. })), "{stale:?}");

        // Leaving a parent the caller may not touch is refused like joining one.
        f.authorizer.deny(UPDATE_ACTION, "partners");
        let denied = f
            .admin
            .remove_parent(&id("sales"), id("partners"), None, &f.cx)
            .await;
        assert!(
            matches!(denied, Err(DomainError::Forbidden { .. })),
            "{denied:?}"
        );

        // The same parents again: nothing to write.
        f.events.take();
        let before = f.written.0.load(Ordering::SeqCst);
        f.admin
            .add_parent(&id("emea"), id("sales"), None, &f.cx)
            .await
            .unwrap();
        assert!(f.events.names().is_empty());
        assert_eq!(f.written.0.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn a_scope_with_children_or_members_is_not_deleted() {
        let f = fixture();
        f.tree().await;
        let children = f.admin.delete(&id("sales"), None, &f.cx).await;
        assert!(
            matches!(children, Err(DomainError::Conflict { .. })),
            "{children:?}"
        );

        f.admin
            .add_member(&id("emea"), Member::user("u-1"), &f.cx)
            .await
            .unwrap();
        let members = f.admin.delete(&id("emea"), None, &f.cx).await;
        assert!(
            matches!(members, Err(DomainError::Conflict { .. })),
            "{members:?}"
        );
        f.admin
            .remove_member(&id("emea"), &Member::user("u-1"), &f.cx)
            .await
            .unwrap();
        f.events.take();
        f.authorizer.take();

        let stale = f
            .admin
            .delete(&id("emea"), Some(Version::new(2)), &f.cx)
            .await;
        assert!(matches!(stale, Err(DomainError::Stale { .. })), "{stale:?}");
        f.admin
            .delete(&id("emea"), Some(Version::FIRST), &f.cx)
            .await
            .unwrap();
        assert_eq!(f.events.names(), ["scope.deleted"]);
        assert_eq!(
            f.events.payloads("scope.deleted"),
            [serde_json::json!({ "scope": "emea" })]
        );
        assert!(
            Store::<Scope>::find(f.admin.scopes().as_ref(), &id("emea"))
                .await
                .unwrap()
                .is_none()
        );
        let gone = f.admin.delete(&id("emea"), None, &f.cx).await;
        assert!(matches!(gone, Err(DomainError::NotFound)), "{gone:?}");
        assert!(
            f.authorizer
                .take()
                .iter()
                .all(|asked| asked.starts_with("delete-scope "))
        );
    }

    #[tokio::test]
    async fn a_scope_a_policy_link_names_is_not_deleted_so_its_id_cannot_revive_the_link() {
        use crate::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
        use crate::port::StorePolicyLinks;
        let mut f = fixture();
        f.tree().await;
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        f.admin = f.admin.clone().with_policy_links(links.clone());
        // Named as the link's scope, as its `?resource`, or as its `?principal`.
        for (link, named) in [
            (("link-own", "emea", "emea", None), "emea"),
            (("link-resource", "sales", "emea", None), "emea"),
            (
                (
                    "link-grantee",
                    "acme",
                    "acme",
                    Some(Grantee::Scope(id("emea"))),
                ),
                "emea",
            ),
        ] {
            let (link_id, scope, resource, principal) = link;
            let link = PolicyLink::new(
                PolicyLinkId::new(link_id).unwrap(),
                "reader",
                id(scope),
                id(resource),
                principal,
                Member::user("delegate"),
            )
            .unwrap();
            links.insert(link.clone()).await.unwrap();
            let refused = f.admin.delete(&id(named), None, &f.cx).await;
            let Err(DomainError::Conflict { detail }) = refused else {
                panic!("{link_id}: {refused:?}");
            };
            assert!(
                detail.contains(link_id) && detail.contains("unlink"),
                "{detail}"
            );
            Store::<PolicyLink>::remove(links.as_ref(), link.id(), None)
                .await
                .unwrap();
        }
        assert!(f.events.names().is_empty());
        f.admin.delete(&id("emea"), None, &f.cx).await.unwrap();
    }

    #[tokio::test]
    async fn members_join_and_leave_once_each_raising_its_event() {
        let f = fixture();
        f.tree().await;
        let tasks = Member::system("my-notes", "tasks");
        f.admin
            .add_member(&id("sales"), Member::user("u-1"), &f.cx)
            .await
            .unwrap();
        f.admin
            .add_member(&id("acme"), Member::user("u-1"), &f.cx)
            .await
            .unwrap();
        f.admin
            .add_member(&id("acme"), tasks.clone(), &f.cx)
            .await
            .unwrap();
        // Twice: nothing written, nothing raised.
        let again = f
            .admin
            .add_member(&id("acme"), Member::user("u-1"), &f.cx)
            .await
            .unwrap();
        assert_eq!(again.version().get(), 2);
        assert_eq!(f.events.names(), ["scope.member_added"; 3]);

        let view = f.admin.read(&id("acme"), &f.cx).await.unwrap();
        assert_eq!(view.members, [tasks.clone(), Member::user("u-1")]);
        assert_eq!(view.version, Version::FIRST);
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            serde_json::json!({
                "id": "acme", "parents": [], "open_grants": false,
                "members": [{ "kind": "system", "id": "my-notes/tasks" }, { "kind": "user", "id": "u-1" }]
            })
        );

        f.events.take();
        let removed = f
            .admin
            .remove_member(&id("acme"), &Member::user("u-1"), &f.cx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(removed.scopes().iter().collect::<Vec<_>>(), [&id("sales")]);
        assert!(
            f.admin
                .remove_member(&id("acme"), &Member::user("u-1"), &f.cx)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.admin
                .remove_member(&id("acme"), &Member::user("nobody"), &f.cx)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(f.events.names(), ["scope.member_removed"]);

        // A certificate with a user's id is a member of its own, added and removed
        // without touching the user's membership (ADR-023).
        f.events.take();
        f.admin
            .add_member(&id("sales"), Member::certificate("u-1"), &f.cx)
            .await
            .unwrap();
        let view = f.admin.read(&id("sales"), &f.cx).await.unwrap();
        assert_eq!(
            view.members,
            [Member::certificate("u-1"), Member::user("u-1")]
        );
        let removed = f
            .admin
            .remove_member(&id("sales"), &Member::certificate("u-1"), &f.cx)
            .await
            .unwrap()
            .unwrap();
        assert!(removed.scopes().is_empty());
        let view = f.admin.read(&id("sales"), &f.cx).await.unwrap();
        assert_eq!(view.members, [Member::user("u-1")]);
        assert_eq!(
            f.events.names(),
            ["scope.member_added", "scope.member_removed"]
        );

        // A scope that does not exist has no members to add.
        let missing = f
            .admin
            .add_member(&id("nowhere"), Member::user("u-1"), &f.cx)
            .await;
        assert!(matches!(missing, Err(DomainError::NotFound)), "{missing:?}");
        assert_eq!(
            f.authorizer.take(),
            [
                "add-member sales",
                "add-member acme",
                "add-member acme",
                "add-member acme",
                "read-scope acme",
                "remove-member acme",
                "remove-member acme",
                "remove-member acme",
                "add-member sales",
                "read-scope sales",
                "remove-member sales",
                "read-scope sales",
                "add-member nowhere"
            ]
        );
    }

    #[tokio::test]
    async fn without_a_caller_or_an_authorizer_nothing_is_done() {
        let f = fixture();
        let anonymous = Context::new().with_authorizer(f.authorizer.clone());
        let refused = f.admin.create(Scope::new(id("acme")), &anonymous).await;
        assert!(
            matches!(refused, Err(DomainError::Unauthenticated { .. })),
            "{refused:?}"
        );
        let unasked = Context::new().with_principal(Principal::builder("u-1").build());
        let refused = f.admin.create(Scope::new(id("acme")), &unasked).await;
        assert!(
            matches!(refused, Err(DomainError::Internal { .. })),
            "{refused:?}"
        );
        assert!(f.events.names().is_empty());
    }

    // Merging (ADR-025, #47).

    mod merging {
        use std::sync::atomic::AtomicBool;

        use super::*;
        use crate::domain::Aggregate;
        use crate::domain::policy_link::{PolicyLink, PolicyLinkId};
        use crate::domain::query::Criteria;
        use crate::port::{PolicyReference, ScopePolicies, StorePolicyLinks};

        /// Scopes in memory whose `fail_at`-th write fails, and whose first child
        /// re-parenting loses a race to a concurrent write when `race` is set.
        struct Flaky {
            inner: StoreScopes,
            writes: AtomicUsize,
            fail_at: AtomicUsize,
            race: AtomicBool,
        }

        impl Flaky {
            fn new() -> Self {
                Self {
                    inner: StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new()),
                    writes: AtomicUsize::new(0),
                    fail_at: AtomicUsize::new(0),
                    race: AtomicBool::new(false),
                }
            }

            fn write(&self) -> DomainResult<()> {
                let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_at.load(Ordering::SeqCst) == n {
                    return Err(DomainError::internal("the store failed this write"));
                }
                Ok(())
            }
        }

        macro_rules! flaky {
            ($aggregate:ty) => {
                #[async_trait]
                impl Store<$aggregate> for Flaky {
                    async fn find(
                        &self,
                        id: &<$aggregate as Aggregate>::Id,
                    ) -> DomainResult<Option<Loaded<$aggregate>>> {
                        Store::<$aggregate>::find(&self.inner, id).await
                    }
                    async fn insert(&self, a: $aggregate) -> DomainResult<Loaded<$aggregate>> {
                        Store::<$aggregate>::insert(&self.inner, a).await
                    }
                    async fn save(
                        &self,
                        a: Loaded<$aggregate>,
                    ) -> DomainResult<Loaded<$aggregate>> {
                        self.write()?;
                        Store::<$aggregate>::save(&self.inner, a).await
                    }
                    async fn remove(
                        &self,
                        id: &<$aggregate as Aggregate>::Id,
                        expected: Option<Version>,
                    ) -> DomainResult<$aggregate> {
                        self.write()?;
                        Store::<$aggregate>::remove(&self.inner, id, expected).await
                    }
                    async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<$aggregate>> {
                        Store::<$aggregate>::list(&self.inner, criteria).await
                    }
                    async fn save_raising(
                        &self,
                        a: Loaded<$aggregate>,
                        events: Vec<EventEnvelope>,
                    ) -> DomainResult<(Loaded<$aggregate>, Vec<EventEnvelope>)> {
                        self.write()?;
                        if self.race.swap(false, Ordering::SeqCst) {
                            // Another replica saves the same aggregate first.
                            let current = Store::<$aggregate>::find(&self.inner, &a.id())
                                .await?
                                .unwrap();
                            Store::<$aggregate>::save(&self.inner, current).await?;
                        }
                        Store::<$aggregate>::save_raising(&self.inner, a, events).await
                    }
                    async fn remove_raising(
                        &self,
                        id: &<$aggregate as Aggregate>::Id,
                        expected: Option<Version>,
                        events: Vec<EventEnvelope>,
                    ) -> DomainResult<($aggregate, Vec<EventEnvelope>)> {
                        self.write()?;
                        Store::<$aggregate>::remove_raising(&self.inner, id, expected, events).await
                    }
                }
            };
        }
        flaky!(Scope);
        flaky!(Membership);
        impl Scopes for Flaky {}

        struct Named(Vec<PolicyReference>);

        #[async_trait]
        impl ScopePolicies for Named {
            async fn policies_naming(
                &self,
                scopes: &BTreeSet<ScopeId>,
            ) -> DomainResult<Vec<PolicyReference>> {
                Ok(self
                    .0
                    .iter()
                    .filter(|reference| scopes.contains(&reference.scope))
                    .cloned()
                    .collect())
            }
        }

        /// Cannot read the policies.
        struct Unreadable;

        #[async_trait]
        impl ScopePolicies for Unreadable {
            async fn policies_naming(
                &self,
                _: &BTreeSet<ScopeId>,
            ) -> DomainResult<Vec<PolicyReference>> {
                Err(DomainError::internal(
                    "a template's literals could not be read",
                ))
            }
        }

        fn reference(policy: &str, scope: &str, forbid: bool) -> PolicyReference {
            PolicyReference {
                policy: policy.to_string(),
                scope: id(scope),
                forbid,
            }
        }

        struct Merging {
            admin: ScopeAdmin,
            store: Arc<Flaky>,
            authorizer: Arc<Recording>,
            events: Arc<RecordedEvents>,
            written: Arc<Counting>,
            cx: Context,
        }

        /// `acme` ⊃ `sales` ⊃ `emea`, and `partners` beside `acme`; `u-1` and `u-2` in
        /// `sales`, `u-2` in `partners` too.
        async fn merging(references: Vec<PolicyReference>) -> Merging {
            let store = Arc::new(Flaky::new());
            for scope in [
                Scope::new(id("acme")),
                Scope::new(id("partners")),
                Scope::new(id("sales")).with_parent(id("acme")),
                Scope::new(id("emea")).with_parent(id("sales")),
            ] {
                Store::<Scope>::insert(store.as_ref(), scope).await.unwrap();
            }
            for (who, scopes) in [("u-1", &["sales"][..]), ("u-2", &["sales", "partners"][..])] {
                let mut membership = Membership::new(Member::user(who));
                for scope in scopes {
                    membership.join(id(scope));
                }
                Store::<Membership>::insert(store.as_ref(), membership)
                    .await
                    .unwrap();
            }
            let authorizer = Arc::new(Recording::default());
            let events = Arc::new(RecordedEvents::default());
            let written = Arc::new(Counting::default());
            Merging {
                admin: ScopeAdmin::new(store.clone(), Events::new(events.clone()))
                    .with_listener(written.clone())
                    .with_scope_policies(Arc::new(Named(references))),
                cx: Context::new()
                    .with_principal(Principal::builder("admin").build())
                    .with_authorizer(authorizer.clone()),
                store,
                authorizer,
                events,
                written,
            }
        }

        impl Merging {
            async fn parents(&self, scope: &str) -> Vec<String> {
                Store::<Scope>::find(self.store.as_ref(), &id(scope))
                    .await
                    .unwrap()
                    .unwrap()
                    .parents()
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            }

            async fn scopes_of(&self, who: &str) -> Vec<String> {
                Store::<Membership>::find(self.store.as_ref(), &Member::user(who))
                    .await
                    .unwrap()
                    .unwrap()
                    .scopes()
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            }

            /// `sales` is merged into `partners`: what that leaves.
            async fn assert_merged(&self) {
                assert!(
                    Store::<Scope>::find(self.store.as_ref(), &id("sales"))
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(self.parents("emea").await, ["partners"]);
                assert_eq!(self.scopes_of("u-1").await, ["partners"]);
                assert_eq!(self.scopes_of("u-2").await, ["partners"]);
                // A's own parents are not carried over.
                assert!(self.parents("partners").await.is_empty());
            }
        }

        #[tokio::test]
        async fn a_merge_moves_children_and_members_removes_the_scope_and_raises_merged() {
            let m = merging(vec![]).await;
            let merged = m
                .admin
                .merge(&id("sales"), &id("partners"), &m.cx)
                .await
                .unwrap();
            assert_eq!(
                m.authorizer.take(),
                ["merge-scope sales", "merge-scope partners"]
            );
            m.assert_merged().await;
            assert_eq!(merged.moved_children, [id("emea")]);
            assert_eq!(
                merged.moved_members,
                [Member::user("u-1"), Member::user("u-2")]
            );
            assert_eq!(
                m.events.names(),
                [
                    "scope.parent_added",
                    "scope.parent_removed",
                    "scope.member_removed",
                    "scope.member_added",
                    // u-2 was in `partners` already: it only leaves `sales`.
                    "scope.member_removed",
                    "scope.merged",
                ]
            );
            assert_eq!(
                m.events.payloads("scope.merged"),
                [serde_json::json!({
                    "from": "sales", "into": "partners", "moved_children": ["emea"],
                    "moved_members": [{ "kind": "user", "id": "u-1" }, { "kind": "user", "id": "u-2" }]
                })]
            );
            assert!(m.written.0.load(Ordering::SeqCst) >= 1);
            // Gone, it cannot be merged again.
            let again = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
            assert!(matches!(again, Err(DomainError::NotFound)), "{again:?}");
        }

        #[tokio::test]
        async fn each_refusal_writes_and_raises_nothing() {
            let conflict = |result: DomainResult<ScopesMerged>, contains: &str| {
                let Err(DomainError::Conflict { detail }) = result else {
                    panic!("{result:?}");
                };
                assert!(detail.contains(contains), "{detail}");
            };

            let m = merging(vec![]).await;
            conflict(
                m.admin.merge(&id("sales"), &id("sales"), &m.cx).await,
                "itself",
            );
            conflict(
                m.admin.merge(&id("acme"), &id("emea"), &m.cx).await,
                "nested in acme",
            );
            conflict(
                m.admin.merge(&id("sales"), &id("emea"), &m.cx).await,
                "nested in sales",
            );

            // A link naming A.
            let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
            links
                .insert(
                    PolicyLink::new(
                        PolicyLinkId::new("link-1").unwrap(),
                        "reader",
                        id("acme"),
                        id("sales"),
                        None,
                        Member::user("delegate"),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let linked = ScopeAdmin::new(m.store.clone(), Events::new(m.events.clone()))
                .with_policy_links(links)
                .with_scope_policies(Arc::new(Named(vec![])));
            conflict(
                linked.merge(&id("sales"), &id("partners"), &m.cx).await,
                "link-1",
            );

            // Policies naming A, listed.
            let named = merging(vec![
                reference("sales-readers", "sales", false),
                reference("sales-guard", "sales", true),
            ])
            .await;
            conflict(
                named
                    .admin
                    .merge(&id("sales"), &id("partners"), &named.cx)
                    .await,
                "sales-guard, sales-readers",
            );

            // Policies it cannot read refuse the merge rather than count as naming nothing.
            let unreadable = ScopeAdmin::new(m.store.clone(), Events::new(m.events.clone()))
                .with_scope_policies(Arc::new(Unreadable));
            let refused = unreadable.merge(&id("sales"), &id("partners"), &m.cx).await;
            assert!(
                matches!(refused, Err(DomainError::Internal { .. })),
                "{refused:?}"
            );

            // Without knowing the policies, it does not run.
            let blind = ScopeAdmin::new(m.store.clone(), Events::new(m.events.clone()));
            let refused = blind.merge(&id("sales"), &id("partners"), &m.cx).await;
            assert!(
                matches!(refused, Err(DomainError::Internal { .. })),
                "{refused:?}"
            );

            // Cedar says no on either scope.
            m.authorizer.deny(MERGE_ACTION, "partners");
            let denied = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
            assert!(
                matches!(denied, Err(DomainError::Forbidden { .. })),
                "{denied:?}"
            );

            for f in [&m, &named] {
                assert!(f.events.names().is_empty());
                assert_eq!(f.store.writes.load(Ordering::SeqCst), 0);
                assert_eq!(f.parents("emea").await, ["sales"]);
            }
        }

        #[tokio::test]
        async fn a_forbid_on_an_ancestor_b_is_not_under_refuses_until_b_is_nested_there() {
            // `guard` forbids on `acme`, which `sales` is in; `partners` is not.
            let m = merging(vec![
                reference("guard", "acme", true),
                reference("acme-readers", "acme", false),
            ])
            .await;
            let refused = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
            let Err(DomainError::Conflict { detail }) = refused else {
                panic!("{refused:?}");
            };
            assert!(
                detail.contains("guard on Scope::\"acme\"") && !detail.contains("acme-readers"),
                "a permit does not block: {detail}"
            );
            assert_eq!(m.store.writes.load(Ordering::SeqCst), 0);

            // Nested under `acme` too, `partners` keeps the forbid over what moves.
            m.admin
                .add_parent(&id("partners"), id("acme"), None, &m.cx)
                .await
                .unwrap();
            m.admin
                .merge(&id("sales"), &id("partners"), &m.cx)
                .await
                .unwrap();
            assert_eq!(m.parents("emea").await, ["partners"]);
        }

        #[tokio::test]
        async fn a_child_already_in_b_keeps_b_once_and_only_loses_a() {
            let m = merging(vec![]).await;
            m.admin
                .add_parent(&id("emea"), id("partners"), None, &m.cx)
                .await
                .unwrap();
            m.events.take();
            let merged = m
                .admin
                .merge(&id("sales"), &id("partners"), &m.cx)
                .await
                .unwrap();
            assert_eq!(m.parents("emea").await, ["partners"]);
            assert_eq!(merged.moved_children, [id("emea")]);
            assert_eq!(
                m.events
                    .names()
                    .iter()
                    .filter(|name| name.starts_with("scope.parent_"))
                    .collect::<Vec<_>>(),
                ["scope.parent_removed"]
            );
        }

        #[tokio::test]
        async fn a_merge_interrupted_at_any_write_completes_when_run_again() {
            // Re-parent `emea`, move u-1, move u-2, remove `sales`.
            for step in 1..=4 {
                let m = merging(vec![]).await;
                m.store.fail_at.store(step, Ordering::SeqCst);
                let failed = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
                assert!(failed.is_err(), "step {step}");
                m.store.fail_at.store(0, Ordering::SeqCst);
                let completed = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
                assert!(completed.is_ok(), "step {step}: {completed:?}");
                m.assert_merged().await;
                assert_eq!(
                    m.events
                        .names()
                        .iter()
                        .filter(|name| *name == "scope.merged")
                        .count(),
                    1,
                    "step {step}"
                );
                // Each move is raised once, by the run that made it.
                assert_eq!(
                    m.events
                        .names()
                        .iter()
                        .filter(|name| *name == "scope.parent_added")
                        .count(),
                    1,
                    "step {step}"
                );
                assert_eq!(
                    m.events
                        .names()
                        .iter()
                        .filter(|name| *name == "scope.member_removed")
                        .count(),
                    2,
                    "step {step}"
                );
            }
        }

        #[tokio::test]
        async fn a_concurrent_write_fails_the_merge_with_a_conflict_and_overwrites_nothing() {
            let m = merging(vec![]).await;
            m.store.race.store(true, Ordering::SeqCst);
            let raced = m.admin.merge(&id("sales"), &id("partners"), &m.cx).await;
            assert!(
                matches!(&raced, Err(DomainError::Conflict { detail }) if detail.contains("run it again")),
                "{raced:?}"
            );
            assert_eq!(m.parents("emea").await, ["sales"], "nothing overwritten");
            m.admin
                .merge(&id("sales"), &id("partners"), &m.cx)
                .await
                .unwrap();
            m.assert_merged().await;
        }
    }
}
