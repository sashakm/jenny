//! Revoking single signed keys by their `jti`, through a [`Store`] (ADR-023, 3/5).
//!
//! Without a store, a [signed key](super::signed_key) is good until it expires, or until
//! the `kid` that signed it is retired. With one, a service can also revoke a single key:
//! a [`RevokedKey`] is stored under the key's `jti`, and every replica refuses that key
//! once its [`RevocationList`] has refreshed.
//!
//! ### The list, and how stale it may get
//!
//! The list is a set of `jti`s held in memory. Verifying a key checks it with no I/O at
//! all; a background task ([`RevocationList::keep_fresh`]) reloads the whole set from
//! the store every `refresh_interval` (30 s by default). A full listing is cheap,
//! because an entry is pruned once the key it names has expired: nothing past its `exp`
//! needs to be refused by anyone.
//!
//! When the store cannot be read, the list ages. Past `max_staleness` (5 min by
//! default) `on_stale` decides:
//!
//! - **`closed`** (the default, ADR-023 Decisions 2): every signed key is refused, with
//!   its own error, until a refresh succeeds. Readiness reports the list as not ready,
//!   so a load balancer moves traffic to a replica whose list is fresh.
//! - **`open`**: keys are accepted on the list as it was, with a warning.
//!
//! Until the first successful load, `closed` refuses every signed key as well.
//!
//! ```yaml
//! security:
//!   signed_keys:
//!     keys: [ … ]
//!     revocation:
//!       store: postgres          # memory | postgres | nats
//!       refresh_interval: 30s
//!       max_staleness: 5m
//!       on_stale: closed         # or open
//! ```
//!
//! Revocation is permanent: an entry stays until the key's `exp` has passed, and a
//! replica that has seen it keeps refusing the key even if the entry disappears early.
//!
//! ```
//! # use std::sync::Arc;
//! # use std::time::Duration;
//! use jenny_core::memory::Memory;
//! use jenny_security::authentication::revocation::{
//!     RevocationList, RevocationSettings, RevokeRequest, RevokedKey, revoke,
//! };
//! use jenny_security::authentication::signed_key::{MintRequest, SignedKeys};
//!
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = Memory::<RevokedKey>::new();
//! let list = Arc::new(RevocationList::new(RevocationSettings::default()));
//! let pem = include_bytes!("../../../../docs/data/test-keys/ed25519.pem");
//! let keys = SignedKeys::builder("my-notes")
//!     .signing_key("2026-11", pem)?
//!     .with_revocations(list.clone())
//!     .build()?;
//!
//! list.refresh(&store).await?; // what `keep_fresh` does every `refresh_interval`
//! let minted = keys.mint(&MintRequest::new("u-1", Duration::from_secs(3600)))?;
//! assert!(keys.verify(minted.key()).is_ok());
//!
//! revoke(&store, &list, RevokeRequest::new(minted.id(), minted.expires_at())).await?;
//! assert!(keys.verify(minted.key()).is_err());
//! # Ok(()) }
//! ```
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use jenny_core::domain::query::{Criteria, MAX_PAGE_SIZE, Page};
use jenny_core::domain::{Aggregate, DomainError, DomainResult};
use jenny_core::port::Store;
use jenny_core::port::outbound::HealthCheck;

use super::FailureReason;
use super::signed_key::{LEEWAY_SECONDS, deserialize_duration};

/// How often the list is reloaded unless `refresh_interval` says otherwise: 30 s.
pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// How stale the list may get unless `max_staleness` says otherwise: 5 min.
pub const DEFAULT_MAX_STALENESS: Duration = Duration::from_secs(5 * 60);

/// One revoked signed key, stored under its `jti` through [`Store<RevokedKey>`](Store).
///
/// Times are seconds since the Unix epoch, like a key's own claims. Once `expires_at`
/// has passed, the key is refused by its `exp` anyway, and the entry may be pruned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokedKey {
    /// The key's `jti`.
    pub jti: String,
    /// When it was revoked.
    pub revoked_at: u64,
    /// The key's `exp`: until when it must be refused.
    pub expires_at: u64,
    /// Why, for whoever reads the store. Never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Aggregate for RevokedKey {
    type Id = String;
    const KIND: &'static str = "revoked_key";

    fn id(&self) -> String {
        self.jti.clone()
    }
}

