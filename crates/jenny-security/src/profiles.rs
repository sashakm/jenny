//! Stored profiles (ADR-024): the cache identity resolution reads them through, and the
//! use cases that write them.
//!
//! A [`Profile`] keeps what credentials do not carry: `attributes`, written by admins and
//! sync jobs and trusted, and `claimed`, written by the user. The
//! [identity schema](crate::identity) reads the first through `{ profile: <name> }`
//! sources and the second for its `user_editable` attributes, which a policy sees only
//! as `principal.claimed.<name>`.
//!
//! ### The cache
//!
//! [`CachedProfiles`] wraps any [`Profiles`] and is what
//! [`IdentityAuthenticator::with_profiles`](crate::IdentityAuthenticator::with_profiles)
//! resolves principals with. Per principal id, under `security.identity.profiles` in a
//! jenny-server configuration:
//!
//! ```yaml
//! security:
//!   identity:
//!     profiles:
//!       cache_ttl: 60s     # the default
//!       failure_ttl: 5s    # the default
//! ```
//!
//! - a profile is served from the cache for at most `cache_ttl`, and never after;
//! - a write through the same [`CachedProfiles`] drops its entry, so this process sees
//!   it at once; another replica sees it within `cache_ttl` (there is no cross-replica
//!   invalidation);
//! - a load that fails leaves the profile's attributes and claimed values absent, so a
//!   policy that needs one denies; it is logged at `warn` and remembered for
//!   `failure_ttl`, so a store that is down is not asked on every request.
//!
//! ### Who writes
//!
//! [`UserProfiles`] holds the use cases. A user reads and changes their own claimed
//! values ([`read_own`](UserProfiles::read_own), [`update_own`](UserProfiles::update_own)),
//! which jenny-server serves as `GET` and `PATCH <framework_path>/me/profile`. Admins
//! and sync jobs write either map with [`update`](UserProfiles::update) from routes or
//! tasks of their own; each asks Cedar first:
//!
//! | Use case | Action | Resource |
//! |---|---|---|
//! | `read_own` | `"read-own-profile"` | `Profile::"<caller id>"` |
//! | `update_own` | `"write-own-profile"` | `Profile::"<caller id>"` |
//! | `update` | `"write-profile"` | `Profile::"<target id>"` |
//!
//! ```cedar
//! permit (principal, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);
//! permit (principal in Role::"Admin", action == Action::"write-profile", resource);
//! ```
//!
//! With a Cedar schema, declare what they ask about:
//!
//! ```cedarschema
//! entity Profile;
//! action "read-own-profile", "write-own-profile", "write-profile"
//!   appliesTo { principal: [User], resource: [Profile] };
//! ```
//!
//! The service's own system principals have no profile of their own, a caller
//! authenticated by a signed API key is a snapshot of its owner, and one authenticated
//! by a client certificate is never the user of its id, whose profile is stored under
//! that id (ADR-023 Decisions 5), so all three are refused `read_own` and `update_own`
//! before Cedar is asked. Every write is versioned: it
//! names the version it read (an `If-Match`), or is checked against the version loaded
//! just before, and a lost race is [`Stale`](DomainError::Stale).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use tokio::time::Instant;
use tracing::warn;

use jenny_core::domain::{
    CredentialKind, DomainError, DomainResult, Principal, Profile, ValidationErrors,
};
use jenny_core::port::outbound::{AccessRequest, Resource};
use jenny_core::port::{Context, Loaded, Profiles, Version};

use crate::identity::IdentitySchema;

/// The action [`UserProfiles::read_own`] asks Cedar about.
pub const READ_OWN_ACTION: &str = "read-own-profile";
/// The action [`UserProfiles::update_own`] asks Cedar about.
pub const WRITE_OWN_ACTION: &str = "write-own-profile";
/// The action [`UserProfiles::update`] asks Cedar about.
pub const WRITE_ACTION: &str = "write-profile";
/// The entity kind of the resource every profile use case asks about:
/// `Profile::"<principal id>"`.
pub const PROFILE_KIND: &str = "Profile";

/// The default of `security.identity.profiles.cache_ttl`.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(60);
/// The default of `security.identity.profiles.failure_ttl`.
pub const DEFAULT_FAILURE_TTL: Duration = Duration::from_secs(5);

/// `security.identity.profiles`: how long profiles are cached. Durations take `60s`,
/// `5m`, `1h` or seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfilesConfig {
    /// How long a loaded profile is served from the cache, counted from when its load
    /// began. `0` caches no loaded profile; failures still follow `failure_ttl`.
    #[serde(deserialize_with = "duration")]
    pub cache_ttl: Duration,
    /// How long a failed load is remembered, its attributes absent meanwhile.
    #[serde(deserialize_with = "duration")]
    pub failure_ttl: Duration,
}

impl Default for ProfilesConfig {
    fn default() -> Self {
        Self {
            cache_ttl: DEFAULT_CACHE_TTL,
            failure_ttl: DEFAULT_FAILURE_TTL,
        }
    }
}

fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    crate::authentication::signed_key::deserialize_duration(deserializer)?
        .ok_or_else(|| serde::de::Error::custom("a duration is required: `60s`, `5m` or seconds"))
}

/// What the cache holds for one principal.
#[derive(Clone)]
enum Cached {
    /// Loaded: the profile, or `None` when there is none.
    Loaded(Option<Arc<Profile>>),
    /// The load failed.
    Failed,
}

struct Entry {
    cached: Cached,
    until: Instant,
}

/// Above this many entries, expired ones are swept on the next insert.
const SWEEP_ABOVE: usize = 4096;

