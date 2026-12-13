//! A [`Store`] over a NATS JetStream key-value bucket.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::ConnectOptions;
use async_nats::jetstream::ErrorCode;
use async_nats::jetstream::consumer::push::OrderedConfig;
use async_nats::jetstream::consumer::{DeliverPolicy, ReplayPolicy};
use async_nats::jetstream::stream::ConsumerErrorKind;
use async_nats::jetstream::{self, kv};
use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use jenny_core::domain::{Aggregate, Criteria, DomainError, DomainResult, ValueKind};
use jenny_core::memory::Queryable;
use jenny_core::port::outbound::HealthCheck;
use jenny_core::port::store::{Loaded, Store, Version, encode, expect_version};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinHandle;

use crate::connection::NatsConnectionConfig;
use crate::rotation::Watcher;

/// The service's NATS connection, shared by its key-value stores and its gateway, made
/// on first use.
///
/// Cheap to clone. Wiring is synchronous and runs before the server is up, so this does
/// not connect when it is built: [`prepare`](Self::prepare) connects and creates the
/// buckets of every store handed out, and the runtime calls it before binding its
/// socket, so a NATS that is down, or refuses the service's credentials, stops the
/// service at startup. A store used before that connects and opens its bucket on its
/// first call.
///
/// The connection is configured by a [`NatsConnectionConfig`] (ADR-031): TLS, client
/// certificates and credentials. Once connected, a task looks at the files it names
/// every `refresh_interval` seconds, and forces a reconnect when they rotated and are
/// complete, so a renewed certificate is used without a restart.
/// [`close`](Self::close) stops it.
///
/// ```no_run
/// # use jenny_messaging::connection::NatsConnectionConfig;
/// # use jenny_messaging::kv::Nats;
/// # #[derive(serde::Serialize, serde::Deserialize)] struct Session { id: String }
/// # impl jenny_core::domain::Aggregate for Session { type Id = String; const KIND: &'static str = "session"; fn id(&self) -> String { self.id.clone() } }
/// # async fn wire() -> anyhow::Result<()> {
/// let nats = Nats::new(NatsConnectionConfig::new("nats://localhost:4222"), "my-notes");
/// let sessions = nats.kv::<Session>();          // bucket `my-notes-session`
/// let events = nats.gateway("my-notes", "my-notes.*"); // the same connection
/// nats.prepare().await?;                        // the runtime does this before serving
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Nats {
    pub(crate) inner: Arc<Inner>,
}

/// Adjusts the options built from the configuration, or replaces them.
pub type OptionsHook = Arc<dyn Fn(ConnectOptions) -> ConnectOptions + Send + Sync>;

pub(crate) struct Inner {
    config: NatsConnectionConfig,
    hook: Option<OptionsHook>,
    prefix: String,
    client: OnceCell<async_nats::Client>,
    buckets: Mutex<Vec<Arc<Bucket>>>,
    /// Every lease handed out, its bucket opened by `prepare`.
    leases: Mutex<Vec<crate::lease::NatsLease>>,
    /// Tells the file watcher to stop; dropped with the last handle, which stops it too.
    stop: watch::Sender<bool>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    /// How many times the client has connected again after losing the connection, from
    /// its event callback; what the stream hub's NATS source logs a resubscription on.
    reconnects: Arc<watch::Sender<u64>>,
}

/// One bucket, opened — or created — once.
struct Bucket {
    name: String,
    /// What this handle's [`Loaded`]s carry their revisions under: the name and a
    /// number unique in the process, since a revision means nothing in another bucket,
    /// nor in one of the same name on another server.
    origin: Arc<str>,
    store: OnceCell<kv::Store>,
}

/// Numbers the buckets opened in this process, for [`Bucket::origin`].
static BUCKETS_OPENED: AtomicU64 = AtomicU64::new(0);

impl Nats {
    /// A connection configured by `config`, which is validated when it connects.
    /// `prefix` namespaces the buckets, so services sharing a NATS do not share data by
    /// accident.
    pub fn new(config: NatsConnectionConfig, prefix: impl Into<String>) -> Self {
        Self::build(config, None, prefix.into())
    }

