//! Test doubles for the ports jenny ships.
//!
//! Owning a port is what makes a double this small: implement the trait, record what
//! arrives. These are the ones every service would otherwise write for itself. For
//! storage, [`Memory`](crate::memory::Memory) is already the double, and
//! [`MemoryBlobs`](crate::memory::MemoryBlobs) for files.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::port::outbound::{EventEnvelope, EventPublisher, PublishError};

/// An [`EventPublisher`] that keeps every envelope it is given.
///
/// ```
/// use std::sync::Arc;
/// use jenny_core::port::{Context, Events};
/// use jenny_core::testing::RecordedEvents;
/// # #[derive(serde::Serialize)] struct NoteCreated;
/// # impl jenny_core::domain::DomainEvent for NoteCreated { fn name(&self) -> &str { "note.created" } }
///
/// # #[tokio::main(flavor = "current_thread")] async fn main() {
/// let recorded = Arc::new(RecordedEvents::default());
/// let events = Events::new(recorded.clone());   // what the use case under test gets
///
/// events.publish(&NoteCreated, &Context::new()).await;
/// assert_eq!(recorded.names(), ["note.created"]);
/// # }
/// ```
#[derive(Debug, Default)]
pub struct RecordedEvents(Mutex<Vec<EventEnvelope>>);

impl RecordedEvents {
    /// The name of every event published so far, in order.
    pub fn names(&self) -> Vec<String> {
        self.lock().iter().map(|e| e.name().to_string()).collect()
    }

    /// Every envelope published so far, in order.
    pub fn envelopes(&self) -> Vec<EventEnvelope> {
        self.lock().clone()
    }

    /// The payload of every event with this name, decoded as JSON.
    pub fn payloads(&self, name: &str) -> Vec<serde_json::Value> {
        self.lock()
            .iter()
            .filter(|e| e.name() == name)
            .map(|e| serde_json::from_slice(e.payload()).unwrap_or(serde_json::Value::Null))
            .collect()
    }