/// [`Profiles`] with a per-principal cache in front, for identity resolution. See the
/// [module](self#the-cache).
///
/// [`load`](Profiles::load) and [`save`](Profiles::save) go to the store, so a use case
/// reads the current version; `save` then drops the principal's entry.
/// [`cached`](Self::cached) is what resolution reads.
pub struct CachedProfiles {
    inner: Arc<dyn Profiles>,
    config: ProfilesConfig,
    entries: Mutex<HashMap<String, Entry>>,
    /// Bumped by every invalidation, of any principal, so a load that started before one
    /// is not cached. Global rather than per principal: a write only costs the loads in
    /// flight at that moment their cache entry.
    epoch: AtomicU64,
}

impl CachedProfiles {
    /// `inner` behind a cache configured by `config`. Entries live as long as their ttl:
    /// the map holds the principals seen within one `cache_ttl`, and expired entries are
    /// swept once it grows past a few thousand.
    pub fn new(inner: Arc<dyn Profiles>, config: ProfilesConfig) -> Self {
        Self {
            inner,
            config,
            entries: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
        }
    }

    /// The port underneath, uncached: what a sync job in this process writes through
    /// when it should not invalidate (it usually should: write through `self`).
    pub fn inner(&self) -> &Arc<dyn Profiles> {
        &self.inner
    }

    /// How long entries live.
    pub fn config(&self) -> ProfilesConfig {
        self.config
    }

    /// The profile of the principal `id`, from the cache while it is fresh, else from
    /// the store. `None` when there is none, and when it cannot be loaded: the failure
    /// is logged at `warn` and remembered for `failure_ttl`.
    pub async fn cached(&self, id: &str) -> Option<Arc<Profile>> {
        let now = Instant::now();
        if let Some(entry) = self.lock().get(id)
            && entry.until > now
        {
            return match &entry.cached {
                Cached::Loaded(profile) => profile.clone(),
                Cached::Failed => None,
            };
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        let (cached, ttl) = match self.inner.load(id).await {
            Ok(profile) => (
                Cached::Loaded(profile.map(|loaded| Arc::new(loaded.into_inner()))),
                self.config.cache_ttl,
            ),
            Err(error) => {
                warn!(
                    principal = %id,
                    error = %error,
                    retry_in = ?self.config.failure_ttl,
                    "identity: could not load the principal's profile; its attributes are absent"
                );
                (Cached::Failed, self.config.failure_ttl)
            }
        };
        let result = match &cached {
            Cached::Loaded(profile) => profile.clone(),
            Cached::Failed => None,
        };
        if !ttl.is_zero() {
            let mut entries = self.lock();
            // Written meanwhile: what was loaded may predate the write.
            if self.epoch.load(Ordering::Acquire) == epoch {
                if entries.len() >= SWEEP_ABOVE {
                    let swept_at = Instant::now();
                    entries.retain(|_, entry| entry.until > swept_at);
                }
                // From before the load: what was read is never served past its ttl,
                // however long the store took to answer.
                entries.insert(
                    id.to_string(),
                    Entry {
                        cached,
                        until: now + ttl,
                    },
                );
            }
        }
        result
    }

    /// Forget the principal `id`'s entry, so the next request loads it again.
    pub fn invalidate(&self, id: &str) {
        let mut entries = self.lock();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        entries.remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        // A panic while holding it leaves a map that is still consistent.
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl std::fmt::Debug for CachedProfiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedProfiles")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Profiles for CachedProfiles {
    async fn load(&self, id: &str) -> DomainResult<Option<Loaded<Profile>>> {
        self.inner.load(id).await
    }

    async fn save(
        &self,
        profile: Profile,
        expected: Option<Version>,
    ) -> DomainResult<Loaded<Profile>> {
        let id = profile.principal_id().to_string();
        let saved = self.inner.save(profile, expected).await;
        // Also after a failure: a stale write means the cached copy may be stale too.
        self.invalidate(&id);
        saved
    }
}

/// A user's own profile as they see it: the values they set, for the attributes they
/// may set, and the version they were read at (`None` before the first write).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OwnProfile {
    pub claimed: Map<String, Value>,
    pub version: Option<Version>,
}

/// The profile use cases. See the [module](self#who-writes).
#[derive(Clone)]
pub struct UserProfiles {
    profiles: Arc<dyn Profiles>,
    schema: Arc<IdentitySchema>,
}

impl std::fmt::Debug for UserProfiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserProfiles")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl UserProfiles {
    /// Use cases over `profiles`, checking values against `schema`. Hand it the
    /// [`CachedProfiles`] that resolution reads, so a write invalidates its entry.
    pub fn new(profiles: Arc<dyn Profiles>, schema: Arc<IdentitySchema>) -> Self {
        Self { profiles, schema }
    }

    /// The schema values are checked against.
    pub fn schema(&self) -> &IdentitySchema {
        &self.schema
    }
}

#[jenny_macros::use_cases(krate = jenny_core, name = "profiles")]
impl UserProfiles {
    /// The caller's claimed values, for the attributes they may set, and the version.
    ///
    /// Asks Cedar for `"read-own-profile"` on `Profile::"<caller id>"`. Refused
    /// ([`Forbidden`](DomainError::Forbidden)) for system principals, signed API keys
    /// and machine certificates, before Cedar is asked: a machine certificate is never
    /// the user of its id (ADR-023). A user's certificate is the user (Decisions 6).
    pub async fn read_own(&self, cx: &Context) -> DomainResult<OwnProfile> {
        let caller = own_caller(cx)?;
        cx.authorize(&request(READ_OWN_ACTION, caller.id())).await?;
        let loaded = self.profiles.load(caller.id()).await?;
        Ok(self.own_view(loaded.as_ref()))
    }

