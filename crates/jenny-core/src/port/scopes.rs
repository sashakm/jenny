//! Where scopes and memberships live (ADR-025): the [`Scopes`] port, and
//! [`StoreScopes`], its implementation over any [`Store<Scope>`] and
//! [`Store<Membership>`].
//!
//! The port is the domain's language over the two stores: every scope, every membership,
//! a scope's children and its members. Cedar's authorizer reads the first two into its
//! snapshot; the [use cases](crate::scopes) ask the last two before deleting a scope.
//!
//! ```
//! use jenny_core::domain::scope::{Member, Membership, Scope, ScopeId};
//! use jenny_core::memory::Memory;
//! use jenny_core::port::{Scopes, Store, StoreScopes};
//!
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> jenny_core::domain::DomainResult<()> {
//! // Memory here; `postgres.documents::<Scope>()` or `nats.kv::<Scope>()` alike.
//! let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
//! let acme = ScopeId::new("acme")?;
//! scopes.insert(Scope::new(acme.clone())).await?;
//! scopes.insert(Scope::new(ScopeId::new("sales")?).with_parent(acme.clone())).await?;
//! let mut membership = Membership::new(Member::user("u-1"));
//! membership.join(acme.clone());
//! scopes.insert(membership).await?;
//!
//! assert_eq!(scopes.all_scopes().await?.len(), 2);
//! assert_eq!(scopes.children(&acme).await?[0].id().as_str(), "sales");
//! assert_eq!(scopes.members(&acme).await?, [Member::user("u-1")]);
//! # Ok(()) }
//! ```

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::query::{Criteria, MAX_PAGE_SIZE, Page};
use crate::domain::scope::{Member, Membership, Scope, ScopeId};
use crate::domain::{Aggregate, DomainResult};

use super::outbound::EventEnvelope;
use super::store::{Loaded, Store, Version};

/// Scopes and memberships, versioned like any aggregate, with the queries the snapshot
/// and the use cases need.
///
/// It extends [`Store<Scope>`] and [`Store<Membership>`]; name the one meant where both
/// fit (`Store::<Scope>::find(&scopes, &id)`). The queries have default implementations
/// that list everything, page by page, which is what every replica holds in memory
/// anyway (ADR-025): implement them yourself only for a store that can do better.
/// Object-safe: hold an `Arc<dyn Scopes>`.
#[async_trait]
pub trait Scopes: Store<Scope> + Store<Membership> {
    /// Every scope.
    async fn all_scopes(&self) -> DomainResult<Vec<Scope>> {
        list_all::<Scope, _>(self).await
    }

    /// Every membership, empty ones included.
    async fn all_memberships(&self) -> DomainResult<Vec<Membership>> {
        list_all::<Membership, _>(self).await
    }

    /// The scopes directly nested in `scope`.
    async fn children(&self, scope: &ScopeId) -> DomainResult<Vec<Scope>> {
        let mut children = self.all_scopes().await?;
        children.retain(|child| child.parents().contains(scope));
        Ok(children)
    }

    /// The direct members of `scope`.
    async fn members(&self, scope: &ScopeId) -> DomainResult<Vec<Member>> {
        Ok(self
            .all_memberships()
            .await?
            .into_iter()
            .filter(|membership| membership.is_member_of(scope))
            .map(|membership| membership.member().clone())
            .collect())
    }
}

/// A policy, template or linked policy in force that names a scope as an entity
/// literal (`Scope::"<id>"`), as [`ScopePolicies`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolicyReference {
    /// The id of the policy, template or link.
    pub policy: String,
    /// The scope it names.
    pub scope: ScopeId,
    /// Whether it is a `forbid`.
    pub forbid: bool,
}

/// Which policies in force name which scopes. Cedar's authorizer implements it
/// (jenny-security's `CedarAuthorizer`), from the policy set it evaluates. Merging a scope
/// asks it ([`ScopeAdmin::merge`](crate::scopes::ScopeAdmin::merge)), so that no policy
/// silently stops matching.
#[async_trait]
pub trait ScopePolicies: Send + Sync + 'static {
    /// Every static policy, template and linked policy that names one of `scopes` as an
    /// entity literal, anywhere in its head or conditions, or as a link's slot value.
    ///
    /// Fails when a policy's literals cannot be read, so a merge is refused rather than
    /// run as if that policy named nothing. The answer is this replica's policy set: a
    /// newer set another replica has loaded is not seen.
    async fn policies_naming(
        &self,
        scopes: &BTreeSet<ScopeId>,
    ) -> DomainResult<Vec<PolicyReference>>;
}