    /// [`new`](Self::new), with `options` adjusting the [`ConnectOptions`] built from
    /// `config` — for credentials kept somewhere the configuration cannot name. It runs
    /// before each attempt at the first connection; reconnects reuse what it returned.
    /// It may extend or replace them; the files `config` names are still the only ones
    /// watched. They come with an event callback of jenny's that tells the stream hub
    /// about reconnects. A hook that sets an `event_callback` of its own, or returns new
    /// `ConnectOptions` rather than extending the ones it is given (as
    /// `with_auth_callback` requires), drops it, and the hub then logs no
    /// resubscription.
    pub fn with_options(
        config: NatsConnectionConfig,
        prefix: impl Into<String>,
        options: impl Fn(ConnectOptions) -> ConnectOptions + Send + Sync + 'static,
    ) -> Self {
        Self::build(config, Some(Arc::new(options)), prefix.into())
    }

    pub(crate) fn build(
        config: NatsConnectionConfig,
        hook: Option<OptionsHook>,
        prefix: String,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                hook,
                prefix,
                client: OnceCell::new(),
                buckets: Mutex::new(Vec::new()),
                leases: Mutex::new(Vec::new()),
                stop: watch::Sender::new(false),
                watcher: Mutex::new(None),
                reconnects: Arc::new(watch::Sender::new(0)),
            }),
        }
    }

    /// A store for `A` in the bucket `<prefix>-<kind>`.
    ///
    /// Panics when that is not a valid bucket name (letters, digits, `-` and `_`): the
    /// prefix and the kind are configuration and code, so it is a mistake to fix there.
    ///
    /// Each call is a handle of its own: save through the one that loaded, or the save
    /// pays a read to learn the entry's revision (see [`NatsKv`]).
    pub fn kv<A: Aggregate>(&self) -> NatsKv<A> {
        self.kv_in(&format!("{}-{}", self.inner.prefix, A::KIND))
    }

    /// [`kv`](Self::kv) in a bucket of your choosing.
    pub fn kv_in<A: Aggregate>(&self, bucket: &str) -> NatsKv<A> {
        assert!(
            !bucket.is_empty()
                && bucket
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "`{bucket}` is not a valid NATS bucket name: use letters, digits, `-` and `_`"
        );
        let opened = BUCKETS_OPENED.fetch_add(1, Ordering::Relaxed);
        let bucket = Arc::new(Bucket {
            name: bucket.to_string(),
            origin: format!("{bucket}#{opened}").into(),
            store: OnceCell::new(),
        });
        self.inner
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(bucket.clone());
        NatsKv {
            nats: self.inner.clone(),
            bucket,
            queryable: Queryable::default(),
            kind: PhantomData,
        }
    }

    /// Leases in the bucket [`lease_bucket`](Self::lease_bucket), `<prefix>-leases`, each
    /// lasting `ttl`, the bucket's `max_age`. The runtime uses it for
    /// `tasks.lease.backend: nats`; a service may use it for leader election of its own.
    /// See [`NatsLease`](crate::lease::NatsLease).
    ///
    /// Panics when that is not a valid bucket name, like [`kv`](Self::kv). An aggregate
    /// whose kind is `leases` would share the bucket: use [`lease_in`](Self::lease_in) or
    /// [`kv_in`](Self::kv_in) to keep them apart.
    pub fn lease(&self, ttl: Duration) -> crate::lease::NatsLease {
        self.lease_in(&self.lease_bucket(), ttl)
    }

    /// The bucket [`lease`](Self::lease) uses: `<prefix>-leases`, namespaced like the
    /// stores' buckets, so services sharing a NATS account do not share leases.
    pub fn lease_bucket(&self) -> String {
        format!("{}-leases", self.inner.prefix)
    }

    /// [`lease`](Self::lease) in a bucket of your choosing. Panics when `bucket` is not a
    /// valid bucket name, or `ttl` is zero.
    pub fn lease_in(&self, bucket: &str, ttl: Duration) -> crate::lease::NatsLease {
        assert!(
            !bucket.is_empty()
                && bucket
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "`{bucket}` is not a valid NATS bucket name: use letters, digits, `-` and `_`"
        );
        assert!(!ttl.is_zero(), "a lease ttl of zero would never hold");
        let lease = crate::lease::NatsLease {
            nats: self.inner.clone(),
            bucket: bucket.to_string(),
            ttl,
            store: Arc::default(),
        };
        self.inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(lease.clone());
        lease
    }

    /// The connected client, connecting the first time.
    ///
    /// Fails with the server's reason when it refuses the connection: an invalid
    /// configuration, a certificate it does not trust, credentials it does not accept.
    pub async fn client(&self) -> anyhow::Result<async_nats::Client> {
        self.inner.client().await.cloned()
    }

    /// Whether the server required this connection to authenticate, which it then
    /// requires of every client, publishers included. Connects the first time.
    ///
    /// This is what decides whether inbound caller headers are trusted: it holds however
    /// the credentials were given (`messaging.nats.auth`, a client certificate the server
    /// maps to a user, a `nats_options` hook). A server with `no_auth_user` reports it too,
    /// yet admits anonymous clients as that user: give that user no publish permission
    /// where caller headers are trusted.
    pub async fn is_authenticated(&self) -> anyhow::Result<bool> {
        Ok(self.inner.client().await?.server_info().auth_required)
    }

    /// Connect, and open or create the bucket of every store and lease handed out.
    pub async fn prepare(&self) -> anyhow::Result<()> {
        self.inner.client().await?;
        let buckets = self
            .inner
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for bucket in buckets {
            self.inner
                .store(&bucket)
                .await
                .map_err(|e| anyhow::anyhow!("opening NATS bucket `{}`: {e}", bucket.name))?;
        }
        let leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for lease in leases {
            lease.store().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(())
    }

    /// Stop watching the credential files, flush what was published, and start draining
    /// the connection, which closes the client for every handle.
    pub async fn close(&self) {
        let _ = self.inner.stop.send(true);
        let watcher = self
            .inner
            .watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(watcher) = watcher {
            let _ = watcher.await;
        }
        if let Some(client) = self.inner.client.get() {
            // `drain` only asks; flushing first is what waits for buffered publishes.
            if let Err(e) = client.flush().await {
                tracing::debug!(error = %e, "flushing the NATS connection");
            }
            if let Err(e) = client.drain().await {
                tracing::debug!(error = %e, "draining the NATS connection");
            }
        }
    }

    /// Readiness for this connection.
    pub fn health_check(&self) -> NatsKvCheck {
        NatsKvCheck {
            inner: self.inner.clone(),
        }
    }
}