impl RevokedKey {
    /// Whether the key it names has expired at `now`, so the entry may go: past its
    /// `exp` and the [leeway](LEEWAY_SECONDS) verification grants it.
    pub fn is_expired_at(&self, now: u64) -> bool {
        outlived(self.expires_at, now)
    }
}

/// Where `security.signed_keys.revocation` keeps its list. `jenny-server` builds the
/// store from its own configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RevocationStore {
    /// In the process: one replica, or tests. Lost on restart.
    Memory,
    /// The table `jenny_revoked_keys` in `persistence.postgres`.
    Postgres,
    /// The bucket `<namespace>-revoked-keys` over `messaging.nats`.
    Nats,
}

/// What a replica does once its list is older than `max_staleness`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnStale {
    /// Refuse every signed key (the default).
    #[default]
    Closed,
    /// Accept keys on the list as it was, with a warning.
    Open,
}

/// `security.signed_keys.revocation`. Read from configuration; `non_exhaustive`, so a
/// setting added later breaks no one.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RevocationConfig {
    /// Where the list lives.
    pub store: RevocationStore,
    /// How often every replica reloads it: `30s`, `1m` or seconds. Default: 30 s.
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub refresh_interval: Option<Duration>,
    /// How old the last successful load may be before `on_stale` applies. Default: 5 min.
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub max_staleness: Option<Duration>,
    /// `closed` (the default) or `open`.
    #[serde(default)]
    pub on_stale: OnStale,
}

impl RevocationConfig {
    /// The settings, with defaults filled in. Fails when `refresh_interval` is zero or
    /// `max_staleness` is not longer than it: every refresh would make the list stale.
    pub fn settings(&self) -> Result<RevocationSettings, RevocationConfigError> {
        RevocationSettings::new(
            self.refresh_interval.unwrap_or(DEFAULT_REFRESH_INTERVAL),
            self.max_staleness.unwrap_or(DEFAULT_MAX_STALENESS),
            self.on_stale,
        )
    }
}

/// Why `security.signed_keys.revocation` is refused.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RevocationConfigError {
    #[error("`refresh_interval` must be longer than zero")]
    RefreshInterval,
    #[error(
        "`max_staleness` ({}s) must be longer than `refresh_interval` ({}s)",
        max_staleness.as_secs(),
        refresh_interval.as_secs()
    )]
    MaxStaleness {
        refresh_interval: Duration,
        max_staleness: Duration,
    },
}

/// How a [`RevocationList`] refreshes and what it does when stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevocationSettings {
    refresh_interval: Duration,
    max_staleness: Duration,
    on_stale: OnStale,
}

impl Default for RevocationSettings {
    /// 30 s, 5 min, closed.
    fn default() -> Self {
        Self {
            refresh_interval: DEFAULT_REFRESH_INTERVAL,
            max_staleness: DEFAULT_MAX_STALENESS,
            on_stale: OnStale::Closed,
        }
    }
}

impl RevocationSettings {
    /// Fails when `refresh_interval` is zero or `max_staleness` is not longer than it.
    pub fn new(
        refresh_interval: Duration,
        max_staleness: Duration,
        on_stale: OnStale,
    ) -> Result<Self, RevocationConfigError> {
        if refresh_interval.is_zero() {
            return Err(RevocationConfigError::RefreshInterval);
        }
        if max_staleness <= refresh_interval {
            return Err(RevocationConfigError::MaxStaleness {
                refresh_interval,
                max_staleness,
            });
        }
        Ok(Self {
            refresh_interval,
            max_staleness,
            on_stale,
        })
    }

    pub fn refresh_interval(&self) -> Duration {
        self.refresh_interval
    }

    pub fn max_staleness(&self) -> Duration {
        self.max_staleness
    }

    pub fn on_stale(&self) -> OnStale {
        self.on_stale
    }
}

/// What the list knew at its last successful load.
#[derive(Default)]
struct Snapshot {
    /// `jti` → the key's `exp`.
    revoked: HashMap<String, u64>,
    /// When it was loaded; `None` before the first load.
    loaded_at: Option<Instant>,
}

