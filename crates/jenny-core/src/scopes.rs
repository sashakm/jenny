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
//!   `scope.member_added`, `scope.member_removed`.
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
//! After every write, the [`ScopeListener`]s given to
//! [`with_listener`](ScopeAdmin::with_listener) are told, which is how this replica's
//! authorizer sees the change at once rather than at its next refresh.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde::Serialize;

use crate::domain::scope::{
    Member, Membership, SCOPE_KIND, Scope, ScopeDeleted, ScopeId, ScopeParentAdded,
    ScopeParentRemoved,
};
use crate::domain::{DomainError, DomainResult};
use crate::port::events::Raised;
use crate::port::outbound::{AccessRequest, EventEnvelope, PublishError, Resource};
use crate::port::{
    Context, Events, Loaded, PolicyLinks, ScopeListener, Scopes, Store, StoreExt, Version,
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
        }
    }

    /// Refuse to delete a scope while a link in `links` names it (ADR-025). Give it the
    /// store the [delegation use cases](crate::delegation::Delegation) write to.
    pub fn with_policy_links(mut self, links: Arc<dyn PolicyLinks>) -> Self {
        self.links = Some(links);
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
                return Err(AuthorizationError(asked));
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
}
