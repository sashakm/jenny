//! Delegation through Cedar templates (ADR-025): the [`Delegation`] use cases.
//!
//! An admin writes a template in the policy files and marks it `@delegable`; it must be a
//! `permit` whose head constrains `resource in ?resource`, or the policies do not load.
//! A delegate then links it within a scope: says on which scope it grants (`?resource`)
//! and, when the template has the slot, to whom (`?principal`). Linking needs no Cedar,
//! and cannot grant more than the template does, nor outside the delegate's scope.
//!
//! ```cedar
//! @id("scope-reader")
//! @delegable
//! @description("Read everything in a scope")
//! permit (principal in ?principal, action == Action::"read", resource in ?resource);
//!
//! // Who may delegate where is the service's to say.
//! permit (
//!   principal in Role::"ScopeManager",
//!   action in [Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"],
//!   resource in Scope::"acme"
//! );
//! ```
//!
//! Each use case asks Cedar first, through [`Context::authorize`], about an action on
//! `Scope::"<id>"`:
//!
//! | Use case | Action | Asked about |
//! |---|---|---|
//! | [`link`](Delegation::link) | `"link-policy"` | the scope the link belongs to |
//! | [`unlink`](Delegation::unlink) | `"unlink-policy"` | the link's scope |
//! | [`list`](Delegation::list) | `"read-policy-links"` | the scope |
//!
//! ### Rules
//!
//! A link is refused ([`Invalid`](DomainError::Invalid)) when its template is unknown or
//! not delegable (the two look the same, so a delegate learns nothing of the other
//! policies), when its `?resource` is neither the scope nor nested in it, when it fills
//! `?principal` and the template has no such slot (or the other way round), and, unless
//! the scope has `open_grants`, when its `?principal` is neither a member of the scope
//! (directly or through a nested scope) nor a scope nested in it. A scope holds at most
//! [`max_links_per_scope`](Delegation::with_max_links_per_scope) links
//! ([`DEFAULT_MAX_LINKS_PER_SCOPE`]); one more is a [`Conflict`](DomainError::Conflict).
//! The count is read before the write, so links made at the same moment can each pass
//! it and leave a scope a few over: the limit bounds the snapshot's size, it does not
//! grant or deny access.
//!
//! Every write is versioned (ADR-012) and raises its event with it (ADR-016):
//! `policy.linked`, `policy.unlinked`. After each, the [`ScopeListener`]s given to
//! [`with_listener`](Delegation::with_listener) are told, which is how this replica's
//! authorizer applies the link at once rather than at its next refresh.
//!
//! The authorizer checks every link again whenever it rebuilds its policy set, and drops
//! (and logs) one whose template is gone or no longer delegable, whose scope is gone, or
//! whose `?principal` has stopped being a member. As only `permit`s are delegable,
//! dropping a link can only take a grant away, and an admin's `forbid` always wins over
//! a link.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Serialize;

use crate::domain::policy_link::{DelegableTemplate, Grantee, PolicyLink, PolicyLinkId};
use crate::domain::scope::{Member, Membership, SCOPE_KIND, Scope, ScopeId};
use crate::domain::{DomainError, DomainResult};
use crate::port::events::Raised;
use crate::port::outbound::{AccessRequest, PublishError, Resource};
use crate::port::{
    Context, DelegableTemplates, Events, Loaded, PolicyLinks, ScopeListener, Scopes, Store,
    StoreExt, Version,
};

/// The action [`Delegation::link`] asks about.
pub const LINK_ACTION: &str = "link-policy";
/// The action [`Delegation::unlink`] asks about.
pub const UNLINK_ACTION: &str = "unlink-policy";
/// The action [`Delegation::list`] asks about.
pub const READ_LINKS_ACTION: &str = "read-policy-links";

/// How many links a scope may hold unless
/// [`with_max_links_per_scope`](Delegation::with_max_links_per_scope) says otherwise.
pub const DEFAULT_MAX_LINKS_PER_SCOPE: usize = 100;

/// What [`Delegation::list`] answers: a scope's links, and the templates that may be
/// linked. Never any other policy.
#[derive(Clone, Debug, Serialize)]
pub struct LinksView {
    /// The links that belong to the scope.
    pub links: Vec<PolicyLink>,
    /// Every delegable template.
    pub templates: Vec<DelegableTemplate>,
}

/// What a delegate asks to link. `resource` defaults to the scope itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewLink {
    pub template: String,
    pub resource: Option<ScopeId>,
    pub principal: Option<Grantee>,
}

