//! The ambient facts about an invocation, independent of how it arrived.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::{DomainError, Label, Principal};
use crate::port::outbound::{AccessRequest, Authorizer};

/// Everything a use case may want to know about the call that is not part of the
/// call's input.
///
/// A driving adapter builds one of these per invocation and passes it by reference.
/// Keeping it separate from the input is what lets a use case take a plain domain
/// command as its argument — no envelope to unwrap, no framework type threaded
/// through the domain's own signatures:
///
/// ```
/// # use jenny_core::domain::DomainResult;
/// # use jenny_core::port::Context;
/// # use jenny_core::port::outbound::{AccessRequest, Resource};
/// # struct ArchiveNote(u32);
/// # struct Note { id: u32, owner: String }
/// # async fn load(id: u32) -> DomainResult<Note> { Ok(Note { id, owner: "u-7".into() }) }
/// async fn archive(cmd: ArchiveNote, cx: &Context) -> DomainResult<()> {
///     let note = load(cmd.0).await?;
///     // fine-grained authorization, the same on every transport
///     cx.authorize(&AccessRequest::new(
///         "archive",
///         Resource::new("Note", note.id).with_attribute("owner", &note.owner),
///     ))
///     .await?;
///     tracing::info!(request_id = %cx.request_id(), actor = %cx.require_principal()?, "archiving note");
///     Ok(())
/// }
/// ```
///
/// The same context type is produced by every driving adapter, so a use case written
/// against it works unchanged whether it was reached over HTTP, off a message queue,
/// or from a scheduled task.
#[derive(Default)]
pub struct Context {
    request_id: Uuid,
    principal: Option<Principal>,
    authorizer: Option<Arc<dyn Authorizer>>,
    labels: Vec<Label>,
    extensions: Extensions,
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("request_id", &self.request_id)
            .field("principal", &self.principal)
            .field("authorizer", &self.authorizer.is_some())
            .field("labels", &self.labels)
            .field("extensions", &self.extensions)
            .finish()
    }
}

impl Context {
    /// A context for a brand-new invocation, with a freshly minted request id.
    pub fn new() -> Self {
        Self {
            request_id: Uuid::new_v4(),
            principal: None,
            authorizer: None,
            labels: Vec::new(),
            extensions: Extensions::new(),
        }
    }

    /// Correlates this invocation across logs, traces and downstream calls.
    pub fn request_id(&self) -> Uuid {
        self.request_id
    }

    /// Who is calling, if the adapter authenticated them.
    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_ref()
    }

    /// Who is calling, failing with [`DomainError::Unauthenticated`] if nobody is.
    ///
    /// The idiomatic first line of a use case that is only meaningful for a known
    /// caller.
    pub fn require_principal(&self) -> Result<&Principal, DomainError> {
        self.principal
            .as_ref()
            .ok_or_else(|| DomainError::unauthenticated("no authenticated principal"))
    }

    /// The policy engine this invocation is checked against, if the adapter attached one.
    pub fn authorizer(&self) -> Option<&dyn Authorizer> {
        self.authorizer.as_deref()
    }

    /// Ask the attached [`Authorizer`] whether the caller may do `request`.
    ///
    /// Fails with [`DomainError::Unauthenticated`] when nobody is calling,
    /// [`DomainError::Forbidden`] when the policies deny it,
    /// [`DomainError::Unavailable`] (with the authorizer's `retry_after`) when the
    /// authorizer cannot decide now, such as while its stored scopes are stale, and
    /// [`DomainError::Internal`] when no authorizer was attached, because a use case that
    /// asks has to get an answer: silently allowing it would be the worst outcome.
    /// Every adapter answers `Unavailable` as its protocol's "try again later": 503 with
    /// `Retry-After`, `UNAVAILABLE`, a delayed redelivery.
    pub async fn authorize(&self, request: &AccessRequest) -> Result<(), DomainError> {
        let principal = self.require_principal()?;
        let authorizer = self
            .authorizer
            .as_deref()
            .ok_or_else(|| DomainError::internal("no authorizer is attached to this context"))?;
        Ok(authorizer.authorize(principal, request).await?)
    }

    pub fn labels(&self) -> &[Label] {
        &self.labels
    }

    /// Read a value some earlier layer attached. See [`Extensions`].
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.extensions.get()
    }

    /// Attach a value, replacing any previous value of the same type.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> Option<T> {
        self.extensions.insert(value)
    }

    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    pub fn with_request_id(mut self, id: Uuid) -> Self {
        self.request_id = id;
        self
    }

    /// Set who is calling. Their credential's [expiry](crate::domain::CredentialDescriptor::expires_at),
    /// when it has one, becomes the context's [`CredentialExpiry`]; any expiry recorded
    /// before is dropped, as it was another credential's.
    pub fn with_principal(mut self, principal: Principal) -> Self {
        match principal
            .credential()
            .and_then(|credential| credential.expires_at())
        {
            Some(at) => {
                self.extensions.insert(CredentialExpiry(at));
            }
            None => {
                self.extensions.remove::<CredentialExpiry>();
            }
        }
        self.principal = Some(principal);
        self
    }

    /// When the credential the caller authenticated with expires, if it does: what a
    /// long-lived response, such as a stream, ends at (ADR-022).
    pub fn credential_expiry(&self) -> Option<DateTime<Utc>> {
        self.get::<CredentialExpiry>().map(|expiry| expiry.0)
    }

    pub fn with_authorizer(mut self, authorizer: Arc<dyn Authorizer>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    pub fn with_labels(mut self, labels: impl IntoIterator<Item = Label>) -> Self {
        self.labels.extend(labels);
        self
    }

    /// Builder form of [`insert`](Self::insert).
    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.extensions.insert(value);
        self
    }

    /// What this context hands to another context for the same call: its request id,
    /// principal (and so the credential's expiry), authorizer and labels. Extensions are
    /// not carried, as they cannot be copied. See [`ContextSeed`].
    pub fn seed(&self) -> ContextSeed {
        // Destructured so that a field added to `Context` has to be decided on here.
        let Context {
            request_id,
            principal,
            authorizer,
            labels,
            extensions: _,
        } = self;
        ContextSeed {
            request_id: *request_id,
            principal: principal.clone(),
            authorizer: authorizer.clone(),
            labels: labels.clone(),
        }
    }

    /// Another context for the same call: [`seed`](Self::seed)'s, without the
    /// extensions.
    pub fn derive(&self) -> Context {
        self.seed().context()
    }
}