/// An event callback counting reconnects into `count`: a `Connected` that follows a
/// `Disconnected`, so the first connection is not one.
fn reconnect_counter(
    count: Arc<watch::Sender<u64>>,
) -> impl Fn(async_nats::Event) -> std::future::Ready<()> + Send + Sync + 'static {
    let disconnected = std::sync::atomic::AtomicBool::new(false);
    move |event| {
        use std::sync::atomic::Ordering;
        match event {
            async_nats::Event::Disconnected => disconnected.store(true, Ordering::SeqCst),
            async_nats::Event::Connected if disconnected.swap(false, Ordering::SeqCst) => {
                count.send_modify(|n| *n += 1);
            }
            _ => {}
        }
        std::future::ready(())
    }
}

impl Inner {
    pub(crate) async fn client(&self) -> anyhow::Result<&async_nats::Client> {
        self.client
            .get_or_try_init(|| async {
                let config = &self.config;
                let mut options = config
                    .connect_options()
                    .map_err(|e| anyhow::anyhow!("invalid NATS configuration: {e}"))?;
                // Before the hook, so a callback of its own replaces this one (and the
                // stream hub then logs no resubscription).
                options = options.event_callback(reconnect_counter(self.reconnects.clone()));
                if let Some(hook) = &self.hook {
                    options = hook(options);
                }
                let servers = config.server_addrs()?;
                // Taken before the client reads the files, so a rotation while it
                // connects is still seen.
                let files = config.files();
                let fingerprint = files.fingerprint().await;
                let client = options.connect(servers).await.map_err(|e| {
                    anyhow::anyhow!("connecting to NATS at `{}`: {}", url(config), reason(&e))
                })?;
                if !files.is_empty() {
                    let handle = Watcher::new(files, fingerprint).spawn(
                        client.clone(),
                        Duration::from_secs(config.refresh_interval),
                        self.stop.subscribe(),
                    );
                    *self
                        .watcher
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
                }
                Ok(client)
            })
            .await
    }

