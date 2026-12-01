//! Where links of delegable templates live (ADR-025): the [`PolicyLinks`] port, and
//! [`StorePolicyLinks`], its implementation over any [`Store<PolicyLink>`]. And
//! [`DelegableTemplates`], which tells the [delegation use cases](crate::delegation)
//! which templates may be linked, without the core knowing Cedar.
//!
//! ```
//! use jenny_core::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
//! use jenny_core::domain::scope::{Member, ScopeId};
//! use jenny_core::memory::Memory;
//! use jenny_core::port::{PolicyLinks, Store, StorePolicyLinks};
//!
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> jenny_core::domain::DomainResult<()> {
//! // Memory here; `postgres.documents::<PolicyLink>()` or `nats.kv::<PolicyLink>()` alike.
//! let links = StorePolicyLinks::new(Memory::<PolicyLink>::new());
//! let acme = ScopeId::new("acme")?;
//! links.insert(PolicyLink::new(
//!     PolicyLinkId::generate(), "scope-reader", acme.clone(), acme.clone(),
//!     Some(Grantee::user("u-1")), Member::user("delegate"),
//! )?).await?;
//!
//! assert_eq!(links.links_of(&acme).await?.len(), 1);
//! assert_eq!(links.links_naming_member(&Member::user("u-1")).await?.len(), 1);
//! # Ok(()) }
//! ```

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::DomainResult;
use crate::domain::policy_link::{DelegableTemplate, PolicyLink, PolicyLinkId};
use crate::domain::query::Criteria;
use crate::domain::scope::{Member, ScopeId};

use super::outbound::EventEnvelope;
use super::scopes::list_all;
use super::store::{Loaded, Store, Version};

/// Links of delegable templates, versioned like any aggregate, with the queries the
/// authorizer's snapshot and the use cases need.
///
/// The queries have default implementations that list everything, page by page, which is
/// what every replica holds in memory anyway (ADR-025): implement them yourself only for
/// a store that can do better. Object-safe: hold an `Arc<dyn PolicyLinks>`.
#[async_trait]
pub trait PolicyLinks: Store<PolicyLink> {
    /// Every link.
    async fn all_links(&self) -> DomainResult<Vec<PolicyLink>> {
        list_all::<PolicyLink, _>(self).await
    }

    /// The links that belong to `scope`: those linked in it, and counted against it.
    async fn links_of(&self, scope: &ScopeId) -> DomainResult<Vec<PolicyLink>> {
        let mut links = self.all_links().await?;
        links.retain(|link| link.scope() == scope);
        Ok(links)
    }

    /// The links that name `scope` anywhere: as their own, as `?resource`, or as
    /// `?principal`.
    async fn links_naming_scope(&self, scope: &ScopeId) -> DomainResult<Vec<PolicyLink>> {
        let mut links = self.all_links().await?;
        links.retain(|link| link.names_scope(scope));
        Ok(links)
    }

    /// The links that grant to `member` by name.
    async fn links_naming_member(&self, member: &Member) -> DomainResult<Vec<PolicyLink>> {
        let mut links = self.all_links().await?;
        links.retain(|link| link.names_member(member));
        Ok(links)
    }
}

/// The templates a delegate may link, as the policies in force say. Cedar's authorizer
/// implements it (jenny-security's `CedarAuthorizer`), from the snapshot it evaluates.
#[async_trait]
pub trait DelegableTemplates: Send + Sync + 'static {
    /// Every delegable template, in load order.
    async fn delegable_templates(&self) -> Vec<DelegableTemplate>;
}

/// [`PolicyLinks`] over a [`Store<PolicyLink>`]: [`Memory`](crate::memory::Memory), or
/// Postgres's `PgDocuments` and NATS's `NatsKv`, unchanged. Links are stored under their
/// id as the kind `policy_link`. Every write is the store's own, so a Postgres store with
/// an outbox commits the events raised with it.
#[derive(Clone)]
pub struct StorePolicyLinks {
    links: Arc<dyn Store<PolicyLink>>,
}

impl StorePolicyLinks {
    pub fn new(links: impl Store<PolicyLink>) -> Self {
        Self::shared(Arc::new(links))
    }

    /// The same over a store shared with other code.
    pub fn shared(links: Arc<dyn Store<PolicyLink>>) -> Self {
        Self { links }
    }
}

impl std::fmt::Debug for StorePolicyLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePolicyLinks").finish_non_exhaustive()
    }
}

#[async_trait]
impl Store<PolicyLink> for StorePolicyLinks {
    async fn find(&self, id: &PolicyLinkId) -> DomainResult<Option<Loaded<PolicyLink>>> {
        self.links.find(id).await
    }

    async fn insert(&self, link: PolicyLink) -> DomainResult<Loaded<PolicyLink>> {
        self.links.insert(link).await
    }

    async fn save(&self, link: Loaded<PolicyLink>) -> DomainResult<Loaded<PolicyLink>> {
        self.links.save(link).await
    }

    async fn remove(
        &self,
        id: &PolicyLinkId,
        expected: Option<Version>,
    ) -> DomainResult<PolicyLink> {
        self.links.remove(id, expected).await
    }

    async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<PolicyLink>> {
        self.links.list(criteria).await
    }

    async fn insert_raising(
        &self,
        link: PolicyLink,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(Loaded<PolicyLink>, Vec<EventEnvelope>)> {
        self.links.insert_raising(link, events).await
    }

    async fn save_raising(
        &self,
        link: Loaded<PolicyLink>,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(Loaded<PolicyLink>, Vec<EventEnvelope>)> {
        self.links.save_raising(link, events).await
    }

    async fn remove_raising(
        &self,
        id: &PolicyLinkId,
        expected: Option<Version>,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(PolicyLink, Vec<EventEnvelope>)> {
        self.links.remove_raising(id, expected, events).await
    }
}

impl PolicyLinks for StorePolicyLinks {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    #[tokio::test]
    async fn store_policy_links_round_trip_in_memory() {
        let links = StorePolicyLinks::new(Memory::<PolicyLink>::new());
        crate::testing::policy_links::round_trip(&links).await;
    }
}