impl NewLink {
    /// `template`, on the scope it is linked in, without `?principal`.
    pub fn new(template: impl Into<String>) -> Self {
        Self {
            template: template.into(),
            resource: None,
            principal: None,
        }
    }

    /// Grant on `resource` (the scope, or one nested in it) instead.
    pub fn on(mut self, resource: ScopeId) -> Self {
        self.resource = Some(resource);
        self
    }

    /// Grant to `principal`.
    pub fn to(mut self, principal: Grantee) -> Self {
        self.principal = Some(principal);
        self
    }
}

/// The delegation use cases. See the [module documentation](self).
#[derive(Clone)]
pub struct Delegation {
    scopes: Arc<dyn Scopes>,
    links: Arc<dyn PolicyLinks>,
    templates: Arc<dyn DelegableTemplates>,
    events: Events,
    listeners: Vec<Arc<dyn ScopeListener>>,
    max_links_per_scope: usize,
}

impl std::fmt::Debug for Delegation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delegation")
            .field("listeners", &self.listeners.len())
            .field("max_links_per_scope", &self.max_links_per_scope)
            .finish_non_exhaustive()
    }
}

fn request(action: &str, id: &ScopeId) -> AccessRequest {
    AccessRequest::new(action, Resource::new(SCOPE_KIND, id))
}

/// An event that cannot be encoded is a bug in its `Serialize`.
fn encoding(error: PublishError) -> DomainError {
    DomainError::internal(format!("could not encode an event: {error}"))
}

impl Delegation {
    /// Use cases over `scopes` and `links`, linking what `templates` says is delegable,
    /// raising their events through `events`.
    pub fn new(
        scopes: Arc<dyn Scopes>,
        links: Arc<dyn PolicyLinks>,
        templates: Arc<dyn DelegableTemplates>,
        events: Events,
    ) -> Self {
        Self {
            scopes,
            links,
            templates,
            events,
            listeners: Vec::new(),
            max_links_per_scope: DEFAULT_MAX_LINKS_PER_SCOPE,
        }
    }

    /// Tell `listener` after every write.
    pub fn with_listener(mut self, listener: Arc<dyn ScopeListener>) -> Self {
        self.listeners.push(listener);
        self
    }

    /// How many links a scope may hold. Default: [`DEFAULT_MAX_LINKS_PER_SCOPE`].
    pub fn with_max_links_per_scope(mut self, max: usize) -> Self {
        self.max_links_per_scope = max;
        self
    }

    pub fn max_links_per_scope(&self) -> usize {
        self.max_links_per_scope
    }

    /// The links port underneath.
    pub fn links(&self) -> &Arc<dyn PolicyLinks> {
        &self.links
    }

    async fn written(&self) {
        for listener in &self.listeners {
            listener.changed().await;
        }
    }