/// The part of a [`Context`] that can be copied: what a long-lived response, such as a
/// stream, keeps to make a context for each read it does later. `Context` itself is not
/// `Clone`, because its [`Extensions`] hold values of any type.
///
/// ```
/// use jenny_core::domain::{Label, Principal};
/// use jenny_core::port::Context;
///
/// let cx = Context::new()
///     .with_principal(Principal::builder("u-1").build())
///     .with_labels([Label::new("tier", "gold")]);
/// let seed = cx.seed();
/// let again = seed.context();
/// assert_eq!(again.request_id(), cx.request_id());
/// assert_eq!(again.principal(), cx.principal());
/// assert_eq!(again.labels(), cx.labels());
/// ```
#[derive(Clone)]
pub struct ContextSeed {
    request_id: Uuid,
    principal: Option<Principal>,
    authorizer: Option<Arc<dyn Authorizer>>,
    labels: Vec<Label>,
}

impl ContextSeed {
    /// A fresh context with the seed's request id, principal, authorizer and labels.
    pub fn context(&self) -> Context {
        let mut cx = Context::new()
            .with_request_id(self.request_id)
            .with_labels(self.labels.iter().cloned());
        if let Some(principal) = &self.principal {
            cx = cx.with_principal(principal.clone());
        }
        if let Some(authorizer) = &self.authorizer {
            cx = cx.with_authorizer(authorizer.clone());
        }
        cx
    }
}

impl fmt::Debug for ContextSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextSeed")
            .field("request_id", &self.request_id)
            .field("principal", &self.principal)
            .field("authorizer", &self.authorizer.is_some())
            .field("labels", &self.labels)
            .finish()
    }
}

/// When the credential a [`Context`]'s principal authenticated with expires: a JWT's,
/// signed or stored API key's or introspected token's `exp`, a client certificate's
/// `notAfter` (ADR-022, decision 7). A credential without an expiry records none.
///
/// Authenticators put it on the [`CredentialDescriptor`](crate::domain::CredentialDescriptor)
/// they return, and [`Context::with_principal`] records it here, so every driving
/// adapter gets it without asking. Read it with [`Context::credential_expiry`].
///
/// ```
/// use jenny_core::domain::{CredentialDescriptor, CredentialKind, Principal};
/// use jenny_core::port::Context;
///
/// let key = CredentialDescriptor::new(CredentialKind::SignedKey).with_expires_at_unix(1_900_000_000);
/// let cx = Context::new().with_principal(Principal::builder("u-1").build().with_credential(key));
/// assert_eq!(cx.credential_expiry().map(|at| at.timestamp()), Some(1_900_000_000));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CredentialExpiry(pub DateTime<Utc>);

type AnyMap = HashMap<TypeId, Box<dyn Any + Send + Sync>>;

