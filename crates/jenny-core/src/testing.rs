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

        let found = Store::<Scope>::find(scopes, &id("acme.sales"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*found, sales);
        assert_eq!(found.version(), Version::FIRST);
        let mut all = scopes.all_scopes().await.unwrap();
        all.sort_by(|a, b| a.id().cmp(b.id()));
        assert_eq!(all, [acme, sales.clone()]);
        assert_eq!(scopes.all_memberships().await.unwrap().len(), 2);
        let children: Vec<_> = scopes.children(&id("acme")).await.unwrap();
        assert_eq!(children, [sales]);
        assert!(scopes.children(&id("acme.sales")).await.unwrap().is_empty());
        let mut members = scopes.members(&id("acme.sales")).await.unwrap();
        members.sort();
        assert_eq!(
            members,
            [
                Member::user("auth0|42 ü"),
                Member::system("my-notes", "tasks")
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