    /// Change the caller's claimed values: `changes` maps attribute names to a value,
    /// or to `null` to remove it. Only `user_editable` attributes are accepted, each
    /// checked against its type; anything else is [`Invalid`](DomainError::Invalid),
    /// naming every name at fault, and nothing is written.
    ///
    /// With `expected`, only if the profile is still at that version (an `If-Match`):
    /// [`Stale`](DomainError::Stale) otherwise, and also when there is no profile yet.
    /// A change that changes nothing writes nothing.
    ///
    /// Asks Cedar for `"write-own-profile"` on `Profile::"<caller id>"`, after the
    /// refusals of [`read_own`](Self::read_own).
    pub async fn update_own(
        &self,
        changes: Map<String, Value>,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<OwnProfile> {
        let caller = own_caller(cx)?;
        cx.authorize(&request(WRITE_OWN_ACTION, caller.id()))
            .await?;
        let mut errors = ValidationErrors::default();
        let changes = self.checked(changes, Allowed::user_editable, &mut errors);
        errors.into_result()?;
        let saved = self
            .write(caller.id(), Vec::new(), changes, expected)
            .await?;
        Ok(self.own_view(Some(&saved)))
    }

    /// Write the profile of the principal `target`, for admins and sync jobs:
    /// `attributes` into its trusted map and `claimed` into the user's, each mapping
    /// names to a value or to `null` to remove it. Every name must be declared:
    /// `attributes` takes the attributes that are not `user_editable`, `claimed` those
    /// that are, each checked against its type; anything else is
    /// [`Invalid`](DomainError::Invalid), naming it, and nothing is written.
    ///
    /// Versioned as [`update_own`](Self::update_own) is. Asks Cedar for
    /// `"write-profile"` on `Profile::"<target>"`.
    pub async fn update(
        &self,
        target: &str,
        attributes: Map<String, Value>,
        claimed: Map<String, Value>,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Profile>> {
        cx.authorize(&request(WRITE_ACTION, target)).await?;
        let mut errors = ValidationErrors::default();
        let attributes = self.checked(attributes, Allowed::trusted, &mut errors);
        let claimed = self.checked(claimed, Allowed::user_editable, &mut errors);
        errors.into_result()?;
        self.write(target, attributes, claimed, expected).await
    }
}

/// Which declared attributes a map of changes may name.
enum Allowed {}

impl Allowed {
    fn user_editable(schema: &IdentitySchema, name: &str) -> Result<(), &'static str> {
        match schema.attribute(name) {
            Some(attribute) if attribute.user_editable() => Ok(()),
            Some(_) => Err("is not an attribute the user sets"),
            None => Err("is not a declared attribute"),
        }
    }

    fn trusted(schema: &IdentitySchema, name: &str) -> Result<(), &'static str> {
        match schema.attribute(name) {
            Some(attribute) if !attribute.user_editable() => Ok(()),
            Some(_) => Err("is set by the user, in `claimed`"),
            None => Err("is not a declared attribute"),
        }
    }
}

impl UserProfiles {
    /// `changes` with each value conformed to its attribute's type, `null` kept as a
    /// removal; what `allowed` refuses, or a value of the wrong type, is recorded in
    /// `errors` under its name.
    fn checked(
        &self,
        changes: Map<String, Value>,
        allowed: fn(&IdentitySchema, &str) -> Result<(), &'static str>,
        errors: &mut ValidationErrors,
    ) -> Vec<(String, Value)> {
        let mut checked = Vec::new();
        for (name, value) in changes {
            if let Err(reason) = allowed(&self.schema, &name) {
                errors.push_field(&name, reason);
                continue;
            }
            let kind = self
                .schema
                .attribute(&name)
                .expect("allowed names are declared")
                .kind();
            if value.is_null() {
                checked.push((name, value));
                continue;
            }
            match kind.conform(&value) {
                Some(value) => checked.push((name, value)),
                None => errors.push_field(&name, format!("must be a {kind}, or null to remove it")),
            }
        }
        checked
    }

    /// Load `id`'s profile, check `expected`, apply both sets of changes, and save
    /// against the version loaded, unless nothing changed.
    async fn write(
        &self,
        id: &str,
        attributes: Vec<(String, Value)>,
        claimed: Vec<(String, Value)>,
        expected: Option<Version>,
    ) -> DomainResult<Loaded<Profile>> {
        let current = self.profiles.load(id).await?;
        let read_at = current.as_ref().map(Loaded::version);
        if let Some(expected) = expected
            && read_at != Some(expected)
        {
            return Err(DomainError::stale(match read_at {
                Some(current) => format!("profile {id} is at version {current}, not {expected}"),
                None => {
                    format!("profile {id} does not exist yet, so it is not at version {expected}")
                }
            }));
        }
        let before = current.as_deref().cloned();
        let mut profile = before.clone().unwrap_or_else(|| Profile::new(id));
        for (name, value) in attributes {
            profile.set_attribute(name, value);
        }
        for (name, value) in claimed {
            profile.set_claimed(name, value);
        }
        if let Some(current) = current
            && before.as_ref() == Some(&profile)
        {
            return Ok(current);
        }
        self.profiles.save(profile, read_at).await
    }