/// Why the list refused a key.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refused {
    #[error("signed key `{0}` has been revoked")]
    Revoked(String),
    #[error("signed key refused: the revocation list has not been loaded yet (`on_stale: closed`)")]
    NotLoaded,
    #[error(
        "signed key refused: the revocation list is {}s old, past `max_staleness` ({}s), and \
         `on_stale` is `closed`",
        age.as_secs(),
        max.as_secs()
    )]
    Stale { age: Duration, max: Duration },
}

impl Refused {
    /// What `jenny.auth.failures` counts it as.
    pub fn reason(&self) -> FailureReason {
        match self {
            Self::Revoked(_) => FailureReason::Revoked,
            Self::NotLoaded | Self::Stale { .. } => FailureReason::RevocationStale,
        }
    }
}

/// The revoked `jti`s, in memory, refreshed from a [`Store<RevokedKey>`](Store). See the
/// [module documentation](self).
///
/// [`admit`](Self::admit) is what verification calls: no I/O. Readiness asks it as a
/// [`HealthCheck`] named `revocation-list`.
pub struct RevocationList {
    settings: RevocationSettings,
    snapshot: ArcSwap<Snapshot>,
    /// Whether the current stale spell was logged, so it is logged once.
    warned: AtomicBool,
}

impl fmt::Debug for RevocationList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot.load();
        f.debug_struct("RevocationList")
            .field("settings", &self.settings)
            .field("revoked", &snapshot.revoked.len())
            .field("loaded", &snapshot.loaded_at.is_some())
            .finish()
    }
}

impl RevocationList {
    /// An empty list that has not been loaded yet.
    pub fn new(settings: RevocationSettings) -> Self {
        Self {
            settings,
            snapshot: ArcSwap::from_pointee(Snapshot::default()),
            warned: AtomicBool::new(false),
        }
    }

    pub fn settings(&self) -> &RevocationSettings {
        &self.settings
    }

    /// How long ago the last successful load was; `None` before the first.
    pub fn age(&self) -> Option<Duration> {
        self.snapshot
            .load()
            .loaded_at
            .map(|loaded| Instant::now().saturating_duration_since(loaded))
    }

    /// Whether the list has never loaded, or its last load is older than
    /// `max_staleness`.
    pub fn is_stale(&self) -> bool {
        self.age()
            .is_none_or(|age| age > self.settings.max_staleness)
    }