    /// Changes each time the client connects again after losing the connection.
    pub(crate) fn reconnects(&self) -> watch::Receiver<u64> {
        self.reconnects.subscribe()
    }

    async fn store<'a>(&self, bucket: &'a Bucket) -> DomainResult<&'a kv::Store> {
        bucket
            .store
            .get_or_try_init(|| async {
                let client = self
                    .client()
                    .await
                    .map_err(|e| DomainError::internal(e.to_string()))?;
                let jetstream = jetstream::new(client.clone());
                match jetstream.get_key_value(&bucket.name).await {
                    Ok(store) => Ok(store),
                    Err(_) => jetstream
                        .create_key_value(kv::Config {
                            bucket: bucket.name.clone(),
                            // Versions are this store's own; the bucket only needs the
                            // latest value of each key.
                            history: 1,
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| {
                            DomainError::internal(format!(
                                "creating NATS bucket `{}`: {e}",
                                bucket.name
                            ))
                        }),
                }
            })
            .await
    }
}

/// The configured URL, for messages.
fn url(config: &NatsConnectionConfig) -> &str {
    config.url.as_deref().unwrap_or_default()
}

/// A connect error with every cause it carries: the server's own words are usually in
/// the innermost one.
fn reason(error: &(dyn std::error::Error + 'static)) -> String {
    let mut reason = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !reason.contains(&text) {
            reason = format!("{reason}: {text}");
        }
        source = cause.source();
    }
    reason
}

impl fmt::Debug for Nats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nats")
            .field("prefix", &self.inner.prefix)
            .field("connected", &self.inner.client.initialized())
            .finish_non_exhaustive()
    }
}

/// Aggregates of one kind in a JetStream key-value bucket, one key each.
///
/// A good fit for what is read and written by id and rarely listed — sessions,
/// preferences, the state of a long-running process — and for services that already run
/// NATS and want no database. Each value is the aggregate's document beside its version,
/// `{ "version": 3, "document": { … } }`, so versions count writes from 1 as in every
/// other store, whatever revision the bucket assigns.
///
/// Every save writes with the bucket's compare-and-swap on the entry's revision, so a
/// write since the aggregate was read is refused rather than overwritten. What this store
/// loaded or wrote remembers that revision ([`Loaded::store_revision`], under this handle's
/// own origin), so saving it is one round trip; an aggregate loaded elsewhere, from
/// another bucket or through another handle, is read again first and its version checked.
///
/// Listing reads every entry in the bucket in one pass and filters, sorts and pages in
/// memory with the same [`Queryable`] allowlist as [`Memory`](jenny_core::memory::Memory).
/// That is fine for hundreds of aggregates and wrong for millions; use Postgres for those.
///
/// Ids become keys, which NATS restricts to letters, digits and `-/_=.`, not starting
/// or ending with `.`. UUIDs and numbers are fine; an id that is not is an internal
/// error, since it means the aggregate does not suit this store.
pub struct NatsKv<A> {
    nats: Arc<Inner>,
    bucket: Arc<Bucket>,
    queryable: Queryable,
    kind: PhantomData<fn() -> A>,
}

/// What a value in the bucket holds.
#[derive(Serialize, Deserialize)]
struct Stored {
    version: u64,
    document: Value,
}

impl<A: Aggregate> NatsKv<A> {
    /// The attribute paths a listing may sort and filter on, and what each holds.
    pub fn queryable<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = (P, ValueKind)>,
        P: Into<String>,
    {
        self.queryable = Queryable::new(paths);
        self
    }

    /// The bucket's revision this handle recorded on `loaded` when it read or wrote it;
    /// `None` for what another bucket or handle loaded, which a save reads again first.
    pub fn revision(&self, loaded: &Loaded<A>) -> Option<u64> {
        loaded.store_revision(&self.bucket.origin)
    }