    /// Every envelope published so far, which are forgotten: what is published from
    /// now on is all the next look sees.
    pub fn take(&self) -> Vec<EventEnvelope> {
        std::mem::take(&mut *self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<EventEnvelope>> {
        // A test that panicked mid-publish has failed already; keep reporting.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl EventPublisher for RecordedEvents {
    async fn publish(&self, event: EventEnvelope) -> Result<(), PublishError> {
        self.lock().push(event);
        Ok(())
    }
}

/// A [`MetricsRecorder`](crate::metrics::MetricsRecorder) that keeps every measurement,
/// for tests that check what an adapter records and with which attributes.
///
/// The recorder is process-wide and the first one installed wins, so a test binary
/// shares one [`Recording`](metrics::Recording): [`recording`](metrics::recording) installs it on first
/// call. Tests running beside each other record into it at the same time, so check
/// attribute *keys*, or filter on a value only your test uses.
///
/// ```
/// use jenny_core::{metrics, testing};
///
/// let recording = testing::metrics::recording();
/// let placed = metrics::counter("orders.placed", "{order}").build();
/// placed.add(1, &[("channel", "web")]);
///
/// let points = recording.points("orders.placed");
/// assert_eq!(points[0].keys(), ["channel"]);
/// ```
pub mod metrics {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::metrics::{
        Attribute, Descriptor, Instrument, Kind, MetricsRecorder, Scope, Value,
        install_metrics_recorder,
    };

    /// One recorded measurement.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Point {
        pub name: String,
        pub scope: Scope,
        pub kind: Kind,
        pub unit: String,
        pub value: Value,
        pub attributes: BTreeMap<&'static str, String>,
    }

    impl Point {
        /// The attribute keys, sorted.
        pub fn keys(&self) -> Vec<&'static str> {
            self.attributes.keys().copied().collect()
        }

        /// The value of attribute `key`.
        pub fn attribute(&self, key: &str) -> Option<&str> {
            self.attributes.get(key).map(String::as_str)
        }
    }

    /// Every measurement recorded in this process since [`recording`] was first called.
    #[derive(Debug, Default)]
    pub struct Recording(Mutex<Vec<Point>>);

    impl Recording {
        /// Every point of the metric `name`, in the order recorded.
        pub fn points(&self, name: &str) -> Vec<Point> {
            self.lock()
                .iter()
                .filter(|point| point.name == name)
                .cloned()
                .collect()
        }

        /// Every point recorded so far.
        pub fn all(&self) -> Vec<Point> {
            self.lock().clone()
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Point>> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    struct Recorder(Arc<Recording>);

    struct Recorded {
        descriptor: Descriptor,
        into: Arc<Recording>,
    }

    impl MetricsRecorder for Recorder {
        fn instrument(&self, descriptor: &Descriptor) -> Arc<dyn Instrument> {
            Arc::new(Recorded {
                descriptor: descriptor.clone(),
                into: self.0.clone(),
            })
        }
    }

    impl Instrument for Recorded {
        fn record(&self, value: Value, attributes: &[Attribute]) {
            self.into.lock().push(Point {
                name: self.descriptor.name.to_string(),
                scope: self.descriptor.scope,
                kind: self.descriptor.kind,
                unit: self.descriptor.unit.to_string(),
                value,
                attributes: attributes
                    .iter()
                    .map(|(key, value)| (*key, value.to_string()))
                    .collect(),
            });
        }
    }

    static RECORDING: OnceLock<Arc<Recording>> = OnceLock::new();

    /// Install the recording recorder, once per process, and return what it recorded.
    ///
    /// Panics when another recorder was installed first: its measurements would never
    /// reach the recording.
    pub fn recording() -> &'static Recording {
        RECORDING.get_or_init(|| {
            let recording = Arc::new(Recording::default());
            assert!(
                install_metrics_recorder(Recorder(recording.clone())),
                "another metrics recorder was installed before the test recording"
            );
            recording
        })
    }
}

/// The contract every [`Lease`](crate::port::Lease) keeps, as one function each adapter's
/// tests call against its backend. Not API: it panics on the first broken rule.
#[doc(hidden)]
pub mod lease {
    use std::time::Duration;

    use crate::port::Lease;

    /// Check `lease` with leases of `ttl`, waiting `ttl + settle` for one to expire.
    /// Every key starts with `prefix`, so runs against a shared backend do not meet.
    ///
    /// `settle` covers the backend's expiry granularity; with `tokio::time::pause` and
    /// [`MemoryLease`](crate::memory::MemoryLease), zero will do.
    pub async fn conformance(lease: &dyn Lease, ttl: Duration, settle: Duration, prefix: &str) {
        let a = format!("{prefix}/a");
        let b = format!("{prefix}/b");
        let c = format!("{prefix}/c weird key: *>.");

        // Acquire, and contention, from someone else and from the holder itself.
        let held_a = lease
            .acquire(&a, "one", ttl)
            .await
            .unwrap()
            .expect("a free key is acquired");
        assert_eq!(held_a.key(), a);
        assert_eq!(held_a.holder(), "one");
        assert!(lease.acquire(&a, "two", ttl).await.unwrap().is_none());
        assert!(
            lease.acquire(&a, "one", ttl).await.unwrap().is_none(),
            "a held key is refused to its own holder too"
        );

        // Tokens increase across keys, and stay put across a renewal.
        let held_b = lease.acquire(&b, "one", ttl).await.unwrap().unwrap();
        assert!(
            held_b.token() > held_a.token(),
            "tokens increase across keys"
        );
        let token_a = held_a.token();
        assert!(
            lease.renew(&held_a, ttl).await.unwrap(),
            "a held lease renews"
        );
        assert_eq!(held_a.token(), token_a);

        // Release frees the key at once, for a larger token.
        let token_b = held_b.token();
        lease.release(held_b).await.unwrap();
        let again_b = lease
            .acquire(&b, "two", ttl)
            .await
            .unwrap()
            .expect("a released key is free");
        assert!(again_b.token() > token_b);

        // Any key the backend is given works, whatever characters it has.
        let held_c = lease
            .acquire(&c, "one", ttl)
            .await
            .unwrap()
            .expect("keys are free strings");

        // Expiry: a takeover with a larger token, and the old holder told it lost.
        tokio::time::sleep(ttl + settle).await;
        let taken = lease
            .acquire(&a, "two", ttl)
            .await
            .unwrap()
            .expect("an expired lease can be taken over");
        assert!(taken.token() > again_b.token());
        assert!(
            !lease.renew(&held_a, ttl).await.unwrap(),
            "a lease taken over does not renew"
        );
        assert!(
            !lease.renew(&held_c, ttl).await.unwrap(),
            "an expired lease does not renew, even untaken"
        );

        // Releasing a lost lease leaves the new holder alone.
        lease.release(held_a).await.unwrap();
        assert!(
            lease.acquire(&a, "three", ttl).await.unwrap().is_none(),
            "the new holder still holds it"
        );
        assert!(lease.renew(&taken, ttl).await.unwrap());

        // Leave nothing behind.
        lease.release(taken).await.unwrap();
        lease.release(again_b).await.unwrap();
        lease.release(held_c).await.unwrap();
    }
}

/// What every [`Scopes`](crate::port::Scopes) implementation must do, as one function
/// each backend's tests call. Not API: it panics on the first broken rule.
#[doc(hidden)]
pub mod scopes {
    use crate::domain::DomainError;
    use crate::domain::scope::{Member, Membership, Scope, ScopeId};
    use crate::port::{Loaded, Scopes, Store, Version};

    /// Write and read back scopes and memberships through `scopes`, which must start
    /// empty, and remove them again.
    pub async fn round_trip(scopes: &dyn Scopes) {
        let id = |id: &str| ScopeId::new(id).unwrap();
        assert!(scopes.all_scopes().await.unwrap().is_empty());
        assert!(scopes.all_memberships().await.unwrap().is_empty());

        let acme = Scope::new(id("acme")).with_name("ACME");
        Store::<Scope>::insert(scopes, acme.clone()).await.unwrap();
        let sales = Scope::new(id("acme.sales"))
            .with_parent(id("acme"))
            .with_open_grants(true);
        Store::<Scope>::insert(scopes, sales.clone()).await.unwrap();
        let twice = Store::<Scope>::insert(scopes, acme.clone()).await;
        assert!(
            matches!(twice, Err(DomainError::Conflict { .. })),
            "{twice:?}"
        );

        // Any principal id, a system principal's and one no store could key on as it is.
        let mut user = Membership::new(Member::user("auth0|42 ü"));
        user.join(id("acme"));
        user.join(id("acme.sales"));
        Store::<Membership>::insert(scopes, user.clone())
            .await
            .unwrap();
        let mut system = Membership::new(Member::system("my-notes", "tasks"));
        system.join(id("acme.sales"));
        Store::<Membership>::insert(scopes, system.clone())
            .await
            .unwrap();
        // A user whose id is the system principal's is someone else.
        assert!(
            Store::<Membership>::find(scopes, &Member::user("my-notes/tasks"))
                .await
                .unwrap()
                .is_none()
        );
        // So is a client certificate with the user's id: a membership of its own
        // (`certificate=<hex>`), beside the user's (ADR-023).
        assert!(
            Store::<Membership>::find(scopes, &Member::certificate("auth0|42 ü"))
                .await
                .unwrap()
                .is_none()
        );
        let mut certificate = Membership::new(Member::certificate("auth0|42 ü"));
        certificate.join(id("acme.sales"));
        Store::<Membership>::insert(scopes, certificate.clone())
            .await
            .unwrap();
        let found = Store::<Membership>::find(scopes, &Member::certificate("auth0|42 ü"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*found, certificate);
        let found = Store::<Membership>::find(scopes, &Member::user("auth0|42 ü"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*found, user, "the user's membership is untouched");

        let found = Store::<Scope>::find(scopes, &id("acme.sales"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*found, sales);
        assert_eq!(found.version(), Version::FIRST);
        let mut all = scopes.all_scopes().await.unwrap();
        all.sort_by(|a, b| a.id().cmp(b.id()));
        assert_eq!(all, [acme, sales.clone()]);
        assert_eq!(scopes.all_memberships().await.unwrap().len(), 3);
        let children: Vec<_> = scopes.children(&id("acme")).await.unwrap();
        assert_eq!(children, [sales]);
        assert!(scopes.children(&id("acme.sales")).await.unwrap().is_empty());
        let mut members = scopes.members(&id("acme.sales")).await.unwrap();
        members.sort();
        assert_eq!(
            members,
            [
                Member::user("auth0|42 ü"),
                Member::system("my-notes", "tasks"),
                Member::certificate("auth0|42 ü"),
            ]
        );
        assert_eq!(
            scopes.members(&id("acme")).await.unwrap(),
            [Member::user("auth0|42 ü")]
        );

        // Versioned: saved at the version read, stale at an older one.
        let mut left = user.clone();
        left.leave(&id("acme"));
        let saved = Store::<Membership>::save(
            scopes,
            Loaded::written(left.clone(), Version::FIRST).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(saved.version().get(), 2);
        let lost =
            Store::<Membership>::save(scopes, Loaded::written(left, Version::FIRST).unwrap()).await;
        assert!(lost.is_err(), "a save at an old version is refused");
        assert!(scopes.members(&id("acme")).await.unwrap().is_empty());

        for member in [
            Member::user("auth0|42 ü"),
            Member::system("my-notes", "tasks"),
            Member::certificate("auth0|42 ü"),
        ] {
            Store::<Membership>::remove(scopes, &member, None)
                .await
                .unwrap();
        }
        for scope in ["acme.sales", "acme"] {
            Store::<Scope>::remove(scopes, &id(scope), None)
                .await
                .unwrap();
        }
        assert!(scopes.all_scopes().await.unwrap().is_empty());
        assert!(scopes.all_memberships().await.unwrap().is_empty());
    }
}

/// A backend's round trip for [`PolicyLinks`](crate::port::PolicyLinks): run it against
/// a `StorePolicyLinks` over each store (ADR-025).
pub mod policy_links {
    use crate::domain::DomainError;
    use crate::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
    use crate::domain::scope::{Member, ScopeId};
    use crate::port::{Loaded, PolicyLinks, Store, Version};

    /// Write and read back links through `links`, which must start empty, and remove
    /// them again.
    pub async fn round_trip(links: &dyn PolicyLinks) {
        let id = |id: &str| ScopeId::new(id).unwrap();
        assert!(links.all_links().await.unwrap().is_empty());

        // To a user no store could key on as it is, to a system principal, to a scope,
        // and without `?principal`.
        let to_user = PolicyLink::new(
            PolicyLinkId::new("link-user").unwrap(),
            "scope-reader",
            id("acme"),
            id("acme.sales"),
            Some(Grantee::user("auth0|42 ü")),
            Member::user("delegate"),
        )
        .unwrap();
        let to_system = PolicyLink::new(
            PolicyLinkId::new("link-system").unwrap(),
            "scope-reader",
            id("acme"),
            id("acme"),
            Some(Grantee::Member(Member::system("my-notes", "tasks"))),
            Member::user("delegate"),
        )
        .unwrap();
        let to_scope = PolicyLink::new(
            PolicyLinkId::generate(),
            "scope-reader",
            id("partners"),
            id("partners"),
            Some(Grantee::Scope(id("acme.sales"))),
            Member::system("my-notes", "tasks"),
        )
        .unwrap();
        let open = PolicyLink::new(
            PolicyLinkId::new("link-open").unwrap(),
            "public-reader",
            id("partners"),
            id("partners"),
            None,
            Member::user("delegate"),
        )
        .unwrap();
        for link in [&to_user, &to_system, &to_scope, &open] {
            links.insert(link.clone()).await.unwrap();
        }
        let twice = links.insert(to_user.clone()).await;
        assert!(
            matches!(twice, Err(DomainError::Conflict { .. })),
            "{twice:?}"
        );

        let found = links.find(to_scope.id()).await.unwrap().unwrap();
        assert_eq!(*found, to_scope);
        assert_eq!(found.version(), Version::FIRST);
        let sorted = |mut all: Vec<PolicyLink>| {
            all.sort_by(|a, b| a.id().cmp(b.id()));
            all.into_iter()
                .map(|l| l.id().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(links.all_links().await.unwrap().len(), 4);
        assert_eq!(
            sorted(links.links_of(&id("acme")).await.unwrap()),
            ["link-system", "link-user"]
        );
        assert_eq!(
            sorted(links.links_naming_scope(&id("acme.sales")).await.unwrap()),
            sorted(vec![to_user.clone(), to_scope.clone()])
        );
        assert_eq!(
            sorted(
                links
                    .links_naming_member(&Member::user("auth0|42 ü"))
                    .await
                    .unwrap()
            ),
            ["link-user"]
        );
        assert!(
            links
                .links_naming_member(&Member::user("my-notes/tasks"))
                .await
                .unwrap()
                .is_empty(),
            "a user whose id is the system principal's is someone else"
        );

        // Versioned: saved at the version read, stale at an older one.
        let saved = links
            .save(Loaded::written(open.clone(), Version::FIRST).unwrap())
            .await
            .unwrap();
        assert_eq!(saved.version().get(), 2);
        let lost = links
            .save(Loaded::written(open.clone(), Version::FIRST).unwrap())
            .await;
        assert!(lost.is_err(), "a save at an old version is refused");

        for link in [&to_user, &to_system, &to_scope, &open] {
            Store::<PolicyLink>::remove(links, link.id(), None)
                .await
                .unwrap();
        }
        assert!(links.all_links().await.unwrap().is_empty());
    }
}

/// The contract every [`EventFeed`](crate::port::EventFeed) keeps, as one function each
/// implementation's tests call (ADR-022). Not API: it panics on the first broken rule.
#[doc(hidden)]
pub mod feed {
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::StreamExt;

    use crate::domain::ScopeId;
    use crate::port::outbound::{EventEnvelope, EventPublisher};
    use crate::port::{
        Context, EventFeed, Feed, FeedFilter, FeedItem, FeedRequest, ScopeTree, ScopesStale,
    };

    /// How long an item that should arrive may take.
    const WAIT: Duration = Duration::from_secs(5);

    /// A [`ScopeTree`] for tests: parents set by hand, and a switch that makes it stale.
    #[derive(Default)]
    pub struct TestScopes {
        parents: Mutex<HashMap<ScopeId, Vec<ScopeId>>>,
        stale: AtomicBool,
    }

    impl TestScopes {
        /// `child` sits directly in `parent`.
        pub fn nest(&self, child: &str, parent: &str) {
            self.parents
                .lock()
                .unwrap()
                .entry(scope(child))
                .or_default()
                .push(scope(parent));
        }

        pub fn set_stale(&self, stale: bool) {
            self.stale.store(stale, Ordering::SeqCst);
        }
    }

    impl ScopeTree for TestScopes {
        fn ancestors(&self, start: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
            if self.stale.load(Ordering::SeqCst) {
                return Err(ScopesStale::new("the test made it stale"));
            }
            let parents = self.parents.lock().unwrap();
            let mut seen = vec![start.clone()];
            let mut index = 0;
            while let Some(next) = seen.get(index).cloned() {
                for parent in parents.get(&next).into_iter().flatten() {
                    if !seen.contains(parent) {
                        seen.push(parent.clone());
                    }
                }
                index += 1;
            }
            Ok(seen)
        }
    }

    /// A feed under test: the port, where its events are published, and how many
    /// subscribers it holds.
    pub struct UnderTest {
        feed: Arc<dyn EventFeed>,
        publisher: Arc<dyn EventPublisher>,
        subscribers: Box<dyn Fn() -> usize + Send + Sync>,
    }

    impl UnderTest {
        pub fn new(
            feed: impl EventFeed,
            publisher: impl EventPublisher,
            subscribers: impl Fn() -> usize + Send + Sync + 'static,
        ) -> Self {
            Self {
                feed: Arc::new(feed),
                publisher: Arc::new(publisher),
                subscribers: Box::new(subscribers),
            }
        }

        async fn subscribe(&self, events: &[&str], filter: FeedFilter) -> Feed {
            self.feed
                .subscribe(
                    FeedRequest::new(events.iter().copied(), filter).unwrap(),
                    &Context::new(),
                )
                .await
                .expect("a feed")
        }

        async fn publish(&self, name: &str, n: u32, resource: Option<&str>, scopes: &[&str]) {
            self.publisher
                .publish(
                    EventEnvelope::json(name, &serde_json::json!({ "n": n }))
                        .unwrap()
                        .with_resource(resource.map(str::to_string))
                        .with_scopes(scopes.iter().map(|id| scope(id))),
                )
                .await
                .expect("published");
        }

        /// Wait until the feed holds `n` subscribers.
        async fn settles_at(&self, n: usize) {
            let deadline = tokio::time::Instant::now() + WAIT;
            while (self.subscribers)() != n {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "expected {n} subscribers, there are {}",
                    (self.subscribers)()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    fn scope(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    /// The next item, which must be the event `name` numbered `n`.
    async fn gets(feed: &mut Feed, name: &str, n: u32) {
        match tokio::time::timeout(WAIT, feed.next()).await {
            Ok(Some(FeedItem::Event {
                name: got, payload, ..
            })) => {
                assert_eq!(
                    (got.as_str(), &payload),
                    (name, &serde_json::json!({ "n": n })),
                    "the next event"
                );
            }
            other => panic!("expected {name} #{n}, got {other:?}"),
        }
    }

    /// The next item is `last`, and nothing comes after it.
    async fn ends_with(feed: &mut Feed, last: FeedItem) {
        match tokio::time::timeout(WAIT, feed.next()).await {
            Ok(Some(item)) => assert_eq!(item, last),
            other => panic!("expected {last:?}, got {other:?}"),
        }
        assert_eq!(
            tokio::time::timeout(WAIT, feed.next()).await.ok(),
            Some(None),
            "{last:?} is the last item"
        );
    }

    /// Check the feeds `make` builds over a [`ScopeTree`], each with queues of
    /// `capacity` items (at least 2).
    pub async fn conformance<F, Fut>(capacity: usize, make: F)
    where
        F: Fn(Arc<dyn ScopeTree>) -> Fut,
        Fut: Future<Output = UnderTest>,
    {
        assert!(capacity >= 2);
        let tree = Arc::new(TestScopes::default());
        tree.nest("acme.eu", "acme");
        tree.nest("acme.eu.berlin", "acme.eu");

        kinds_and_what_an_event_carries(&make(tree.clone()).await).await;
        resources(&make(tree.clone()).await).await;
        scopes(&make(tree.clone()).await).await;
        lagging(&make(tree.clone()).await, capacity).await;
        dropping(&make(tree.clone()).await).await;

        let stale = Arc::new(TestScopes::default());
        stale.nest("acme.eu", "acme");
        stale_scopes(&make(stale.clone()).await, &stale).await;
    }

    async fn kinds_and_what_an_event_carries(under: &UnderTest) {
        let mut notes = under
            .subscribe(
                &["feed.note.created", "feed.note.updated"],
                FeedFilter::Unfiltered,
            )
            .await;
        let mut tasks = under
            .subscribe(&["feed.task.done"], FeedFilter::Unfiltered)
            .await;

        let envelope = EventEnvelope::json("feed.note.created", &serde_json::json!({ "n": 1 }))
            .unwrap()
            .with_resource(Some("n-1".into()))
            .with_scopes([scope("acme"), scope("globex")]);
        let (id, at) = (envelope.id(), envelope.timestamp());
        under.publisher.publish(envelope).await.unwrap();
        match tokio::time::timeout(WAIT, notes.next()).await {
            Ok(Some(FeedItem::Event {
                id: got,
                name,
                resource,
                scopes,
                occurred_at,
                payload,
            })) => {
                assert_eq!(got, id);
                assert_eq!(name, "feed.note.created");
                assert_eq!(resource.as_deref(), Some("n-1"));
                assert_eq!(scopes, [scope("acme"), scope("globex")]);
                // Over a bus, the timestamp travels as RFC 3339.
                assert_eq!(occurred_at.timestamp_micros(), at.timestamp_micros());
                assert_eq!(payload, serde_json::json!({ "n": 1 }));
            }
            other => panic!("expected the event, got {other:?}"),
        }

        under.publish("feed.task.done", 2, None, &[]).await;
        under.publish("feed.note.updated", 3, None, &[]).await;
        gets(&mut tasks, "feed.task.done", 2).await;
        gets(&mut notes, "feed.note.updated", 3).await;
        under.publish("feed.task.done", 4, None, &[]).await;
        gets(&mut tasks, "feed.task.done", 4).await;
        // Unfiltered is every tenant's, and events about nothing.
        under
            .publish("feed.note.updated", 5, Some("n-2"), &["globex"])
            .await;
        gets(&mut notes, "feed.note.updated", 5).await;
    }

    async fn resources(under: &UnderTest) {
        let mut one = under
            .subscribe(&["feed.note.updated"], FeedFilter::Resource("n-1".into()))
            .await;
        under
            .publish("feed.note.updated", 1, Some("n-2"), &["acme"])
            .await;
        under.publish("feed.note.updated", 2, None, &["acme"]).await;
        under
            .publish("feed.note.updated", 3, Some("n-1"), &[])
            .await;
        gets(&mut one, "feed.note.updated", 3).await;
    }

    async fn scopes(under: &UnderTest) {
        let name = ["feed.note.updated"];
        let mut acme = under
            .subscribe(&name, FeedFilter::Scope(scope("acme")))
            .await;
        let mut eu = under
            .subscribe(&name, FeedFilter::Scope(scope("acme.eu")))
            .await;
        let mut globex = under
            .subscribe(&name, FeedFilter::Scope(scope("globex")))
            .await;

        // Exact: the scope itself, and not the one below.
        under
            .publish("feed.note.updated", 1, Some("n"), &["acme"])
            .await;
        gets(&mut acme, "feed.note.updated", 1).await;
        // Below, two levels down: both above it, never a sibling tenant.
        under
            .publish("feed.note.updated", 2, Some("n"), &["acme.eu.berlin"])
            .await;
        gets(&mut acme, "feed.note.updated", 2).await;
        gets(&mut eu, "feed.note.updated", 2).await;
        // Without scopes: nobody scope-filtered.
        under.publish("feed.note.updated", 3, Some("n"), &[]).await;
        // In two scopes on one path: once.
        under
            .publish("feed.note.updated", 4, Some("n"), &["acme", "acme.eu"])
            .await;
        gets(&mut acme, "feed.note.updated", 4).await;
        gets(&mut eu, "feed.note.updated", 4).await;
        // In two tenants: each sees it.
        under
            .publish("feed.note.updated", 5, None, &["globex", "acme.eu"])
            .await;
        gets(&mut acme, "feed.note.updated", 5).await;
        gets(&mut eu, "feed.note.updated", 5).await;
        gets(&mut globex, "feed.note.updated", 5).await;
    }

    async fn lagging(under: &UnderTest, capacity: usize) {
        let name = ["feed.note.updated"];
        let mut slow = under.subscribe(&name, FeedFilter::Unfiltered).await;
        let mut fast = under.subscribe(&name, FeedFilter::Unfiltered).await;
        let total = capacity as u32 + 1;
        for n in 1..=total {
            under.publish("feed.note.updated", n, None, &[]).await;
            gets(&mut fast, "feed.note.updated", n).await;
        }
        // The fast one keeps receiving; the slow one is gone.
        under.settles_at(1).await;
        under.publish("feed.note.updated", 100, None, &[]).await;
        gets(&mut fast, "feed.note.updated", 100).await;
        // What the slow one's queue held, then why it ended.
        for n in 1..total {
            gets(&mut slow, "feed.note.updated", n).await;
        }
        ends_with(&mut slow, FeedItem::Lagged).await;
    }

    async fn dropping(under: &UnderTest) {
        let base = (under.subscribers)();
        let first = under
            .subscribe(&["feed.a.b", "feed.c.d"], FeedFilter::Scope(scope("acme")))
            .await;
        let second = under
            .subscribe(&["feed.a.b"], FeedFilter::Resource("r".into()))
            .await;
        under.settles_at(base + 2).await;
        drop(first);
        under.settles_at(base + 1).await;
        drop(second);
        under.settles_at(base).await;
        // Publishing to nobody is fine.
        under.publish("feed.a.b", 1, Some("r"), &["acme"]).await;
    }

    async fn stale_scopes(under: &UnderTest, tree: &TestScopes) {
        let name = ["feed.note.updated"];
        let mut scoped = under
            .subscribe(&name, FeedFilter::Scope(scope("acme")))
            .await;
        let mut resource = under
            .subscribe(&name, FeedFilter::Resource("n-1".into()))
            .await;
        let mut all = under.subscribe(&name, FeedFilter::Unfiltered).await;

        tree.set_stale(true);
        under
            .publish("feed.note.updated", 1, Some("n-1"), &["acme.eu"])
            .await;
        ends_with(&mut scoped, FeedItem::ScopesStale).await;
        gets(&mut resource, "feed.note.updated", 1).await;
        gets(&mut all, "feed.note.updated", 1).await;
        under.settles_at(2).await;

        // While stale, a new scope-filtered feed gets nothing else.
        let mut late = under
            .subscribe(&name, FeedFilter::Scope(scope("acme")))
            .await;
        ends_with(&mut late, FeedItem::ScopesStale).await;

        tree.set_stale(false);
        let mut fresh = under
            .subscribe(&name, FeedFilter::Scope(scope("acme")))
            .await;
        under
            .publish("feed.note.updated", 2, Some("n-1"), &["acme.eu"])
            .await;
        gets(&mut fresh, "feed.note.updated", 2).await;
        gets(&mut resource, "feed.note.updated", 2).await;
    }
}