    /// How many `jti`s are revoked, as of the last load and this replica's revocations.
    pub fn len(&self) -> usize {
        self.snapshot.load().revoked.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the key `jti` may be accepted: not revoked, and the list fresh enough or
    /// `on_stale: open`. No I/O.
    pub fn admit(&self, jti: &str) -> Result<(), Refused> {
        let snapshot = self.snapshot.load();
        let age = snapshot
            .loaded_at
            .map(|loaded| Instant::now().saturating_duration_since(loaded));
        let stale = match age {
            None => Some(Refused::NotLoaded),
            Some(age) if age > self.settings.max_staleness => Some(Refused::Stale {
                age,
                max: self.settings.max_staleness,
            }),
            Some(_) => None,
        };
        if let Some(stale) = stale {
            let first = !self.warned.swap(true, Ordering::Relaxed);
            match self.settings.on_stale {
                OnStale::Closed => {
                    if first {
                        warn!("{stale}; every signed key is refused until a refresh succeeds");
                    }
                    return Err(stale);
                }
                OnStale::Open => {
                    if first {
                        warn!(
                            "the revocation list is stale (`{stale}`), and `on_stale` is \
                             `open`: signed keys are accepted on the list as it was"
                        );
                    }
                }
            }
        }
        if snapshot.revoked.contains_key(jti) {
            return Err(Refused::Revoked(jti.to_string()));
        }
        Ok(())
    }

    /// Reload the whole list from `store`, and prune the entries whose keys have
    /// expired. Returns how many `jti`s are revoked now.
    ///
    /// What this replica knew and that has not expired stays, even if a listing misses
    /// it: revocation is never undone by a store that lost an entry.
    pub async fn refresh(&self, store: &dyn Store<RevokedKey>) -> DomainResult<usize> {
        // Taken before the listing, so a slow one never makes the list look fresher.
        let started = Instant::now();
        let now = unix_now();
        let listed = list_all(store).await?;
        let mut fresh: HashMap<String, u64> = HashMap::with_capacity(listed.len());
        let mut expired = Vec::new();
        for entry in listed {
            if entry.is_expired_at(now) {
                expired.push(entry.jti);
            } else {
                fresh.insert(entry.jti, entry.expires_at);
            }
        }
        // Merged into what is there now, not what was there before the listing, so a
        // revocation `note`d meanwhile is kept.
        self.snapshot.rcu(|current| {
            let mut revoked = fresh.clone();
            for (jti, expires_at) in &current.revoked {
                if !outlived(*expires_at, now) {
                    revoked.entry(jti.clone()).or_insert(*expires_at);
                }
            }
            Snapshot {
                revoked,
                loaded_at: Some(started),
            }
        });
        let count = self.len();
        if self.warned.swap(false, Ordering::Relaxed) {
            info!(revoked = count, "the revocation list is fresh again");
        }
        // Best effort: another replica may prune the same entry first.
        for jti in expired {
            match store.remove(&jti, None).await {
                Ok(_) | Err(DomainError::NotFound) => debug!(jti, "pruned a revoked key"),
                Err(e) => debug!(jti, "could not prune a revoked key: {e}"),
            }
        }
        Ok(count)
    }

    /// Add `entry` to this replica's list at once, before the next refresh.
    pub fn note(&self, entry: &RevokedKey) {
        if entry.is_expired_at(unix_now()) {
            return;
        }
        self.snapshot.rcu(|current| {
            let mut revoked = current.revoked.clone();
            revoked.insert(entry.jti.clone(), entry.expires_at);
            Snapshot {
                revoked,
                loaded_at: current.loaded_at,
            }
        });
    }

    /// Refresh from `store` every `refresh_interval` (at once, when it has not been
    /// loaded yet) until `stop` resolves. A refresh that fails is logged, and the list
    /// ages; one cut short because `stop` resolved is not.
    pub async fn keep_fresh(
        self: Arc<Self>,
        store: Arc<dyn Store<RevokedKey>>,
        stop: impl Future<Output = ()> + Send,
    ) {
        // A list loaded already waits one interval; one that is not loads at once.
        let first = match self.age() {
            Some(_) => Instant::now() + self.settings.refresh_interval,
            None => Instant::now(),
        };
        let mut every = tokio::time::interval_at(first, self.settings.refresh_interval);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => break,
                _ = every.tick() => {
                    tokio::select! {
                        biased;
                        () = &mut stop => break,
                        refreshed = self.refresh(store.as_ref()) => {
                            if let Err(e) = refreshed {
                                warn!(
                                    age_seconds = self.age().map(|age| age.as_secs()),
                                    "could not refresh the revocation list: {e}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[async_trait]
impl HealthCheck for RevocationList {
    fn name(&self) -> &str {
        "revocation-list"
    }

    fn kind(&self) -> &str {
        "security"
    }

    /// Not ready while the list is stale under `on_stale: closed`, as every signed key
    /// is refused then. Under `open` it stays ready.
    async fn check(&self) -> Result<(), String> {
        if self.settings.on_stale == OnStale::Open {
            return Ok(());
        }
        match self.age() {
            None => Err("not loaded yet".to_string()),
            Some(age) if age > self.settings.max_staleness => Err(format!(
                "stale: last loaded {}s ago, past `max_staleness` ({}s)",
                age.as_secs(),
                self.settings.max_staleness.as_secs()
            )),
            Some(_) => Ok(()),
        }
    }
}

/// Every entry in `store`, page by page in id order.
async fn list_all(store: &dyn Store<RevokedKey>) -> DomainResult<Vec<RevokedKey>> {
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

/// What to revoke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokeRequest {
    jti: String,
    expires_at: u64,
    reason: Option<String>,
}

impl RevokeRequest {
    /// Revoke the key `jti`, whose `exp` is `expires_at` (seconds since the Unix epoch).
    pub fn new(jti: impl Into<String>, expires_at: u64) -> Self {
        Self {
            jti: jti.into(),
            expires_at,
            reason: None,
        }
    }

    /// Why, stored with the entry.
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn jti(&self) -> &str {
        &self.jti
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

/// What [`revoke`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Revocation {
    /// Stored now.
    Recorded(RevokedKey),
    /// It was revoked before; the entry that was there.
    AlreadyRevoked(RevokedKey),
    /// The key has expired already, leeway included: nothing to refuse, nothing stored.
    Expired,
}

/// The use case: store a [`RevokedKey`] for the request and add it to `list` at once.
/// Other replicas refuse the key from their next refresh on. Revoking twice is no
/// error. Fails when the `jti` is empty or the store cannot be written.
pub async fn revoke(
    store: &dyn Store<RevokedKey>,
    list: &RevocationList,
    request: RevokeRequest,
) -> DomainResult<Revocation> {
    if request.jti.trim().is_empty() {
        return Err(DomainError::invalid("a key to revoke needs its `jti`"));
    }
    // What a minted `jti` is made of (a UUID), and what every store can key by.
    if request.jti.len() > MAX_JTI_LENGTH
        || !request
            .jti
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(DomainError::invalid(format!(
            "`jti` must be at most {MAX_JTI_LENGTH} letters, digits, `-`, `_` or `.`"
        )));
    }
    if request
        .reason
        .as_ref()
        .is_some_and(|reason| reason.len() > MAX_REASON_LENGTH)
    {
        return Err(DomainError::invalid(format!(
            "a reason may be {MAX_REASON_LENGTH} bytes at most"
        )));
    }
    let now = unix_now();
    if outlived(request.expires_at, now) {
        return Ok(Revocation::Expired);
    }
    let entry = RevokedKey {
        jti: request.jti,
        revoked_at: now,
        expires_at: request.expires_at,
        reason: request.reason,
    };
    match store.insert(entry.clone()).await {
        Ok(_) => {
            list.note(&entry);
            Ok(Revocation::Recorded(entry))
        }
        Err(DomainError::Conflict { .. }) => {
            let existing = store
                .find(&entry.jti)
                .await?
                .map(|loaded| loaded.into_inner())
                .unwrap_or(entry);
            list.note(&existing);
            Ok(Revocation::AlreadyRevoked(existing))
        }
        Err(e) => Err(e),
    }
}

/// Whether a key whose `exp` is `expires_at` can no longer verify at `now`.
fn outlived(expires_at: u64, now: u64) -> bool {
    expires_at.saturating_add(LEEWAY_SECONDS) < now
}

/// The longest a `jti` may be.
const MAX_JTI_LENGTH: usize = 128;
/// The longest a reason may be.
const MAX_REASON_LENGTH: usize = 1024;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::memory::Memory;

    fn settings(on_stale: OnStale) -> RevocationSettings {
        RevocationSettings::new(Duration::from_secs(30), Duration::from_secs(300), on_stale)
            .unwrap()
    }

    fn entry(jti: &str, expires_at: u64) -> RevokedKey {
        RevokedKey {
            jti: jti.to_string(),
            revoked_at: unix_now(),
            expires_at,
            reason: None,
        }
    }

    fn in_an_hour() -> u64 {
        unix_now() + 3600
    }

    #[tokio::test(start_paused = true)]
    async fn closed_refuses_every_key_until_the_first_load() {
        let list = RevocationList::new(settings(OnStale::Closed));
        assert_eq!(list.admit("j-1"), Err(Refused::NotLoaded));
        assert_eq!(Refused::NotLoaded.reason(), FailureReason::RevocationStale);
        assert!(list.is_stale());
        assert!(HealthCheck::check(&list).await.is_err());

        list.refresh(&Memory::<RevokedKey>::new()).await.unwrap();
        assert_eq!(list.admit("j-1"), Ok(()));
        assert!(HealthCheck::check(&list).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn open_accepts_before_the_first_load() {
        let list = RevocationList::new(settings(OnStale::Open));
        assert_eq!(list.admit("j-1"), Ok(()));
        assert!(HealthCheck::check(&list).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_picks_up_a_revocation_made_elsewhere() {
        let store: Arc<dyn Store<RevokedKey>> = Arc::new(Memory::<RevokedKey>::new());
        let list = Arc::new(RevocationList::new(settings(OnStale::Closed)));
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let refresher = tokio::spawn(list.clone().keep_fresh(store.clone(), async move {
            let _ = stopping.await;
        }));
        // The first tick is immediate.
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(list.admit("j-1"), Ok(()));

        // Another replica revokes it: in the store, not in this list.
        let elsewhere = RevocationList::new(settings(OnStale::Closed));
        revoke(
            store.as_ref(),
            &elsewhere,
            RevokeRequest::new("j-1", in_an_hour()),
        )
        .await
        .unwrap();
        assert_eq!(list.admit("j-1"), Ok(()), "not before the next refresh");

        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(list.admit("j-1"), Err(Refused::Revoked("j-1".into())));
        assert_eq!(
            Refused::Revoked("j".into()).reason(),
            FailureReason::Revoked
        );
        assert_eq!(list.admit("j-2"), Ok(()));

        stop.send(()).unwrap();
        refresher.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn revoking_here_applies_here_at_once_and_twice_is_no_error() {
        let store = Memory::<RevokedKey>::new();
        let list = RevocationList::new(settings(OnStale::Closed));
        list.refresh(&store).await.unwrap();
        let exp = in_an_hour();
        let first = revoke(
            &store,
            &list,
            RevokeRequest::new("j-1", exp).with_reason("leaked"),
        )
        .await
        .unwrap();
        let Revocation::Recorded(recorded) = first else {
            panic!("{first:?}")
        };
        assert_eq!(recorded.reason.as_deref(), Some("leaked"));
        assert_eq!(recorded.expires_at, exp);
        assert!(list.admit("j-1").is_err());

        let again = revoke(&store, &list, RevokeRequest::new("j-1", exp))
            .await
            .unwrap();
        assert!(
            matches!(again, Revocation::AlreadyRevoked(ref e) if e.reason.as_deref() == Some("leaked"))
        );

        assert_eq!(
            revoke(&store, &list, RevokeRequest::new("j-old", 1))
                .await
                .unwrap(),
            Revocation::Expired
        );
        assert!(store.find(&"j-old".to_string()).await.unwrap().is_none());
        assert!(
            revoke(&store, &list, RevokeRequest::new(" ", exp))
                .await
                .is_err()
        );
        for bad in ["a b", "a:b", "a/b", &"j".repeat(129)] {
            assert!(
                matches!(
                    revoke(&store, &list, RevokeRequest::new(bad, exp)).await,
                    Err(DomainError::Invalid { .. })
                ),
                "{bad}"
            );
        }
        assert!(
            revoke(
                &store,
                &list,
                RevokeRequest::new("j-2", exp).with_reason("x".repeat(1025))
            )
            .await
            .is_err()
        );
    }

    /// A store that fails while `failing` is set.
    struct Flaky {
        inner: Memory<RevokedKey>,
        failing: AtomicBool,
    }

    #[async_trait]
    impl Store<RevokedKey> for Flaky {
        async fn find(
            &self,
            id: &String,
        ) -> DomainResult<Option<jenny_core::port::Loaded<RevokedKey>>> {
            self.inner.find(id).await
        }
        async fn insert(
            &self,
            aggregate: RevokedKey,
        ) -> DomainResult<jenny_core::port::Loaded<RevokedKey>> {
            self.inner.insert(aggregate).await
        }
        async fn save(
            &self,
            aggregate: jenny_core::port::Loaded<RevokedKey>,
        ) -> DomainResult<jenny_core::port::Loaded<RevokedKey>> {
            self.inner.save(aggregate).await
        }
        async fn remove(
            &self,
            id: &String,
            expected: Option<jenny_core::port::Version>,
        ) -> DomainResult<RevokedKey> {
            self.inner.remove(id, expected).await
        }
        async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<RevokedKey>> {
            if self.failing.load(Ordering::Relaxed) {
                return Err(DomainError::internal("the store is down"));
            }
            self.inner.list(criteria).await
        }
    }

    async fn stale_after_an_outage(on_stale: OnStale) -> RevocationList {
        let store = Flaky {
            inner: Memory::new(),
            failing: AtomicBool::new(false),
        };
        let list = RevocationList::new(settings(on_stale));
        revoke(&store, &list, RevokeRequest::new("j-revoked", in_an_hour()))
            .await
            .unwrap();
        list.refresh(&store).await.unwrap();
        store.failing.store(true, Ordering::Relaxed);

        tokio::time::advance(Duration::from_secs(299)).await;
        assert!(list.refresh(&store).await.is_err());
        assert_eq!(list.admit("j-1"), Ok(()), "within max_staleness");
        assert!(HealthCheck::check(&list).await.is_ok());

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(list.refresh(&store).await.is_err());
        assert!(list.is_stale());
        list
    }

    #[tokio::test(start_paused = true)]
    async fn closed_refuses_every_key_past_max_staleness() {
        let list = stale_after_an_outage(OnStale::Closed).await;
        let refused = list.admit("j-1").unwrap_err();
        assert!(matches!(refused, Refused::Stale { .. }), "{refused}");
        assert!(refused.to_string().contains("max_staleness"), "{refused}");
        assert_eq!(refused.reason(), FailureReason::RevocationStale);
        assert!(matches!(
            list.admit("j-revoked"),
            Err(Refused::Stale { .. })
        ));
        let not_ready = HealthCheck::check(&list).await.unwrap_err();
        assert!(not_ready.contains("stale"), "{not_ready}");
    }

    #[tokio::test(start_paused = true)]
    async fn open_accepts_past_max_staleness_but_still_refuses_what_it_knew() {
        let list = stale_after_an_outage(OnStale::Open).await;
        assert_eq!(list.admit("j-1"), Ok(()));
        assert_eq!(
            list.admit("j-revoked"),
            Err(Refused::Revoked("j-revoked".into()))
        );
        assert!(HealthCheck::check(&list).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_successful_refresh_ends_a_stale_spell() {
        let store = Memory::<RevokedKey>::new();
        let list = RevocationList::new(settings(OnStale::Closed));
        list.refresh(&store).await.unwrap();
        tokio::time::advance(Duration::from_secs(301)).await;
        assert!(list.admit("j").is_err());
        list.refresh(&store).await.unwrap();
        assert_eq!(list.admit("j"), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_entries_are_pruned_and_unexpired_ones_survive_a_lost_entry() {
        let store = Memory::<RevokedKey>::new();
        store.insert(entry("j-expired", 1)).await.unwrap();
        store.insert(entry("j-live", in_an_hour())).await.unwrap();
        let list = RevocationList::new(settings(OnStale::Closed));
        assert_eq!(list.refresh(&store).await.unwrap(), 1);
        assert!(
            store
                .find(&"j-expired".to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.find(&"j-live".to_string()).await.unwrap().is_some());
        assert_eq!(list.admit("j-expired"), Ok(()));

        // An entry that vanishes before its key expires is still refused here.
        store.remove(&"j-live".to_string(), None).await.unwrap();
        assert_eq!(list.refresh(&store).await.unwrap(), 1);
        assert!(list.admit("j-live").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_just_past_its_exp_stays_revoked_through_the_leeway() {
        let store = Memory::<RevokedKey>::new();
        let list = RevocationList::new(settings(OnStale::Closed));
        list.refresh(&store).await.unwrap();
        // Verification still accepts it for a minute past `exp`, so revoking counts...
        let just_expired = unix_now() - 10;
        assert!(matches!(
            revoke(&store, &list, RevokeRequest::new("j-late", just_expired))
                .await
                .unwrap(),
            Revocation::Recorded(_)
        ));
        // ...and the entry survives a refresh rather than being pruned.
        list.refresh(&store).await.unwrap();
        assert!(list.admit("j-late").is_err());
        assert!(store.find(&"j-late".to_string()).await.unwrap().is_some());
        assert!(!entry("j", just_expired).is_expired_at(unix_now()));
        assert!(entry("j", just_expired).is_expired_at(unix_now() + LEEWAY_SECONDS));
    }

    /// A store whose listing lets a revocation land while it runs.
    struct Interleaved {
        inner: Memory<RevokedKey>,
        list: Arc<RevocationList>,
    }

    #[async_trait]
    impl Store<RevokedKey> for Interleaved {
        async fn find(
            &self,
            id: &String,
        ) -> DomainResult<Option<jenny_core::port::Loaded<RevokedKey>>> {
            self.inner.find(id).await
        }
        async fn insert(
            &self,
            aggregate: RevokedKey,
        ) -> DomainResult<jenny_core::port::Loaded<RevokedKey>> {
            self.inner.insert(aggregate).await
        }
        async fn save(
            &self,
            aggregate: jenny_core::port::Loaded<RevokedKey>,
        ) -> DomainResult<jenny_core::port::Loaded<RevokedKey>> {
            self.inner.save(aggregate).await
        }
        async fn remove(
            &self,
            id: &String,
            expected: Option<jenny_core::port::Version>,
        ) -> DomainResult<RevokedKey> {
            self.inner.remove(id, expected).await
        }
        async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<RevokedKey>> {
            let listed = self.inner.list(criteria).await?;
            // After the page was read: this replica revokes a key meanwhile.
            self.list.note(&entry("j-meanwhile", in_an_hour()));
            Ok(listed)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_revocation_noted_during_a_refresh_is_kept() {
        let list = Arc::new(RevocationList::new(settings(OnStale::Closed)));
        let store = Interleaved {
            inner: Memory::new(),
            list: list.clone(),
        };
        list.refresh(&store).await.unwrap();
        assert!(list.admit("j-meanwhile").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_full_list_is_read_past_one_page() {
        let store = Memory::<RevokedKey>::new();
        let total = MAX_PAGE_SIZE as usize + 7;
        let exp = in_an_hour();
        for n in 0..total {
            store
                .insert(entry(&format!("j-{n:05}"), exp))
                .await
                .unwrap();
        }
        let list = RevocationList::new(settings(OnStale::Closed));
        assert_eq!(list.refresh(&store).await.unwrap(), total);
        assert!(list.admit(&format!("j-{:05}", total - 1)).is_err());
    }

    #[test]
    fn configuration_has_defaults_and_refuses_nonsense() {
        let config: RevocationConfig =
            serde_json::from_value(serde_json::json!({ "store": "postgres" })).unwrap();
        assert_eq!(config.store, RevocationStore::Postgres);
        assert_eq!(config.settings().unwrap(), RevocationSettings::default());

        let config: RevocationConfig = serde_json::from_value(serde_json::json!({
            "store": "nats", "refresh_interval": "10s", "max_staleness": 60, "on_stale": "open"
        }))
        .unwrap();
        let settings = config.settings().unwrap();
        assert_eq!(settings.refresh_interval(), Duration::from_secs(10));
        assert_eq!(settings.max_staleness(), Duration::from_secs(60));
        assert_eq!(settings.on_stale(), OnStale::Open);

        let too_short: RevocationConfig = serde_json::from_value(serde_json::json!({
            "store": "memory", "refresh_interval": "1m", "max_staleness": "1m"
        }))
        .unwrap();
        assert!(matches!(
            too_short.settings(),
            Err(RevocationConfigError::MaxStaleness { .. })
        ));
        let zero: RevocationConfig = serde_json::from_value(serde_json::json!({
            "store": "memory", "refresh_interval": 0
        }))
        .unwrap();
        assert_eq!(zero.settings(), Err(RevocationConfigError::RefreshInterval));
        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "store": "redis" }),
            serde_json::json!({ "store": "memory", "on_stale": "maybe" }),
            serde_json::json!({ "store": "memory", "ttl": 3 }),
        ] {
            assert!(
                serde_json::from_value::<RevocationConfig>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_entry_round_trips_as_an_aggregate() {
        let entry = RevokedKey {
            reason: Some("leaked".into()),
            ..entry("j-1", 42)
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["jti"], "j-1");
        assert_eq!(json["expires_at"], 42);
        assert_eq!(serde_json::from_value::<RevokedKey>(json).unwrap(), entry);
        assert_eq!(entry.id(), "j-1");
        assert!(entry.is_expired_at(43 + LEEWAY_SECONDS));
        assert!(!entry.is_expired_at(42 + LEEWAY_SECONDS));
    }
}