    /// `start` and every scope above it in the store, each once.
    async fn ancestors(&self, start: &[ScopeId]) -> DomainResult<HashSet<ScopeId>> {
        let mut seen = HashSet::new();
        let mut pending = start.to_vec();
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

    /// Whether the stored scope `inner` is `scope` or nested in it.
    async fn within(&self, inner: &ScopeId, scope: &ScopeId) -> DomainResult<bool> {
        if Store::<Scope>::find(self.scopes.as_ref(), inner)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        Ok(self
            .ancestors(std::slice::from_ref(inner))
            .await?
            .contains(scope))
    }

    /// Whether `member` is a member of `scope`, directly or through a nested scope.
    async fn is_member(&self, member: &Member, scope: &ScopeId) -> DomainResult<bool> {
        let Some(membership) = Store::<Membership>::find(self.scopes.as_ref(), member).await?
        else {
            return Ok(false);
        };
        let direct: Vec<ScopeId> = membership.scopes().iter().cloned().collect();
        Ok(self.ancestors(&direct).await?.contains(scope))
    }

    /// Link a delegable template within `scope`.
    ///
    /// Asks Cedar for `"link-policy"` on `scope`, which must exist
    /// ([`NotFound`](DomainError::NotFound)). Refused as the [rules](self#rules) say.
    /// Saves the link under a new id, with the caller as its creator, and raises
    /// `policy.linked` with it.
    pub async fn link(
        &self,
        scope: &ScopeId,
        new: NewLink,
        cx: &Context,
    ) -> DomainResult<Loaded<PolicyLink>> {
        cx.authorize(&request(LINK_ACTION, scope)).await?;
        let Some(creator) = cx.principal().map(Member::of) else {
            return Err(DomainError::unauthenticated(
                "linking a policy needs a caller",
            ));
        };
        let loaded = StoreExt::<Scope>::load(self.scopes.as_ref(), scope).await?;

        let templates = self.templates.delegable_templates().await;
        let Some(template) = templates.iter().find(|t| t.id == new.template) else {
            return Err(DomainError::invalid(format!(
                "there is no delegable template `{}`",
                new.template
            )));
        };
        match (&new.principal, template.principal_slot) {
            (None, true) => {
                return Err(DomainError::invalid(format!(
                    "template `{}` grants to `?principal`: name a principal or a scope",
                    template.id
                )));
            }
            (Some(_), false) => {
                return Err(DomainError::invalid(format!(
                    "template `{}` has no `?principal` slot: it says itself whom it grants to",
                    template.id
                )));
            }
            _ => {}
        }

        let resource = new.resource.unwrap_or_else(|| scope.clone());
        if !self.within(&resource, scope).await? {
            return Err(DomainError::invalid(format!(
                "`{resource}` is neither scope {scope} nor a scope nested in it"
            )));
        }

        if let Some(principal) = &new.principal
            && !loaded.open_grants()
        {
            let inside = match principal {
                Grantee::Member(member) => self.is_member(member, scope).await?,
                Grantee::Scope(grantee) => self.within(grantee, scope).await?,
            };
            if !inside {
                return Err(DomainError::invalid(format!(
                    "{principal} is neither a member of scope {scope} nor a scope nested in \
                     it, and the scope does not have `open_grants`"
                )));
            }
        }

        let held = self.links.links_of(scope).await?.len();
        if held >= self.max_links_per_scope {
            return Err(DomainError::conflict(format!(
                "scope {scope} holds {held} links, the most it may (`max_links_per_scope`): \
                 unlink one first"
            )));
        }

        let link = PolicyLink::new(
            PolicyLinkId::generate(),
            new.template,
            scope.clone(),
            resource,
            new.principal,
            creator,
        )?;
        let linked = link.linked();
        let saved = StoreExt::<PolicyLink>::add(self.links.as_ref(), link, linked)
            .raising(&self.events, cx)
            .await?;
        self.written().await;
        Ok(saved)
    }

    /// Remove the link `id` from `scope`. Asks Cedar for `"unlink-policy"` on `scope`; a
    /// link that does not exist, or belongs to another scope, is
    /// [`NotFound`](DomainError::NotFound). With `expected`, only at that version. Raises
    /// `policy.unlinked` with the removal.
    pub async fn unlink(
        &self,
        scope: &ScopeId,
        id: &PolicyLinkId,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<()> {
        cx.authorize(&request(UNLINK_ACTION, scope)).await?;
        let link = StoreExt::<PolicyLink>::load(self.links.as_ref(), id).await?;
        if link.scope() != scope {
            return Err(DomainError::not_found());
        }
        let mut envelopes = link.unlinked().envelopes(cx).map_err(encoding)?;
        self.events.enrich(&mut envelopes, cx);
        let (_, unsent) = self.links.remove_raising(id, expected, envelopes).await?;
        self.events.deliver(unsent, cx).await;
        self.written().await;
        Ok(())
    }

    /// The links of `scope`, which must exist, and every delegable template. Asks Cedar
    /// for `"read-policy-links"` on it.
    pub async fn list(&self, scope: &ScopeId, cx: &Context) -> DomainResult<LinksView> {
        cx.authorize(&request(READ_LINKS_ACTION, scope)).await?;
        StoreExt::<Scope>::load(self.scopes.as_ref(), scope).await?;
        let mut links = self.links.links_of(scope).await?;
        links.sort_by(|a, b| a.id().cmp(b.id()));
        Ok(LinksView {
            links,
            templates: self.templates.delegable_templates().await,
        })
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
    use crate::port::outbound::Authorizer;
    use crate::port::{StorePolicyLinks, StoreScopes};
    use crate::testing::RecordedEvents;

    /// Allows everything but the requests it was told to deny, and records what it was asked.
    #[derive(Default)]
    struct Recording {
        asked: Mutex<Vec<String>>,
        denied: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Authorizer for Recording {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            let asked = format!("{} {}", request.action(), request.resource().id());
            self.asked.lock().unwrap().push(asked.clone());
            if self.denied.lock().unwrap().contains(&asked) {
                return Err(AuthorizationError::denied(asked));
            }
            Ok(())
        }
    }

    struct Templates(Vec<DelegableTemplate>);

    #[async_trait]
    impl DelegableTemplates for Templates {
        async fn delegable_templates(&self) -> Vec<DelegableTemplate> {
            self.0.clone()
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

    fn id(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    fn template(id: &str, principal_slot: bool) -> DelegableTemplate {
        DelegableTemplate {
            id: id.to_string(),
            description: Some(format!("{id}, described")),
            text: format!("@id(\"{id}\") @delegable permit (…);"),
            principal_slot,
        }
    }

    struct Fixture {
        delegation: Delegation,
        scopes: Arc<StoreScopes>,
        authorizer: Arc<Recording>,
        events: Arc<RecordedEvents>,
        written: Arc<Counting>,
        cx: Context,
    }

    /// `acme` ⊃ `sales` ⊃ `emea`; `partners` beside `acme`, `open` with `open_grants`.
    /// `u-acme` is a member of `acme`, `u-emea` of `emea`, `u-partners` of `partners`.
    async fn fixture() -> Fixture {
        let scopes = Arc::new(StoreScopes::new(
            Memory::<Scope>::new(),
            Memory::<Membership>::new(),
        ));
        for scope in [
            Scope::new(id("acme")),
            Scope::new(id("partners")),
            Scope::new(id("open")).with_open_grants(true),
            Scope::new(id("sales")).with_parent(id("acme")),
            Scope::new(id("emea")).with_parent(id("sales")),
        ] {
            Store::<Scope>::insert(scopes.as_ref(), scope)
                .await
                .unwrap();
        }
        for (who, scope) in [
            ("u-acme", "acme"),
            ("u-emea", "emea"),
            ("u-partners", "partners"),
        ] {
            let mut membership = Membership::new(Member::user(who));
            membership.join(id(scope));
            Store::<Membership>::insert(scopes.as_ref(), membership)
                .await
                .unwrap();
        }
        let authorizer = Arc::new(Recording::default());
        let events = Arc::new(RecordedEvents::default());
        let written = Arc::new(Counting::default());
        let delegation = Delegation::new(
            scopes.clone(),
            Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new())),
            Arc::new(Templates(vec![
                template("scope-reader", true),
                template("public-reader", false),
            ])),
            Events::new(events.clone()),
        )
        .with_listener(written.clone());
        Fixture {
            delegation,
            scopes,
            cx: Context::new()
                .with_principal(Principal::builder("delegate").build())
                .with_authorizer(authorizer.clone()),
            authorizer,
            events,
            written,
        }
    }

    fn reader(to: Grantee) -> NewLink {
        NewLink::new("scope-reader").to(to)
    }

    #[tokio::test]
    async fn a_link_asks_cedar_is_saved_versioned_and_raises_linked() {
        let f = fixture().await;
        let saved = f
            .delegation
            .link(
                &id("acme"),
                reader(Grantee::user("u-emea")).on(id("sales")),
                &f.cx,
            )
            .await
            .unwrap();
        assert_eq!(saved.version(), Version::FIRST);
        assert_eq!(saved.template(), "scope-reader");
        assert_eq!(saved.scope(), &id("acme"));
        assert_eq!(saved.resource(), &id("sales"));
        assert_eq!(saved.created_by(), &Member::user("delegate"));
        assert!(saved.id().as_str().starts_with("link-"));
        assert_eq!(
            f.authorizer.asked.lock().unwrap().as_slice(),
            ["link-policy acme"]
        );
        assert_eq!(f.events.names(), ["policy.linked"]);
        assert_eq!(
            f.events.payloads("policy.linked")[0]["principal"],
            serde_json::json!({ "kind": "user", "id": "u-emea" })
        );
        assert!(
            f.events
                .envelopes()
                .iter()
                .all(|e| e.correlation_id() == Some(f.cx.request_id()))
        );
        assert_eq!(f.written.0.load(Ordering::SeqCst), 1);

        // `?resource` defaults to the scope; a template without `?principal` takes none.
        let open = f
            .delegation
            .link(&id("acme"), NewLink::new("public-reader"), &f.cx)
            .await
            .unwrap();
        assert_eq!(open.resource(), &id("acme"));
        assert!(open.principal().is_none());
        // A nested scope and a member through a nested scope are inside.
        f.delegation
            .link(&id("acme"), reader(Grantee::Scope(id("emea"))), &f.cx)
            .await
            .unwrap();
        f.delegation
            .link(&id("acme"), reader(Grantee::Scope(id("acme"))), &f.cx)
            .await
            .unwrap();
        assert_eq!(
            f.delegation
                .links()
                .links_of(&id("acme"))
                .await
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn a_certificate_caller_creates_links_as_itself_and_grants_only_to_members() {
        use crate::domain::{CredentialDescriptor, CredentialKind};

        let f = fixture().await;
        // A client certificate named like a user is not that user (ADR-023).
        let cx = Context::new()
            .with_principal(
                Principal::builder("delegate")
                    .build_certificate()
                    .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
            )
            .with_authorizer(f.authorizer.clone());
        let saved = f
            .delegation
            .link(&id("acme"), reader(Grantee::user("u-acme")), &cx)
            .await
            .unwrap();
        assert_eq!(saved.created_by(), &Member::certificate("delegate"));
        assert_ne!(saved.created_by(), &Member::user("delegate"));

        // `u-acme` is a member of acme as a user, not as a certificate.
        let refused = f
            .delegation
            .link(
                &id("acme"),
                reader(Grantee::Member(Member::certificate("u-acme"))),
                &cx,
            )
            .await
            .expect_err("not a member");
        assert_eq!(refused.kind(), "invalid", "{refused:?}");

        let mut membership = Membership::new(Member::certificate("u-acme"));
        membership.join(id("acme"));
        Store::<Membership>::insert(f.scopes.as_ref(), membership)
            .await
            .unwrap();
        let granted = f
            .delegation
            .link(
                &id("acme"),
                reader(Grantee::Member(Member::certificate("u-acme"))),
                &cx,
            )
            .await
            .unwrap();
        assert_eq!(
            granted.principal(),
            Some(&Grantee::Member(Member::certificate("u-acme")))
        );
    }

    #[tokio::test]
    async fn each_refusal_writes_and_raises_nothing() {
        let f = fixture().await;
        let refused = |result: DomainResult<Loaded<PolicyLink>>, kind: &str| {
            let error = result.expect_err("refused");
            assert_eq!(error.kind(), kind, "{error:?}");
            error.to_string()
        };

        // Unknown and not delegable look the same.
        let unknown = refused(
            f.delegation
                .link(
                    &id("acme"),
                    NewLink::new("admins-only").to(Grantee::user("u-acme")),
                    &f.cx,
                )
                .await,
            "invalid",
        );
        assert!(
            unknown.contains("no delegable template `admins-only`"),
            "{unknown}"
        );
        // `?resource` outside the scope, above it, or missing.
        for outside in ["partners", "emea-nowhere"] {
            refused(
                f.delegation
                    .link(
                        &id("sales"),
                        reader(Grantee::user("u-emea")).on(id(outside)),
                        &f.cx,
                    )
                    .await,
                "invalid",
            );
        }
        refused(
            f.delegation
                .link(
                    &id("sales"),
                    reader(Grantee::user("u-emea")).on(id("acme")),
                    &f.cx,
                )
                .await,
            "invalid",
        );
        // `?principal` outside: a member of the parent only, of another scope, of none;
        // a scope beside or above.
        for outsider in [
            Grantee::user("u-acme"),
            Grantee::user("u-partners"),
            Grantee::user("nobody"),
            Grantee::Scope(id("partners")),
            Grantee::Scope(id("acme")),
        ] {
            let why = refused(
                f.delegation
                    .link(&id("sales"), reader(outsider.clone()), &f.cx)
                    .await,
                "invalid",
            );
            assert!(why.contains("open_grants"), "{outsider}: {why}");
        }
        // The slot and the grantee must agree.
        refused(
            f.delegation
                .link(&id("acme"), NewLink::new("scope-reader"), &f.cx)
                .await,
            "invalid",
        );
        refused(
            f.delegation
                .link(
                    &id("acme"),
                    NewLink::new("public-reader").to(Grantee::user("u-acme")),
                    &f.cx,
                )
                .await,
            "invalid",
        );
        // A scope that does not exist; a delegate Cedar denies.
        refused(
            f.delegation
                .link(&id("nowhere"), reader(Grantee::user("u-acme")), &f.cx)
                .await,
            "not_found",
        );
        f.authorizer
            .denied
            .lock()
            .unwrap()
            .push("link-policy acme".to_string());
        refused(
            f.delegation
                .link(&id("acme"), reader(Grantee::user("u-acme")), &f.cx)
                .await,
            "forbidden",
        );

        assert!(f.delegation.links().all_links().await.unwrap().is_empty());
        assert!(f.events.names().is_empty());
        assert_eq!(f.written.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn open_grants_lets_a_delegate_grant_to_anyone() {
        let f = fixture().await;
        for anyone in [Grantee::user("nobody"), Grantee::Scope(id("partners"))] {
            f.delegation
                .link(&id("open"), reader(anyone), &f.cx)
                .await
                .unwrap();
        }
        // Still only on itself.
        let outside = f
            .delegation
            .link(
                &id("open"),
                reader(Grantee::user("nobody")).on(id("acme")),
                &f.cx,
            )
            .await;
        assert!(
            matches!(outside, Err(DomainError::Invalid { .. })),
            "{outside:?}"
        );
    }

    #[tokio::test]
    async fn max_links_per_scope_is_enforced_per_scope() {
        let mut f = fixture().await;
        f.delegation = f.delegation.clone().with_max_links_per_scope(2);
        for _ in 0..2 {
            f.delegation
                .link(&id("acme"), NewLink::new("public-reader"), &f.cx)
                .await
                .unwrap();
        }
        let full = f
            .delegation
            .link(&id("acme"), NewLink::new("public-reader"), &f.cx)
            .await;
        assert!(
            matches!(full, Err(DomainError::Conflict { .. })),
            "{full:?}"
        );
        // Links on a nested scope count against that one.
        f.delegation
            .link(&id("sales"), NewLink::new("public-reader"), &f.cx)
            .await
            .unwrap();
        assert_eq!(DEFAULT_MAX_LINKS_PER_SCOPE, 100);
    }

    #[tokio::test]
    async fn unlink_removes_raises_unlinked_and_only_within_its_scope() {
        let f = fixture().await;
        let link = f
            .delegation
            .link(&id("acme"), reader(Grantee::user("u-acme")), &f.cx)
            .await
            .unwrap();
        f.events.take();
        // Named from another scope, it is not there.
        let elsewhere = f
            .delegation
            .unlink(&id("partners"), link.id(), None, &f.cx)
            .await;
        assert!(
            matches!(elsewhere, Err(DomainError::NotFound)),
            "{elsewhere:?}"
        );
        let stale = f
            .delegation
            .unlink(&id("acme"), link.id(), Some(Version::FIRST.next()), &f.cx)
            .await;
        assert!(stale.is_err(), "{stale:?}");
        f.delegation
            .unlink(&id("acme"), link.id(), Some(Version::FIRST), &f.cx)
            .await
            .unwrap();
        assert!(f.delegation.links().all_links().await.unwrap().is_empty());
        assert_eq!(f.events.names(), ["policy.unlinked"]);
        assert_eq!(
            f.events.payloads("policy.unlinked")[0],
            serde_json::json!({ "id": link.id().as_str(), "template": "scope-reader", "scope": "acme" })
        );
        assert_eq!(f.written.0.load(Ordering::SeqCst), 2);
        assert!(
            f.authorizer
                .asked
                .lock()
                .unwrap()
                .contains(&"unlink-policy acme".to_string())
        );
        let gone = f
            .delegation
            .unlink(&id("acme"), link.id(), None, &f.cx)
            .await;
        assert!(matches!(gone, Err(DomainError::NotFound)), "{gone:?}");
    }

    #[tokio::test]
    async fn list_shows_the_scopes_links_and_the_delegable_templates_only() {
        let f = fixture().await;
        f.delegation
            .link(&id("acme"), reader(Grantee::user("u-acme")), &f.cx)
            .await
            .unwrap();
        f.delegation
            .link(&id("sales"), reader(Grantee::user("u-emea")), &f.cx)
            .await
            .unwrap();
        let view = f.delegation.list(&id("acme"), &f.cx).await.unwrap();
        assert_eq!(view.links.len(), 1);
        assert_eq!(view.links[0].scope(), &id("acme"));
        assert_eq!(
            view.templates
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["scope-reader", "public-reader"]
        );
        assert!(
            f.authorizer
                .asked
                .lock()
                .unwrap()
                .contains(&"read-policy-links acme".to_string())
        );
        let missing = f.delegation.list(&id("nowhere"), &f.cx).await;
        assert!(matches!(missing, Err(DomainError::NotFound)), "{missing:?}");
        let _ = &f.scopes;
    }
}