    async fn store(&self) -> DomainResult<&kv::Store> {
        self.nats.store(&self.bucket).await
    }

    /// The entry under `key` and what it holds, unless there is none or it was deleted.
    async fn read(&self, key: &str) -> DomainResult<Option<(u64, Stored)>> {
        let entry =
            self.store().await?.entry(key).await.map_err(|e| {
                DomainError::internal(format!("reading `{key}` from NATS bucket: {e}"))
            })?;
        match entry {
            Some(entry) if entry.operation == kv::Operation::Put => {
                Ok(Some((entry.revision, Self::decode(key, &entry.value)?)))
            }
            _ => Ok(None),
        }
    }

    /// A value read from the bucket under `key`.
    fn decode(key: &str, value: &[u8]) -> DomainResult<Stored> {
        serde_json::from_slice::<Stored>(value).map_err(|e| {
            DomainError::internal(format!(
                "a stored {} under `{key}` is not a jenny value: {e}",
                A::KIND
            ))
        })
    }

    /// Every key's latest value in the bucket, in key order, in one pass of an ordered consumer that is
    /// deleted afterwards, whatever the pass returned.
    ///
    /// `kv::Store::keys` would leave its consumer to expire after 30 s, so concurrent
    /// listings exhaust JetStream's consumers, and it delivers headers only, leaving a read
    /// per key (#227).
    async fn entries(&self, store: &kv::Store) -> DomainResult<Vec<(String, Stored)>> {
        let client = self.nats.client().await.map_err(|e| self.listing(e))?;
        let consumer = store
            .stream
            .create_consumer(OrderedConfig {
                deliver_subject: client.new_inbox(),
                description: Some("jenny listing".to_string()),
                filter_subject: format!("{}>", store.prefix),
                headers_only: false,
                replay_policy: ReplayPolicy::Instant,
                // The latest value of each key, or the marker that removed it.
                deliver_policy: DeliverPolicy::LastPerSubject,
                ..Default::default()
            })
            .await
            .map_err(|e| self.listing(e))?;
        let name = consumer.cached_info().name.clone();
        let entries = self.deliver(store, consumer).await;
        match store.stream.delete_consumer(&name).await {
            Ok(_) => {}
            Err(e) if is_consumer_not_found(e.kind()) => {}
            // The server removes it after its inactivity threshold anyway.
            Err(e) => tracing::warn!(
                bucket = %self.bucket.name,
                consumer = %name,
                error = %e,
                "deleting a listing's NATS consumer"
            ),
        }
        entries
    }

    /// What `consumer` delivers, until nothing is pending: each key's latest value, in key
    /// order.
    ///
    /// The consumer also delivers what is written while it runs, so a key can come twice.
    /// The later message wins: a key rewritten during the pass is listed once, with its new
    /// value, and one removed during it is not listed.
    async fn deliver(
        &self,
        store: &kv::Store,
        consumer: jetstream::consumer::Consumer<OrderedConfig>,
    ) -> DomainResult<Vec<(String, Stored)>> {
        let mut latest = BTreeMap::new();
        // An empty bucket: nothing will come, not even a message saying so.
        if consumer.cached_info().num_pending == 0 {
            return Ok(Vec::new());
        }
        // The original consumer's name. Should the ordered consumer recreate itself (a
        // sequence gap), async-nats deletes this one, and the server removes the new one
        // after its inactivity threshold.
        let name = consumer.cached_info().name.clone();
        let mut messages = consumer.messages().await.map_err(|e| self.listing(e))?;
        let mut delivered = Delivered::default();
        let mut idle = 0;
        let mut target = None;
        loop {
            let message = match tokio::time::timeout(LISTING_IDLE, messages.next()).await {
                Ok(Some(message)) => message.map_err(|e| self.listing(e))?,
                Ok(None) => return Err(self.listing("the consumer's subscription ended")),
                // The pending count can go stale when entries disappear before they are
                // delivered (an age limit, a purge), and then no message says it is 0. Ask
                // the server, as `kv::Store::keys` does after an idle heartbeat.
                Err(_) => {
                    if delivered.all(store, &name).await {
                        break;
                    }
                    idle += 1;
                    if idle == LISTING_IDLE_CHECKS {
                        return Err(self.listing(format!(
                            "nothing delivered for {:?}",
                            LISTING_IDLE * LISTING_IDLE_CHECKS
                        )));
                    }
                    continue;
                }
            };
            idle = 0;
            let info = message.info().map_err(|e| self.listing(e))?;
            delivered = Delivered {
                consumer: info.consumer_sequence,
                stream: info.stream_sequence,
            };
            let pending = info.pending;
            let key = message
                .subject
                .strip_prefix(store.prefix.as_str())
                .unwrap_or(&message.subject)
                .to_string();
            let stored = if is_removal(message.headers.as_ref()) {
                None
            } else {
                Some(Self::decode(&key, &message.payload)?)
            };
            latest.insert(key, stored);
            if pending == 0 && target.is_none() {
                // The pending count can reach 0 too early: a key rewritten during the pass
                // loses its earlier message (the bucket keeps one per key) before that was
                // delivered, and its new one is not always counted. Read on to what the
                // stream holds now, which bounds the pass under steady writes too.
                let last = store
                    .stream
                    .get_info()
                    .await
                    .map_err(|e| self.listing(e))?
                    .state
                    .last_sequence;
                target = Some(last);
            }
            if target.is_some_and(|last| delivered.stream >= last) {
                break;
            }
        }
        Ok(latest
            .into_iter()
            .filter_map(|(key, stored)| Some((key, stored?)))
            .collect())
    }