    fn own_view(&self, loaded: Option<&Loaded<Profile>>) -> OwnProfile {
        let Some(loaded) = loaded else {
            return OwnProfile::default();
        };
        let claimed = self
            .schema
            .user_editable()
            .filter_map(|(name, _)| {
                loaded
                    .claimed_value(name)
                    .map(|value| (name.to_string(), value.clone()))
            })
            .collect();
        OwnProfile {
            claimed,
            version: Some(loaded.version()),
        }
    }
}

/// The caller, unless it is the service itself, a signed key or a client certificate.
fn own_caller(cx: &Context) -> DomainResult<&Principal> {
    let caller = cx.require_principal()?;
    if caller.is_system() {
        return Err(DomainError::forbidden(
            "the service's own principals have no profile of their own",
        ));
    }
    if caller
        .credential()
        .is_some_and(|credential| credential.kind() == CredentialKind::SignedKey)
    {
        return Err(DomainError::forbidden(
            "a signed API key cannot read or change its owner's profile: authenticate as \
             the owner",
        ));
    }
    if caller.is_certificate() {
        // Its id names a machine certificate, not the user of that id (ADR-023), and
        // machine certificates have no stored profile of their own.
        return Err(DomainError::forbidden(
            "a machine client certificate has no profile of its own, and is never the user \
             of its id",
        ));
    }
    Ok(caller)
}