/// Told after every write the [scope use cases](crate::scopes::ScopeAdmin) made, so that
/// what reads scopes in this process (Cedar's authorizer) can see the change at once.
#[async_trait]
pub trait ScopeListener: Send + Sync + 'static {
    /// Scopes or memberships were written.
    async fn changed(&self);
}

/// Every aggregate in `store`, page by page.
pub(crate) async fn list_all<A, S>(store: &S) -> DomainResult<Vec<A>>
where
    A: Aggregate,
    S: Store<A> + ?Sized,
{
    let mut all = Vec::new();
    for number in 1.. {
        let page = store
            .list(&Criteria::new().with_page(Page::new(Some(number), Some(MAX_PAGE_SIZE))))
            .await?;
        let short = page.len() < MAX_PAGE_SIZE as usize;
        all.extend(page);
        if short {
            break;
        }
    }
    Ok(all)
}

/// [`Scopes`] over a [`Store<Scope>`] and a [`Store<Membership>`]:
/// [`Memory`](crate::memory::Memory), or Postgres's `PgDocuments` and NATS's `NatsKv`,
/// unchanged. Scopes are stored under their id as the kind `scope`, memberships under
/// their [`Member`] key as the kind `membership`. Every write is the store's own, so
/// a Postgres store with an outbox commits the events raised with it.
#[derive(Clone)]
pub struct StoreScopes {
    scopes: Arc<dyn Store<Scope>>,
    memberships: Arc<dyn Store<Membership>>,
}

impl StoreScopes {
    /// Scopes in `scopes`, memberships in `memberships`.
    pub fn new(scopes: impl Store<Scope>, memberships: impl Store<Membership>) -> Self {
        Self::shared(Arc::new(scopes), Arc::new(memberships))
    }

    /// The same over stores shared with other code.
    pub fn shared(scopes: Arc<dyn Store<Scope>>, memberships: Arc<dyn Store<Membership>>) -> Self {
        Self {
            scopes,
            memberships,
        }
    }
}

impl std::fmt::Debug for StoreScopes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreScopes").finish_non_exhaustive()
    }
}

/// A [`Store`] that hands every call to `self.$field`.
macro_rules! delegate_store {
    ($aggregate:ty, $field:ident) => {
        #[async_trait]
        impl Store<$aggregate> for StoreScopes {
            async fn find(
                &self,
                id: &<$aggregate as Aggregate>::Id,
            ) -> DomainResult<Option<Loaded<$aggregate>>> {
                self.$field.find(id).await
            }

            async fn insert(&self, aggregate: $aggregate) -> DomainResult<Loaded<$aggregate>> {
                self.$field.insert(aggregate).await
            }

            async fn save(
                &self,
                aggregate: Loaded<$aggregate>,
            ) -> DomainResult<Loaded<$aggregate>> {
                self.$field.save(aggregate).await
            }

            async fn remove(
                &self,
                id: &<$aggregate as Aggregate>::Id,
                expected: Option<Version>,
            ) -> DomainResult<$aggregate> {
                self.$field.remove(id, expected).await
            }

            async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<$aggregate>> {
                self.$field.list(criteria).await
            }

            async fn insert_raising(
                &self,
                aggregate: $aggregate,
                events: Vec<EventEnvelope>,
            ) -> DomainResult<(Loaded<$aggregate>, Vec<EventEnvelope>)> {
                self.$field.insert_raising(aggregate, events).await
            }

            async fn save_raising(
                &self,
                aggregate: Loaded<$aggregate>,
                events: Vec<EventEnvelope>,
            ) -> DomainResult<(Loaded<$aggregate>, Vec<EventEnvelope>)> {
                self.$field.save_raising(aggregate, events).await
            }

            async fn remove_raising(
                &self,
                id: &<$aggregate as Aggregate>::Id,
                expected: Option<Version>,
                events: Vec<EventEnvelope>,
            ) -> DomainResult<($aggregate, Vec<EventEnvelope>)> {
                self.$field.remove_raising(id, expected, events).await
            }
        }
    };
}

delegate_store!(Scope, scopes);
delegate_store!(Membership, memberships);

impl Scopes for StoreScopes {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    #[tokio::test]
    async fn store_scopes_round_trip_in_memory() {
        let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
        crate::testing::scopes::round_trip(&scopes).await;
    }
}