    /// An error listing this bucket.
    fn listing(&self, error: impl fmt::Display) -> DomainError {
        DomainError::internal(format!(
            "listing NATS bucket `{}`: {error}",
            self.bucket.name
        ))
    }

    fn value(document: Value, version: Version) -> DomainResult<Bytes> {
        serde_json::to_vec(&Stored {
            version: version.get(),
            document,
        })
        .map(Bytes::from)
        .map_err(|e| DomainError::internal(format!("could not encode a {}: {e}", A::KIND)))
    }
}

#[async_trait]
impl<A: Aggregate> Store<A> for NatsKv<A> {
    async fn find(&self, id: &A::Id) -> DomainResult<Option<Loaded<A>>> {
        jenny_core::metrics::framework::store_operation(&self.bucket.name, "load", async move {
            let key = key::<A>(id)?;
            match self.read(&key).await? {
                // The revision lets `save` write conditionally without reading again.
                Some((revision, stored)) => Ok(Some(
                    Loaded::<A>::decode(stored.document, Version::new(stored.version))?
                        .with_store_revision(self.bucket.origin.clone(), revision),
                )),
                None => Ok(None),
            }
        })
        .await
    }

    async fn insert(&self, aggregate: A) -> DomainResult<Loaded<A>> {
        jenny_core::metrics::framework::store_operation(&self.bucket.name, "insert", async move {
            let key = key::<A>(&aggregate.id())?;
            let value = Self::value(encode(&aggregate)?, Version::FIRST)?;
            match self.store().await?.create(&key, value).await {
                Ok(revision) => Ok(Loaded::written(aggregate, Version::FIRST)?
                    .with_store_revision(self.bucket.origin.clone(), revision)),
                Err(e) if e.kind() == kv::CreateErrorKind::AlreadyExists => Err(
                    DomainError::conflict(format!("{} {key} already exists", A::KIND)),
                ),
                Err(e) => Err(DomainError::internal(format!(
                    "writing `{key}` to NATS bucket: {e}"
                ))),
            }
        })
        .await
    }