fn request(action: &str, id: &str) -> AccessRequest {
    AccessRequest::new(action, Resource::new(PROFILE_KIND, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use jenny_core::domain::{AuthenticationError, CredentialDescriptor, Credentials};
    use jenny_core::memory::Memory;
    use jenny_core::port::StoreProfiles;
    use jenny_core::port::outbound::{Authenticator, Authorizer};
    use serde_json::json;

    use crate::{CedarAuthorizer, IdentityAuthenticator};

    /// A store that counts its loads and fails them while told to.
    struct Counting {
        store: StoreProfiles<Memory<Profile>>,
        loads: AtomicU64,
        failing: AtomicBool,
    }

    impl Default for Counting {
        fn default() -> Self {
            Self {
                store: StoreProfiles::new(Memory::new()),
                loads: AtomicU64::new(0),
                failing: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl Profiles for Counting {
        async fn load(&self, id: &str) -> DomainResult<Option<Loaded<Profile>>> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(DomainError::internal("the profile store is down"));
            }
            self.store.load(id).await
        }

        async fn save(
            &self,
            profile: Profile,
            expected: Option<Version>,
        ) -> DomainResult<Loaded<Profile>> {
            self.store.save(profile, expected).await
        }
    }

    impl Counting {
        fn loads(&self) -> u64 {
            self.loads.load(Ordering::SeqCst)
        }
    }

    fn cache(inner: &Arc<Counting>) -> Arc<CachedProfiles> {
        Arc::new(CachedProfiles::new(
            inner.clone(),
            ProfilesConfig::default(),
        ))
    }

    #[tokio::test]
    async fn a_signed_key_reads_profiles_only_for_reread_attributes() {
        use jenny_core::domain::CredentialKind;

        /// A signed key minted for `u-1` when its department was `Minted`.
        struct Key;
        #[async_trait]
        impl Authenticator for Key {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(Principal::builder("u-1")
                    .with_attribute("department", "Minted")
                    .with_attribute("level", 3)
                    .build()
                    .with_credential(
                        CredentialDescriptor::new(CredentialKind::SignedKey)
                            .with_resolved_attributes(),
                    ))
            }
        }
        let schema = |department_on_api_key: &str| -> IdentitySchema {
            serde_json::from_value(json!({
                "department": {
                    "type": "string",
                    "from": [{ "profile": "department" }],
                    "on_api_key": department_on_api_key,
                },
                "level": { "type": "long", "from": [{ "profile": "level" }] },
                "display_name": { "type": "string", "user_editable": true },
            }))
            .unwrap()
        };
        let inner = Arc::new(Counting::default());
        write(inner.as_ref(), "u-1", "Now").await;
        let key = Credentials::ApiKey("k".into());
        let written = inner.loads();

        // Every attribute a snapshot: no store is asked.
        let snapshot = IdentityAuthenticator::new(Arc::new(Key), schema("snapshot"))
            .with_profiles(cache(&inner));
        let principal = snapshot.authenticate(&key).await.unwrap();
        assert_eq!(
            principal.attribute::<String>("department").as_deref(),
            Some("Minted")
        );
        assert_eq!(principal.attribute::<i64>("level"), Some(3));
        assert_eq!(inner.loads(), written, "a snapshot needs no store");

        // `reread`: the profile as it is now, while the rest of the snapshot stands.
        let reread = IdentityAuthenticator::new(Arc::new(Key), schema("reread"))
            .with_profiles(cache(&inner));
        let principal = reread.authenticate(&key).await.unwrap();
        assert_eq!(
            principal.attribute::<String>("department").as_deref(),
            Some("Now")
        );
        assert_eq!(principal.attribute::<i64>("level"), Some(3));
        assert_eq!(inner.loads(), written + 1);

        // A profile that does not load leaves a reread attribute absent.
        inner.failing.store(true, Ordering::SeqCst);
        let failing = IdentityAuthenticator::new(Arc::new(Key), schema("reread"))
            .with_profiles(cache(&inner));
        let principal = listened(failing.authenticate(&key)).await.unwrap();
        assert!(!principal.has_attribute("department"));
        assert_eq!(principal.attribute::<i64>("level"), Some(3));
    }

    #[tokio::test]
    async fn a_certificate_caller_gets_nothing_from_the_profile_of_its_id() {
        /// The inner authenticator: a client certificate named u-1, or the user u-1.
        struct Fixed(Principal);
        #[async_trait]
        impl Authenticator for Fixed {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(self.0.clone())
            }
        }
        let credential = |kind| CredentialDescriptor::new(kind);
        let schema: IdentitySchema = serde_json::from_value(json!({
            "department": { "type": "string", "from": [{ "profile": "department" }] },
            "roles": { "type": { "set": "string" }, "from": [{ "profile": "roles" }] },
        }))
        .unwrap();
        let inner = Arc::new(Counting::default());
        let mut profile = Profile::new("u-1");
        profile.set_attribute("department", "Ops");
        profile.set_attribute("roles", json!(["Admin"]));
        inner.save(profile, None).await.unwrap();
        let before = inner.loads();

        let certificate = IdentityAuthenticator::new(
            Arc::new(Fixed(
                Principal::builder("u-1")
                    .build_certificate()
                    .with_credential(credential(CredentialKind::Certificate)),
            )),
            schema.clone(),
        )
        .with_profiles(cache(&inner));
        let principal = certificate
            .authenticate(&Credentials::ApiKey("unused".into()))
            .await
            .unwrap();
        assert!(!principal.has_attribute("department"), "{principal:?}");
        assert!(principal.roles().is_empty(), "{principal:?}");
        assert_eq!(
            inner.loads(),
            before,
            "no profile is loaded for a certificate"
        );

        // The user u-1 has it, with a token or with a certificate a listed CA issued
        // (ADR-023 Decisions 6).
        for kind in [CredentialKind::JsonWebToken, CredentialKind::Certificate] {
            let user = IdentityAuthenticator::new(
                Arc::new(Fixed(
                    Principal::builder("u-1")
                        .build()
                        .with_credential(credential(kind)),
                )),
                schema.clone(),
            )
            .with_profiles(cache(&inner));
            let principal = user
                .authenticate(&Credentials::ApiKey("unused".into()))
                .await
                .unwrap();
            assert_eq!(
                principal.attribute::<String>("department").as_deref(),
                Some("Ops"),
                "{kind}"
            );
            assert_eq!(principal.roles(), ["Admin"], "{kind}");
        }
    }

    fn department(profile: Option<Arc<Profile>>) -> Option<Value> {
        profile.and_then(|profile| profile.attribute("department").cloned())
    }

    async fn write(profiles: &dyn Profiles, id: &str, department: &str) {
        let current = profiles.load(id).await.unwrap();
        let version = current.as_ref().map(Loaded::version);
        let mut profile = current.map_or_else(|| Profile::new(id), Loaded::into_inner);
        profile.set_attribute("department", department);
        profiles.save(profile, version).await.unwrap();
    }

    /// `f` under a subscriber that listens and discards, so the `warn!` it hits is never
    /// cached as disabled for the test that captures it.
    async fn listened<F: std::future::Future>(f: F) -> F::Output {
        use tracing::instrument::WithSubscriber;
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish();
        f.with_subscriber(subscriber).await
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_serves_until_cache_ttl_and_a_write_through_it_invalidates() {
        let inner = Arc::new(Counting::default());
        let cache = cache(&inner);
        write(inner.as_ref(), "u-1", "editorial").await;
        assert_eq!(
            department(cache.cached("u-1").await),
            Some(json!("editorial"))
        );
        assert_eq!(
            department(cache.cached("u-1").await),
            Some(json!("editorial"))
        );
        assert_eq!(
            inner.loads(),
            2,
            "one load for the write, one for the cache"
        );

        // A sync job elsewhere writes past the cache: served stale until cache_ttl…
        write(inner.as_ref(), "u-1", "sales").await;
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(
            department(cache.cached("u-1").await),
            Some(json!("editorial"))
        );
        // …and never after.
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(department(cache.cached("u-1").await), Some(json!("sales")));

        // A write through the cache is seen at once.
        write(cache.as_ref(), "u-1", "legal").await;
        assert_eq!(department(cache.cached("u-1").await), Some(json!("legal")));

        // No profile is cached as none, per principal.
        let before = inner.loads();
        assert!(cache.cached("u-2").await.is_none());
        assert!(cache.cached("u-2").await.is_none());
        assert_eq!(inner.loads(), before + 1);

        // `0` caches nothing.
        let uncached = CachedProfiles::new(
            inner.clone(),
            ProfilesConfig {
                cache_ttl: Duration::ZERO,
                ..ProfilesConfig::default()
            },
        );
        let before = inner.loads();
        uncached.cached("u-1").await;
        uncached.cached("u-1").await;
        assert_eq!(inner.loads(), before + 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_load_is_absent_logged_and_remembered_for_failure_ttl() {
        use std::sync::Mutex;
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let inner = Arc::new(Counting::default());
        write(inner.as_ref(), "u-1", "editorial").await;
        let cache = cache(&inner);
        inner.failing.store(true, Ordering::SeqCst);
        let before = inner.loads();
        assert!(cache.cached("u-1").await.is_none());
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("principal=u-1"), "{log}");
        assert!(log.contains("the profile store is down"), "{log}");

        // Remembered for failure_ttl: not asked again, even once it is back.
        inner.failing.store(false, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(cache.cached("u-1").await.is_none());
        assert_eq!(inner.loads(), before + 1);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            department(cache.cached("u-1").await),
            Some(json!("editorial"))
        );
        assert_eq!(inner.loads(), before + 2);
    }

    const POLICIES: &str = r#"
        permit (principal, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);
        forbid (principal == User::"mallory", action, resource);
        permit (principal in Role::"Admin", action == Action::"write-profile", resource);
        permit (principal, action == Action::"read", resource)
          when { principal has department && principal.department == "editorial" };
    "#;

    fn schema() -> Arc<IdentitySchema> {
        Arc::new(
            serde_json::from_value(json!({
                "roles": { "type": { "set": "string" }, "from": [{ "claim": "roles" }] },
                "department": { "type": "string", "from": [{ "profile": "department" }] },
                "level": { "type": "long", "from": [{ "claim": "level" }] },
                "display_name": { "type": "string", "user_editable": true },
                "tags": { "type": { "set": "string" }, "user_editable": true },
            }))
            .unwrap(),
        )
    }

    fn authorizer() -> Arc<dyn Authorizer> {
        Arc::new(
            CedarAuthorizer::new(POLICIES)
                .unwrap()
                .with_identity_schema(&schema())
                .unwrap(),
        )
    }

    fn cx(principal: Principal) -> Context {
        Context::new()
            .with_principal(principal)
            .with_authorizer(authorizer())
    }

    fn user(id: &str) -> Principal {
        Principal::builder(id).build()
    }

    fn changes(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            panic!("changes are an object")
        };
        map
    }

    fn use_cases() -> (UserProfiles, Arc<CachedProfiles>) {
        let cache = Arc::new(CachedProfiles::new(
            Arc::new(StoreProfiles::new(Memory::<Profile>::new())),
            ProfilesConfig::default(),
        ));
        (UserProfiles::new(cache.clone(), schema()), cache)
    }

    fn issues(error: DomainError) -> Vec<(String, String)> {
        let DomainError::Invalid { issues, .. } = error else {
            panic!("not a validation error: {error}")
        };
        issues
            .into_iter()
            .map(|issue| (issue.field.unwrap_or_default(), issue.message))
            .collect()
    }

    #[tokio::test]
    async fn a_user_sets_only_their_user_editable_attributes() {
        let (profiles, _) = use_cases();
        let ada = cx(user("ada"));
        assert_eq!(
            profiles.read_own(&ada).await.unwrap(),
            OwnProfile::default()
        );

        let own = profiles
            .update_own(
                changes(json!({ "display_name": "Ada", "tags": ["x"] })),
                None,
                &ada,
            )
            .await
            .unwrap();
        assert_eq!(
            own.claimed,
            changes(json!({ "display_name": "Ada", "tags": ["x"] }))
        );
        assert_eq!(own.version, Some(Version::FIRST));
        assert_eq!(profiles.read_own(&ada).await.unwrap(), own);

        // `null` removes; the same values again write nothing.
        let own = profiles
            .update_own(changes(json!({ "tags": null })), own.version, &ada)
            .await
            .unwrap();
        assert_eq!(own.claimed, changes(json!({ "display_name": "Ada" })));
        assert_eq!(own.version, Some(Version::new(2)));
        let same = profiles
            .update_own(changes(json!({ "display_name": "Ada" })), None, &ada)
            .await
            .unwrap();
        assert_eq!(same, own);

        // Each name at fault is named, and nothing is written.
        let error = profiles
            .update_own(
                changes(json!({
                    "display_name": 42,
                    "department": "editorial",
                    "salary": 1,
                    "tags": ["ok"],
                })),
                None,
                &ada,
            )
            .await
            .unwrap_err();
        let issues = issues(error);
        assert_eq!(issues.len(), 3, "{issues:?}");
        assert!(issues.contains(&(
            "department".into(),
            "is not an attribute the user sets".into()
        )));
        assert!(issues.contains(&("salary".into(), "is not a declared attribute".into())));
        assert!(issues.contains(&(
            "display_name".into(),
            "must be a String, or null to remove it".into()
        )));
        assert_eq!(profiles.read_own(&ada).await.unwrap(), own);
    }

    #[tokio::test]
    async fn every_write_is_versioned() {
        let (profiles, cache) = use_cases();
        let ada = cx(user("ada"));
        // A version for a profile that does not exist yet can never match.
        let error = profiles
            .update_own(
                changes(json!({ "display_name": "Ada" })),
                Some(Version::FIRST),
                &ada,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");

        let first = profiles
            .update_own(changes(json!({ "display_name": "Ada" })), None, &ada)
            .await
            .unwrap();
        // An admin writes meanwhile: what the user read is stale now.
        let admin = cx(Principal::builder("root")
            .with_attribute("roles", ["Admin"])
            .build());
        let saved = profiles
            .update(
                "ada",
                changes(json!({ "department": "editorial" })),
                Map::new(),
                None,
                &admin,
            )
            .await
            .unwrap();
        assert_eq!(saved.version().get(), 2);
        let error = profiles
            .update_own(
                changes(json!({ "display_name": "Grace" })),
                first.version,
                &ada,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");
        let error = profiles
            .update(
                "ada",
                Map::new(),
                changes(json!({ "display_name": "X" })),
                first.version,
                &admin,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");

        // A lost race between the use case's load and its save is stale too: the port
        // is handed the version loaded.
        let mut late = cache.load("ada").await.unwrap().unwrap();
        late.set_claimed("display_name", "Late");
        let version = late.version();
        profiles
            .update_own(changes(json!({ "display_name": "First" })), None, &ada)
            .await
            .unwrap();
        let error = cache
            .save(late.into_inner(), Some(version))
            .await
            .unwrap_err();
        assert!(matches!(error, DomainError::Stale { .. }), "{error}");
    }

    #[tokio::test]
    async fn the_own_use_cases_refuse_the_service_signed_keys_certificates_anonymous_and_denied_callers()
     {
        let (profiles, _) = use_cases();
        let refused = |principal: Option<Principal>| {
            let profiles = profiles.clone();
            async move {
                let cx = match principal {
                    Some(principal) => cx(principal),
                    None => Context::new().with_authorizer(authorizer()),
                };
                let read = profiles.read_own(&cx).await.unwrap_err();
                let write = profiles
                    .update_own(changes(json!({ "display_name": "X" })), None, &cx)
                    .await
                    .unwrap_err();
                (read.kind(), write.kind())
            }
        };
        assert_eq!(
            refused(Some(Principal::system("svc", "tasks"))).await,
            ("forbidden", "forbidden")
        );
        let signed = user("ada")
            .with_credential(CredentialDescriptor::new(CredentialKind::SignedKey).with_id("k-1"));
        assert_eq!(refused(Some(signed)).await, ("forbidden", "forbidden"));
        // A machine certificate named ada is not the user ada (ADR-023).
        let certificate = Principal::builder("ada")
            .build_certificate()
            .with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert_eq!(refused(Some(certificate)).await, ("forbidden", "forbidden"));
        assert_eq!(refused(None).await, ("unauthenticated", "unauthenticated"));
        // Cedar denies mallory.
        assert_eq!(
            refused(Some(user("mallory"))).await,
            ("forbidden", "forbidden")
        );
        // A hashed API key is its owner.
        let hashed = user("ada")
            .with_credential(CredentialDescriptor::new(CredentialKind::ApiKey).with_id("k-2"));
        assert!(profiles.read_own(&cx(hashed)).await.is_ok());
        // And so is a certificate a listed CA issued to ada (ADR-023 Decisions 6).
        let users_certificate =
            user("ada").with_credential(CredentialDescriptor::new(CredentialKind::Certificate));
        assert!(profiles.read_own(&cx(users_certificate)).await.is_ok());
    }

    #[tokio::test]
    async fn an_admin_update_is_gated_by_cedar_and_takes_any_declared_attribute() {
        let (profiles, _) = use_cases();
        let admin = cx(Principal::builder("root")
            .with_attribute("roles", ["Admin"])
            .build());
        let saved = profiles
            .update(
                "ada",
                // `level` has no profile source, but is declared: accepted.
                changes(json!({ "department": "editorial", "level": 3 })),
                changes(json!({ "display_name": "Ada" })),
                None,
                &admin,
            )
            .await
            .unwrap();
        assert_eq!(saved.attribute("department"), Some(&json!("editorial")));
        assert_eq!(saved.attribute("level"), Some(&json!(3)));
        assert_eq!(saved.claimed_value("display_name"), Some(&json!("Ada")));

        let error = profiles
            .update(
                "ada",
                changes(json!({ "display_name": "Trusted?", "nope": 1, "level": "3" })),
                changes(json!({ "department": "x" })),
                None,
                &admin,
            )
            .await
            .unwrap_err();
        let issues = issues(error);
        assert_eq!(issues.len(), 4, "{issues:?}");
        assert!(issues.contains(&(
            "display_name".into(),
            "is set by the user, in `claimed`".into()
        )));
        assert!(issues.contains(&("nope".into(), "is not a declared attribute".into())));
        assert!(issues.contains(&(
            "level".into(),
            "must be a Long, or null to remove it".into()
        )));
        assert!(issues.contains(&(
            "department".into(),
            "is not an attribute the user sets".into()
        )));

        // Not an admin: Cedar denies, before anything is checked or written.
        let error = profiles
            .update(
                "ada",
                changes(json!({ "nope": 1 })),
                Map::new(),
                None,
                &cx(user("ada")),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), "forbidden");
    }

    #[tokio::test]
    async fn a_profile_store_error_leaves_its_attributes_absent_and_the_policy_denies() {
        struct Fixed;
        #[async_trait]
        impl Authenticator for Fixed {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(user("ada"))
            }
        }
        let inner = Arc::new(Counting::default());
        write(inner.as_ref(), "ada", "editorial").await;
        let mut stored = inner.store.load("ada").await.unwrap().unwrap().into_inner();
        stored.set_claimed("display_name", "Ada");
        inner
            .store
            .save(stored, Some(Version::new(1)))
            .await
            .unwrap();

        let authenticate = |cache: Arc<CachedProfiles>| async move {
            IdentityAuthenticator::new(Arc::new(Fixed), schema())
                .with_profiles(cache)
                .authenticate(&Credentials::ApiKey("k".into()))
                .await
                .unwrap()
        };
        let read = AccessRequest::new("read", Resource::new("Note", "n-1"));
        let authorizer = authorizer();

        let principal = authenticate(cache(&inner)).await;
        assert_eq!(
            principal.attribute::<String>("department").as_deref(),
            Some("editorial")
        );
        assert_eq!(principal.claimed().get("display_name"), Some(&json!("Ada")));
        assert!(authorizer.authorize(&principal, &read).await.is_ok());

        inner.failing.store(true, Ordering::SeqCst);
        let principal = listened(authenticate(cache(&inner))).await;
        assert!(!principal.has_attribute("department"));
        assert!(principal.claimed().is_empty());
        assert!(authorizer.authorize(&principal, &read).await.is_err());
    }

    #[tokio::test]
    async fn profiles_are_loaded_only_when_the_schema_reads_them() {
        struct Fixed;
        #[async_trait]
        impl Authenticator for Fixed {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(user("ada"))
            }
        }
        let inner = Arc::new(Counting::default());
        let claims_only: IdentitySchema = serde_json::from_value(json!({
            "level": { "type": "long", "from": [{ "claim": "level" }] },
        }))
        .unwrap();
        IdentityAuthenticator::new(Arc::new(Fixed), claims_only)
            .with_profiles(cache(&inner))
            .authenticate(&Credentials::ApiKey("k".into()))
            .await
            .unwrap();
        assert_eq!(inner.loads(), 0);

        struct System;
        #[async_trait]
        impl Authenticator for System {
            async fn authenticate(
                &self,
                _: &Credentials,
            ) -> Result<Principal, AuthenticationError> {
                Ok(Principal::system("svc", "tasks"))
            }
        }
        IdentityAuthenticator::new(Arc::new(System), schema())
            .with_profiles(cache(&inner))
            .authenticate(&Credentials::ApiKey("k".into()))
            .await
            .unwrap();
        assert_eq!(inner.loads(), 0);
    }

    #[test]
    fn the_configuration_takes_durations_and_defaults_to_a_minute_and_five_seconds() {
        assert_eq!(
            ProfilesConfig::default(),
            ProfilesConfig {
                cache_ttl: Duration::from_secs(60),
                failure_ttl: Duration::from_secs(5),
            }
        );
        let config: ProfilesConfig =
            serde_json::from_value(json!({ "cache_ttl": "2m", "failure_ttl": 1 })).unwrap();
        assert_eq!(config.cache_ttl, Duration::from_secs(120));
        assert_eq!(config.failure_ttl, Duration::from_secs(1));
        let config: ProfilesConfig = serde_json::from_value(json!({ "cache_ttl": "10s" })).unwrap();
        assert_eq!(config.failure_ttl, DEFAULT_FAILURE_TTL);
        assert!(serde_json::from_value::<ProfilesConfig>(json!({ "ttl": "1s" })).is_err());
        assert!(serde_json::from_value::<ProfilesConfig>(json!({ "cache_ttl": "soon" })).is_err());
    }
}

#[cfg(test)]
mod race_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use jenny_core::memory::Memory;
    use jenny_core::port::StoreProfiles;
    use serde_json::json;
    use tokio::sync::Notify;

    /// A store whose next load, once armed, reads and then waits: for `delay` on the
    /// clock, or until `release` is notified.
    struct Slow {
        store: StoreProfiles<Memory<Profile>>,
        armed: AtomicBool,
        delay: Duration,
        reading: Notify,
        release: Notify,
        loads: AtomicU64,
    }

    impl Slow {
        fn new(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                store: StoreProfiles::new(Memory::new()),
                armed: AtomicBool::new(false),
                delay,
                reading: Notify::new(),
                release: Notify::new(),
                loads: AtomicU64::new(0),
            })
        }
    }

    #[async_trait]
    impl Profiles for Slow {
        async fn load(&self, id: &str) -> DomainResult<Option<Loaded<Profile>>> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            let read = self.store.load(id).await;
            if self.armed.swap(false, Ordering::SeqCst) {
                self.reading.notify_one();
                if self.delay.is_zero() {
                    self.release.notified().await;
                } else {
                    tokio::time::sleep(self.delay).await;
                }
            }
            read
        }

        async fn save(
            &self,
            profile: Profile,
            expected: Option<Version>,
        ) -> DomainResult<Loaded<Profile>> {
            self.store.save(profile, expected).await
        }
    }

    async fn department(profiles: &dyn Profiles, id: &str, value: &str) {
        let current = profiles.load(id).await.unwrap();
        let version = current.as_ref().map(Loaded::version);
        let mut profile = current.map_or_else(|| Profile::new(id), Loaded::into_inner);
        profile.set_attribute("department", value);
        profiles.save(profile, version).await.unwrap();
    }

    fn read(profile: Option<Arc<Profile>>) -> Option<Value> {
        profile.and_then(|profile| profile.attribute("department").cloned())
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_load_is_not_served_past_cache_ttl_from_when_it_was_read() {
        let inner = Slow::new(Duration::from_secs(30));
        department(inner.as_ref(), "u-1", "editorial").await;
        let cache = CachedProfiles::new(inner.clone(), ProfilesConfig::default());
        inner.armed.store(true, Ordering::SeqCst);
        // Read at t0, answered at t0 + 30 s.
        assert_eq!(read(cache.cached("u-1").await), Some(json!("editorial")));
        let before = inner.loads.load(Ordering::SeqCst);
        // t0 + 59 s: still cached; t0 + 61 s: loaded again, though only 31 s have passed
        // since the answer arrived.
        tokio::time::advance(Duration::from_secs(29)).await;
        cache.cached("u-1").await;
        assert_eq!(inner.loads.load(Ordering::SeqCst), before);
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.cached("u-1").await;
        assert_eq!(inner.loads.load(Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    async fn a_write_during_a_load_keeps_the_loaded_value_out_of_the_cache() {
        let inner = Slow::new(Duration::ZERO);
        department(inner.as_ref(), "u-1", "editorial").await;
        let cache = Arc::new(CachedProfiles::new(
            inner.clone(),
            ProfilesConfig::default(),
        ));

        // A request starts loading, reads `editorial`, and stalls before caching it…
        inner.armed.store(true, Ordering::SeqCst);
        let reading = inner.reading.notified();
        let request = tokio::spawn({
            let cache = cache.clone();
            async move { read(cache.cached("u-1").await) }
        });
        reading.await;
        // …an admin writes through the cache meanwhile…
        department(cache.as_ref(), "u-1", "sales").await;
        // …and the request finishes with what it read, which predates the write.
        inner.release.notify_one();
        assert_eq!(request.await.unwrap(), Some(json!("editorial")));

        // That value was not cached: the next request sees the write.
        assert_eq!(read(cache.cached("u-1").await), Some(json!("sales")));
    }
}
