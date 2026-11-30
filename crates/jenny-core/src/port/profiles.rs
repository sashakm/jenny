//! Where principals' stored attributes live (ADR-024): the [`Profiles`] port, and
//! [`StoreProfiles`], its implementation over any [`Store<Profile>`].
//!
//! jenny ships no account database: no user tables, no sign-up, no passwords. A
//! service keeps what credentials do not carry in a [`Profile`] per principal, in
//! whichever store it already has, or behind an adapter of its own (a directory, an
//! identity provider's admin API) that implements [`Profiles`].
//!
//! ```
//! use jenny_core::domain::Profile;
//! use jenny_core::memory::Memory;
//! use jenny_core::port::{Profiles, StoreProfiles};
//!
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> jenny_core::domain::DomainResult<()> {
//! let profiles = StoreProfiles::new(Memory::<Profile>::new());
//! assert!(profiles.load("u-1").await?.is_none());
//!
//! let mut profile = Profile::new("u-1");
//! profile.set_attribute("department", "editorial");
//! let saved = profiles.save(profile, None).await?;          // None: there was none yet
//!
//! let mut profile = saved.into_inner();
//! profile.set_claimed("display_name", "Ada");
//! let saved = profiles.save(profile.clone(), Some(jenny_core::port::Version::FIRST)).await?;
//! assert_eq!(saved.version().get(), 2);
//!
//! // Saved against a version that has moved on: stale.
//! assert!(profiles.save(profile, Some(jenny_core::port::Version::FIRST)).await.is_err());
//! # Ok(()) }
//! ```

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::{DomainError, DomainResult, Profile};

use super::store::{Loaded, Store, Version};

/// Loads and saves principals' [`Profile`]s, versioned.
///
/// Implemented over any store by [`StoreProfiles`]; an external directory is an
/// adapter of the service's own. Object-safe: hold an `Arc<dyn Profiles>`.
#[async_trait]
pub trait Profiles: Send + Sync + 'static {
    /// The profile of the principal `id`, with the version it was read at, or `None`
    /// when there is none.
    async fn load(&self, id: &str) -> DomainResult<Option<Loaded<Profile>>>;

    /// Store `profile` against the version it was read at: `None` when there was no
    /// profile yet, `Some` with the version [`load`](Self::load) returned otherwise.
    ///
    /// [`Stale`](DomainError::Stale) when that no longer holds: someone saved or
    /// created it in between, or removed it. Decided atomically with the write.
    async fn save(
        &self,
        profile: Profile,
        expected: Option<Version>,
    ) -> DomainResult<Loaded<Profile>>;
}

/// [`Profiles`] over any [`Store<Profile>`]: [`Memory`](crate::memory::Memory), or
/// Postgres's `PgDocuments` and NATS's `NatsKv`, unchanged. Profiles are stored under
/// their principal's id, as the aggregate kind `profile`.
pub struct StoreProfiles<S: ?Sized> {
    store: Arc<S>,
}

impl<S: Store<Profile>> StoreProfiles<S> {
    /// Profiles in `store`.
    pub fn new(store: S) -> Self {
        Self {
            store: Arc::new(store),
        }
    }
}

impl<S: Store<Profile> + ?Sized> StoreProfiles<S> {
    /// Profiles in a store shared with other code, such as an `Arc<dyn Store<Profile>>`.
    pub fn shared(store: Arc<S>) -> Self {
        Self { store }
    }

    /// The store underneath.
    pub fn store(&self) -> &Arc<S> {
        &self.store
    }
}

impl<S: ?Sized> Clone for StoreProfiles<S> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
        }
    }
}

/// The store's lost race, or an id that is gone, as the caller's stale read.
fn stale(id: &str, error: DomainError) -> DomainError {
    match error {
        DomainError::Conflict { detail } => DomainError::stale(detail),
        DomainError::NotFound => {
            DomainError::stale(format!("profile {id} was removed since it was read"))
        }
        other => other,
    }
}

#[async_trait]
impl<S: Store<Profile> + ?Sized> Profiles for StoreProfiles<S> {
    async fn load(&self, id: &str) -> DomainResult<Option<Loaded<Profile>>> {
        self.store.find(&id.to_string()).await
    }

    async fn save(
        &self,
        profile: Profile,
        expected: Option<Version>,
    ) -> DomainResult<Loaded<Profile>> {
        let id = profile.principal_id().to_string();
        match expected {
            None => self
                .store
                .insert(profile)
                .await
                .map_err(|error| match error {
                    DomainError::Conflict { .. } => DomainError::stale(format!(
                        "profile {id} was created by someone else since it was read"
                    )),
                    other => other,
                }),
            // A store's save checks the version it is handed, atomically with the write.
            Some(version) => self
                .store
                .save(Loaded::written(profile, version)?)
                .await
                .map_err(|error| stale(&id, error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    #[tokio::test]
    async fn saves_are_versioned_and_a_lost_race_is_stale() {
        let profiles = StoreProfiles::new(Memory::<Profile>::new());
        let mut profile = Profile::new("u-1");
        profile.set_attribute("level", 1);
        let first = profiles.save(profile.clone(), None).await.unwrap();
        assert_eq!(first.version(), Version::FIRST);

        // Created twice: the second never saw the first.
        let error = profiles.save(profile.clone(), None).await.unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");

        profile.set_attribute("level", 2);
        let second = profiles
            .save(profile.clone(), Some(Version::FIRST))
            .await
            .unwrap();
        assert_eq!(second.version().get(), 2);
        let loaded = profiles.load("u-1").await.unwrap().unwrap();
        assert_eq!(loaded.version().get(), 2);
        assert_eq!(loaded.attribute("level"), Some(&serde_json::json!(2)));

        // Read at 1, saved after 2: stale, and nothing was written.
        let error = profiles
            .save(profile.clone(), Some(Version::FIRST))
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");
        assert_eq!(
            profiles.load("u-1").await.unwrap().unwrap().version().get(),
            2
        );

        // Removed since it was read: stale too.
        let shared: Arc<dyn Store<Profile>> = Arc::new(Memory::<Profile>::new());
        let profiles = StoreProfiles::shared(shared.clone());
        profiles.save(Profile::new("u-2"), None).await.unwrap();
        shared.remove(&"u-2".to_string(), None).await.unwrap();
        let error = profiles
            .save(Profile::new("u-2"), Some(Version::FIRST))
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");
    }
}