    async fn save(&self, aggregate: Loaded<A>) -> DomainResult<Loaded<A>> {
        jenny_core::metrics::framework::store_operation(&self.bucket.name, "save", async move {
            let key = key::<A>(&aggregate.id())?;
            let read_at = aggregate.version();
            // What this store loaded carries the entry's revision, which is all the
            // compare-and-swap needs; anything else is read first, to learn it.
            let revision = match aggregate.store_revision(&self.bucket.origin) {
                Some(revision) => revision,
                None => {
                    let Some((revision, stored)) = self.read(&key).await? else {
                        return Err(DomainError::not_found());
                    };
                    let current = Version::new(stored.version);
                    if current != read_at {
                        return Err(stale_write::<A>(&key, read_at, current));
                    }
                    revision
                }
            };
            let next = read_at.next();
            let value = Self::value(aggregate.document()?, next)?;
            match self.store().await?.update(&key, value, revision).await {
                Ok(revision) => Ok(Loaded::written(aggregate.into_inner(), next)?
                    .with_store_revision(self.bucket.origin.clone(), revision)),
                // Someone wrote since it was read, or removed it.
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    Err(self.lost_race(&key, read_at).await)
                }
                Err(e) => Err(DomainError::internal(format!(
                    "writing `{key}` to NATS bucket: {e}"
                ))),
            }
        })
        .await
    }

    async fn remove(&self, id: &A::Id, expected: Option<Version>) -> DomainResult<A> {
        jenny_core::metrics::framework::store_operation(&self.bucket.name, "remove", async move {
            let key = key::<A>(id)?;
            let Some((revision, stored)) = self.read(&key).await? else {
                return Err(DomainError::not_found());
            };
            let current = Version::new(stored.version);
            expect_version::<A>(id, expected, current)?;
            let aggregate = Loaded::<A>::decode(stored.document, current)?.into_inner();
            match self
                .store()
                .await?
                .delete_expect_revision(&key, Some(revision))
                .await
            {
                Ok(()) => Ok(aggregate),
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    Err(DomainError::conflict(format!(
                        "{} {key} changed while it was being removed",
                        A::KIND
                    )))
                }
                Err(e) => Err(DomainError::internal(format!(
                    "removing `{key}` from NATS bucket: {e}"
                ))),
            }
        })
        .await
    }

    async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<A>> {
        jenny_core::metrics::framework::store_operation(&self.bucket.name, "list", async move {
            let store = self.store().await?;
            // In key order, so ties in a sort come back the same way on every page.
            let documents = self
                .entries(store)
                .await?
                .into_iter()
                .map(|(_, stored)| (Version::new(stored.version), stored.document))
                .collect();
            self.queryable
                .select(criteria, documents)?
                .into_iter()
                .map(|(version, document)| Ok(Loaded::<A>::decode(document, version)?.into_inner()))
                .collect()
        })
        .await
    }
}

impl<A> fmt::Debug for NatsKv<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatsKv")
            .field("bucket", &self.bucket.name)
            .finish_non_exhaustive()
    }
}

/// Readiness for a [`Nats`] connection: connected, and JetStream answering.
///
/// Anything but [`Connected`](async_nats::connection::State::Connected) is not ready,
/// which includes a client that is reconnecting because the server no longer accepts
/// its credentials.
pub struct NatsKvCheck {
    inner: Arc<Inner>,
}

#[async_trait]
impl HealthCheck for NatsKvCheck {
    fn name(&self) -> &str {
        "nats"
    }

    fn kind(&self) -> &str {
        "store"
    }

    async fn check(&self) -> Result<(), String> {
        let client = self.inner.client().await.map_err(|e| e.to_string())?;
        match client.connection_state() {
            async_nats::connection::State::Connected => {}
            state => return Err(format!("the NATS connection is {state:?}")),
        }
        jetstream::new(client.clone())
            .query_account()
            .await
            .map(drop)
            .map_err(|e| format!("JetStream is not answering: {e}"))
    }
}

/// How long a listing waits for its next entry before asking whether it has them all.
const LISTING_IDLE: Duration = Duration::from_secs(2);

/// How many times in a row a listing asks before it gives up.
const LISTING_IDLE_CHECKS: u32 = 5;

/// The sequences of the last message a listing's consumer delivered.
#[derive(Default)]
struct Delivered {
    consumer: u64,
    stream: u64,
}

impl Delivered {
    /// Whether the server says nothing is left to deliver: the consumer has nothing
    /// pending past what arrived, or the stream holds nothing past it. The second holds
    /// after the ordered consumer recreated itself under another name.
    async fn all(&self, store: &kv::Store, consumer: &str) -> bool {
        if let Ok(info) = store.stream.consumer_info(consumer).await
            && info.num_pending == 0
            && info.delivered.consumer_sequence == self.consumer
        {
            return true;
        }
        store
            .stream
            .get_info()
            .await
            .is_ok_and(|info| info.state.last_sequence <= self.stream)
    }
}