/// A map keyed by type rather than by name.
///
/// Used for the things a middleware or the composition root wants to hand further in
/// without every intermediate signature having to mention them — a resolved tenant, a
/// trace parent, a connection pool. Each type may appear once; inserting the same type
/// again replaces it.
///
/// ```
/// use jenny_core::port::Extensions;
///
/// #[derive(Debug, PartialEq)]
/// struct TenantId(String);
///
/// let mut ext = Extensions::new();
/// ext.insert(TenantId("acme".into()));
/// assert_eq!(ext.get::<TenantId>(), Some(&TenantId("acme".into())));
/// ```
#[derive(Default)]
pub struct Extensions {
    map: AnyMap,
}

impl Extensions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a value, returning the previous one of the same type if there was one.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> Option<T> {
        self.map
            .insert(TypeId::of::<T>(), Box::new(value))
            .and_then(|prev| prev.downcast::<T>().ok().map(|b| *b))
    }

    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.map
            .get(&TypeId::of::<T>())
            .and_then(|b| b.downcast_ref::<T>())
    }

    pub fn get_mut<T: Send + Sync + 'static>(&mut self) -> Option<&mut T> {
        self.map
            .get_mut(&TypeId::of::<T>())
            .and_then(|b| b.downcast_mut::<T>())
    }

    pub fn remove<T: Send + Sync + 'static>(&mut self) -> Option<T> {
        self.map
            .remove(&TypeId::of::<T>())
            .and_then(|b| b.downcast::<T>().ok().map(|b| *b))
    }

    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.map.contains_key(&TypeId::of::<T>())
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions")
            .field("len", &self.map.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct A(u32);
    #[derive(Debug, PartialEq)]
    struct B(&'static str);

    #[test]
    fn the_principals_credential_expiry_is_recorded_and_replaced_with_it() {
        use crate::domain::{CredentialDescriptor, CredentialKind};
        let expiring = |seconds| {
            Principal::builder("u-1").build().with_credential(
                CredentialDescriptor::new(CredentialKind::JsonWebToken)
                    .with_expires_at_unix(seconds),
            )
        };
        let cx = Context::new().with_principal(expiring(1_900_000_000));
        let at = cx.credential_expiry().unwrap();
        assert_eq!(at.timestamp(), 1_900_000_000);
        assert_eq!(cx.get::<CredentialExpiry>(), Some(&CredentialExpiry(at)));

        // Another principal is another credential: its expiry, or none.
        let cx = cx.with_principal(expiring(2_000_000_000));
        assert_eq!(cx.credential_expiry().unwrap().timestamp(), 2_000_000_000);
        let never = Principal::builder("u-1")
            .build()
            .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey));
        assert_eq!(cx.with_principal(never).credential_expiry(), None);
        assert_eq!(
            Context::new()
                .with_principal(Principal::builder("u-1").build())
                .credential_expiry(),
            None
        );
        // Beyond what chrono represents: none, rather than a wrong time.
        assert_eq!(
            CredentialDescriptor::new(CredentialKind::ApiKey)
                .with_expires_at_unix(u64::MAX)
                .expires_at(),
            None
        );
    }

    #[test]
    fn a_fresh_context_has_an_id_and_nothing_else() {
        let cx = Context::new();
        assert_ne!(cx.request_id(), Uuid::nil());
        assert!(cx.principal().is_none());
        assert!(cx.labels().is_empty());
        assert!(cx.extensions().is_empty());
    }

    #[test]
    fn require_principal_reports_unauthenticated_when_absent() {
        let cx = Context::new();
        assert!(matches!(
            cx.require_principal().unwrap_err(),
            DomainError::Unauthenticated { .. }
        ));

        let cx = cx.with_principal(Principal::builder("u-1").build());
        assert_eq!(cx.require_principal().unwrap().id(), "u-1");
    }

    struct OwnerOnly;

    #[async_trait::async_trait]
    impl Authorizer for OwnerOnly {
        async fn authorize(
            &self,
            principal: &Principal,
            request: &AccessRequest,
        ) -> Result<(), crate::domain::AuthorizationError> {
            if request.resource().attributes().get("owner")
                == Some(&serde_json::json!(principal.id()))
            {
                Ok(())
            } else {
                Err(crate::domain::AuthorizationError::denied("not the owner"))
            }
        }
    }

    fn archive_note_of(owner: &str) -> AccessRequest {
        AccessRequest::new(
            "archive",
            crate::port::outbound::Resource::new("Note", 1).with_attribute("owner", owner),
        )
    }

    #[tokio::test]
    async fn a_derived_context_carries_everything_but_the_extensions() {
        use crate::domain::{CredentialDescriptor, CredentialKind};
        let principal = Principal::builder("u-1").build().with_credential(
            CredentialDescriptor::new(CredentialKind::JsonWebToken)
                .with_expires_at_unix(1_900_000_000),
        );
        let cx = Context::new()
            .with_principal(principal.clone())
            .with_authorizer(Arc::new(OwnerOnly))
            .with_labels([Label::new("tier", "gold")])
            .with(A(1));

        let id = cx.request_id();
        let seed = cx.seed();
        drop(cx);
        for derived in [seed.context(), seed.clone().context().derive()] {
            assert_eq!(derived.request_id(), id);
            assert_eq!(derived.principal(), Some(&principal));
            assert_eq!(
                derived.credential_expiry().map(|at| at.timestamp()),
                Some(1_900_000_000)
            );
            assert_eq!(derived.labels(), [Label::new("tier", "gold")]);
            assert!(derived.authorize(&archive_note_of("u-1")).await.is_ok());
            assert!(derived.authorize(&archive_note_of("u-2")).await.is_err());
            assert_eq!(derived.get::<A>(), None);
        }

        let derived = Context::new().with(B("only here")).derive();
        assert_eq!(derived.principal(), None);
        assert!(derived.authorizer().is_none());
        assert!(derived.extensions().is_empty());
    }

    #[tokio::test]
    async fn authorize_asks_the_attached_authorizer() {
        let cx = Context::new()
            .with_principal(Principal::builder("u-1").build())
            .with_authorizer(Arc::new(OwnerOnly));
        assert!(cx.authorize(&archive_note_of("u-1")).await.is_ok());
        assert!(matches!(
            cx.authorize(&archive_note_of("u-2")).await.unwrap_err(),
            DomainError::Forbidden { .. }
        ));
    }

    struct CannotDecide;

    #[async_trait::async_trait]
    impl Authorizer for CannotDecide {
        async fn authorize(
            &self,
            _: &Principal,
            _: &AccessRequest,
        ) -> Result<(), crate::domain::AuthorizationError> {
            Err(crate::domain::AuthorizationError::unavailable(
                "the scopes have not loaded yet",
                std::time::Duration::from_secs(10),
            ))
        }
    }

    #[tokio::test]
    async fn an_authorizer_that_cannot_decide_is_unavailable_not_forbidden() {
        let cx = Context::new()
            .with_principal(Principal::builder("u-1").build())
            .with_authorizer(Arc::new(CannotDecide));
        let error = cx.authorize(&archive_note_of("u-1")).await.unwrap_err();
        assert!(
            matches!(&error, DomainError::Unavailable { detail, .. } if detail == "the scopes have not loaded yet"),
            "{error:?}"
        );
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(10))
        );
    }

    #[tokio::test]
    async fn authorize_fails_closed() {
        let anonymous = Context::new().with_authorizer(Arc::new(OwnerOnly));
        assert!(matches!(
            anonymous
                .authorize(&archive_note_of("u-1"))
                .await
                .unwrap_err(),
            DomainError::Unauthenticated { .. }
        ));

        let unwired = Context::new().with_principal(Principal::builder("u-1").build());
        assert!(matches!(
            unwired
                .authorize(&archive_note_of("u-1"))
                .await
                .unwrap_err(),
            DomainError::Internal { .. }
        ));
    }

    #[test]
    fn builders_compose() {
        let id = Uuid::new_v4();
        let cx = Context::new()
            .with_request_id(id)
            .with_labels([Label::new("source", "test")])
            .with(A(7));
        assert_eq!(cx.request_id(), id);
        assert_eq!(cx.labels().len(), 1);
        assert_eq!(cx.get::<A>(), Some(&A(7)));
    }

    #[test]
    fn extensions_are_keyed_by_type() {
        let mut ext = Extensions::new();
        assert!(ext.is_empty());
        ext.insert(A(7));
        ext.insert(B("hello"));
        assert_eq!(ext.len(), 2);
        assert_eq!(ext.get::<A>(), Some(&A(7)));
        assert_eq!(ext.get::<B>(), Some(&B("hello")));
        assert!(ext.contains::<A>());
    }

    #[test]
    fn inserting_the_same_type_replaces_and_returns_the_old_value() {
        let mut ext = Extensions::new();
        assert_eq!(ext.insert(A(1)), None);
        assert_eq!(ext.insert(A(2)), Some(A(1)));
        assert_eq!(ext.get::<A>(), Some(&A(2)));
    }

    #[test]
    fn values_can_be_mutated_removed_and_cleared() {
        let mut ext = Extensions::new();
        ext.insert(A(1));
        if let Some(a) = ext.get_mut::<A>() {
            a.0 = 99;
        }
        assert_eq!(ext.get::<A>(), Some(&A(99)));
        assert_eq!(ext.remove::<A>(), Some(A(99)));
        assert!(!ext.contains::<A>());

        ext.insert(B("x"));
        ext.clear();
        assert!(ext.is_empty());
    }
}