/// Whether a message in a bucket's stream is the marker of a deleted or purged key.
fn is_removal(headers: Option<&async_nats::HeaderMap>) -> bool {
    let Some(headers) = headers else {
        return false;
    };
    match headers.get("KV-Operation").map(|op| op.as_str()) {
        Some(op) => op
            .parse::<kv::Operation>()
            .is_ok_and(|op| op != kv::Operation::Put),
        // A marker the server wrote itself when it removed the key (an age limit, a purge).
        None => headers.get("Nats-Marker-Reason").is_some(),
    }
}

/// Whether deleting a consumer failed only because it is gone already.
fn is_consumer_not_found(kind: ConsumerErrorKind) -> bool {
    matches!(kind, ConsumerErrorKind::JetStream(e) if e.error_code() == ErrorCode::CONSUMER_NOT_FOUND)
}

/// An id as a NATS key.
fn key<A: Aggregate>(id: &A::Id) -> DomainResult<String> {
    let key = id.to_string();
    let valid = !key.is_empty()
        && !key.starts_with('.')
        && !key.ends_with('.')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '/' | '_' | '=' | '.'));
    if valid {
        Ok(key)
    } else {
        Err(DomainError::internal(format!(
            "the {} id `{key}` cannot be a NATS key: use letters, digits and `-/_=.`",
            A::KIND
        )))
    }
}

impl<A: Aggregate> NatsKv<A> {
    /// Why a compare-and-swap on `key`, read at `read_at`, was refused: removed since, or
    /// written by someone else. Read once more, on the failure path only, to say which.
    async fn lost_race(&self, key: &str, read_at: Version) -> DomainError {
        match self.read(key).await {
            Ok(None) => DomainError::not_found(),
            Ok(Some((_, stored))) => stale_write::<A>(key, read_at, Version::new(stored.version)),
            // Still a lost race, whatever the second read ran into.
            Err(_) => DomainError::conflict(format!(
                "{} {key} was changed by someone else since it was read at version {read_at}",
                A::KIND
            )),
        }
    }
}

fn stale_write<A: Aggregate>(key: &str, read_at: Version, now: Version) -> DomainError {
    DomainError::conflict(format!(
        "{} {key} was changed by someone else since it was read \
         (read at version {read_at}, now at {now})",
        A::KIND
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_reconnect_is_a_connect_after_a_disconnect() {
        use async_nats::Event;
        let count = Arc::new(watch::Sender::new(0));
        let callback = reconnect_counter(count.clone());
        for event in [
            Event::Connected,
            Event::Connected,
            Event::Disconnected,
            Event::Disconnected,
            Event::Connected,
            Event::Draining,
            Event::Disconnected,
            Event::Connected,
        ] {
            callback(event).await;
        }
        assert_eq!(*count.borrow(), 2);
    }

    #[derive(Serialize, Deserialize)]
    struct Note {
        id: String,
    }

    impl Aggregate for Note {
        type Id = String;
        const KIND: &'static str = "note";
        fn id(&self) -> String {
            self.id.clone()
        }
    }

    #[test]
    fn ids_become_keys_only_when_nats_accepts_them() {
        for good in ["1", "4b0c3f6e-7a1d-4d6f-9f2e-1c2b3a4d5e6f", "a/b_c=d.e"] {
            assert_eq!(key::<Note>(&good.to_string()).unwrap(), good);
        }
        for bad in ["", ".a", "a.", "with space", "ümlaut", "a*b", "a>b"] {
            assert!(key::<Note>(&bad.to_string()).is_err(), "{bad:?}");
        }
    }

    #[test]
    #[should_panic(expected = "not a valid NATS bucket name")]
    fn a_bucket_name_nats_would_refuse_is_caught_at_wiring() {
        let _ = Nats::new(
            NatsConnectionConfig::new("nats://localhost:4222"),
            "my notes",
        )
        .kv::<Note>();
    }
}
