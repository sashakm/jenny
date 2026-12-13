//! `NatsKv` against a real NATS with JetStream: the whole `Store` contract, versions
//! that count writes whatever revision the bucket assigns, and listings.
//!
//! Needs `JENNY_TEST_NATS_URL`. `just test-nats` starts a disposable server and sets
//! it; CI runs one. Without it the tests say so and pass, except under `CI`, where a
//! missing server is a failure rather than a skip.

use jenny_core::domain::{Aggregate, Criteria, DomainError, DomainResult, Page, ValueKind};
use jenny_core::port::{Context, Events, Loaded, Store, StoreExt, Version};
use jenny_core::testing::RecordedEvents;
use jenny_messaging::NatsConnectionConfig;
use jenny_messaging::kv::{Nats, NatsKv};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Session {
    id: String,
    user: String,
    visits: i64,
    closed: bool,
}

impl Aggregate for Session {
    type Id = String;
    const KIND: &'static str = "session";
    fn id(&self) -> String {
        self.id.clone()
    }
}

#[derive(Debug, Serialize)]
struct SessionClosed {
    id: String,
}

impl jenny_core::domain::DomainEvent for SessionClosed {
    fn name(&self) -> &str {
        "session.closed"
    }
}

impl Session {
    fn new(id: &str, user: &str, visits: i64) -> Self {
        Self {
            id: id.into(),
            user: user.into(),
            visits,
            closed: false,
        }
    }

    fn close(&mut self) -> DomainResult<SessionClosed> {
        if self.closed {
            return Err(DomainError::conflict("already closed"));
        }
        self.closed = true;
        Ok(SessionClosed {
            id: self.id.clone(),
        })
    }
}

fn nats_url() -> Option<String> {
    match std::env::var("JENNY_TEST_NATS_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!(
                "JENNY_TEST_NATS_URL must be set in CI; these tests would otherwise pass without running"
            )
        }
        Err(_) => {
            eprintln!("skipping: JENNY_TEST_NATS_URL is not set (try `just test-nats`)");
            None
        }
    }
}

/// A store in a bucket of its own, deleted afterwards.
struct Fixture {
    url: String,
    bucket: String,
    sessions: NatsKv<Session>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let url = nats_url()?;
        let prefix = format!("kvtest-{}", uuid::Uuid::new_v4().simple());
        let nats = Nats::new(NatsConnectionConfig::new(url.clone()), prefix.clone());
        let sessions = nats.kv::<Session>().queryable([
            ("user", ValueKind::Text),
            ("visits", ValueKind::Integer),
            ("closed", ValueKind::Bool),
        ]);
        nats.prepare().await.unwrap();
        assert!(
            jenny_core::port::outbound::HealthCheck::check(&nats.health_check())
                .await
                .is_ok()
        );
        Some(Self {
            url,
            bucket: format!("{prefix}-session"),
            sessions,
        })
    }

    async fn delete_bucket(self) {
        let client = async_nats::connect(&self.url).await.unwrap();
        async_nats::jetstream::new(client)
            .delete_key_value(&self.bucket)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_aggregate_round_trips_with_versions_that_count_writes() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let inserted = kv
        .sessions
        .insert(Session::new("s1", "ada", 1))
        .await
        .unwrap();
    assert_eq!(inserted.version(), Version::FIRST);
    // Another key's write moves the bucket's revision on, not this key's version.
    kv.sessions
        .insert(Session::new("s2", "grace", 1))
        .await
        .unwrap();

    let found = kv.sessions.load(&"s1".to_string()).await.unwrap();
    assert_eq!(*found, Session::new("s1", "ada", 1));
    assert_eq!(found.version(), Version::FIRST);

    let changed = kv
        .sessions
        .change(&"s1".to_string(), |s| {
            s.visits += 1;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(changed.aggregate.version().get(), 2);
    assert_eq!(changed.changes.paths().collect::<Vec<_>>(), ["/visits"]);

    assert!(matches!(
        kv.sessions
            .insert(Session::new("s1", "again", 1))
            .await
            .unwrap_err(),
        DomainError::Conflict { .. }
    ));
    assert!(
        kv.sessions
            .find(&"missing".to_string())
            .await
            .unwrap()
            .is_none()
    );
    kv.delete_bucket().await;
}

#[tokio::test]
async fn stale_writes_are_refused_and_concurrent_ones_cannot_both_win() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let id = "s1".to_string();
    kv.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();

    let stale = kv.sessions.load(&id).await.unwrap();
    kv.sessions.change(&id, Session::close).await.unwrap();
    assert!(matches!(
        kv.sessions.save(stale).await.unwrap_err(),
        DomainError::Conflict { .. }
    ));
    let err = kv
        .sessions
        .change(&id, |s| {
            s.visits = 9;
            Ok(())
        })
        .expecting(Some(Version::FIRST))
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Stale { .. }), "{err}");

    let writers = (0..8).map(|n| {
        let sessions = &kv.sessions;
        let id = id.clone();
        async move {
            let mut session = sessions.load(&id).await?;
            session.visits = n;
            sessions.save(session).await
        }
    });
    let outcomes = futures::future::join_all(writers).await;
    let won = outcomes.iter().filter(|o| o.is_ok()).count();
    assert!(won >= 1, "someone must win");
    assert!(
        outcomes
            .iter()
            .all(|o| o.is_ok() || matches!(o, Err(DomainError::Conflict { .. }))),
        "every loser is told so: {outcomes:?}"
    );
    assert_eq!(
        kv.sessions.load(&id).await.unwrap().version().get(),
        2 + won as u64,
        "one version per successful save, none lost"
    );
    kv.delete_bucket().await;
}

#[tokio::test]
async fn a_save_of_what_the_store_loaded_writes_at_the_revision_it_was_read_at() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let id = "s1".to_string();
    kv.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();

    // `find` remembers the entry's revision, and a save hands back the new one, so a
    // load-change-save is a read and a compare-and-swap, never a second read.
    let found = kv.sessions.load(&id).await.unwrap();
    let read_at = kv
        .sessions
        .revision(&found)
        .expect("a loaded entry carries its revision");
    let mut session = found;
    session.visits = 1;
    let saved = kv.sessions.save(session).await.unwrap();
    assert_eq!(saved.version().get(), 2);
    let written_at = kv
        .sessions
        .revision(&saved)
        .expect("a saved entry carries its revision");
    assert!(written_at > read_at);
    let mut again = saved;
    again.visits = 2;
    let again = kv.sessions.save(again).await.unwrap();
    assert_eq!(again.version().get(), 3);
    let reloaded = kv.sessions.load(&id).await.unwrap();
    assert_eq!(
        kv.sessions.revision(&reloaded),
        kv.sessions.revision(&again)
    );
    // An insert records the revision it created, too.
    let inserted = kv
        .sessions
        .insert(Session::new("s2", "grace", 0))
        .await
        .unwrap();
    assert!(kv.sessions.revision(&inserted).is_some());

    // Loaded elsewhere, without a revision: read first, and still refused when stale.
    let current = kv.sessions.load(&id).await.unwrap();
    let elsewhere = Loaded::<Session>::decode(current.stored().clone(), current.version()).unwrap();
    assert_eq!(kv.sessions.revision(&elsewhere), None);
    let stale = Loaded::<Session>::decode(current.stored().clone(), Version::FIRST).unwrap();
    assert!(matches!(
        kv.sessions.save(stale).await.unwrap_err(),
        DomainError::Conflict { .. }
    ));
    assert_eq!(
        kv.sessions.save(elsewhere).await.unwrap().version().get(),
        4
    );

    // A save that loses the race says so with the version the winner wrote; one of a
    // key removed since it was read says that.
    let stale = kv.sessions.load(&id).await.unwrap();
    kv.sessions.change(&id, Session::close).await.unwrap();
    let err = kv.sessions.save(stale).await.unwrap_err();
    assert!(
        matches!(&err, DomainError::Conflict { detail } if detail.contains("now at 5")),
        "{err}"
    );
    let removed = kv.sessions.load(&id).await.unwrap();
    kv.sessions.remove(&id, None).await.unwrap();
    assert!(matches!(
        kv.sessions.save(removed).await.unwrap_err(),
        DomainError::NotFound
    ));
    kv.delete_bucket().await;
}

#[tokio::test]
async fn a_revision_read_in_one_bucket_never_writes_in_another() {
    let (Some(a), Some(b)) = (Fixture::new().await, Fixture::new().await) else {
        return;
    };
    let id = "s1".to_string();
    // In `a`, the key's entry is the bucket's second message: revision 2, version 1.
    a.sessions
        .insert(Session::new("other", "grace", 0))
        .await
        .unwrap();
    a.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();
    let from_a = a.sessions.load(&id).await.unwrap();
    assert_eq!(a.sessions.revision(&from_a), Some(2));
    // In `b`, the same key is at revision 2 too, but at version 2.
    b.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();
    b.sessions.change(&id, Session::close).await.unwrap();
    assert_eq!(
        b.sessions.revision(&from_a),
        None,
        "another bucket's revision"
    );

    // Saved into `b`, it is read and version-checked there, and refused as stale
    // rather than written at a revision that happens to match.
    let mut stale = from_a;
    stale.visits = 7;
    assert!(matches!(
        b.sessions.save(stale).await.unwrap_err(),
        DomainError::Conflict { .. }
    ));
    let in_b = b.sessions.load(&id).await.unwrap();
    assert_eq!(
        (in_b.version().get(), in_b.visits, in_b.closed),
        (2, 0, true)
    );
    a.delete_bucket().await;
    b.delete_bucket().await;
}

#[tokio::test]
async fn removal_is_conditional_and_a_removed_key_is_gone() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let id = "s1".to_string();
    kv.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();
    kv.sessions.change(&id, Session::close).await.unwrap();

    assert!(matches!(
        kv.sessions
            .remove(&id, Some(Version::FIRST))
            .await
            .unwrap_err(),
        DomainError::Stale { .. }
    ));
    let removed = kv
        .sessions
        .remove(&id, Some(Version::new(2)))
        .await
        .unwrap();
    assert!(removed.closed);
    assert!(kv.sessions.find(&id).await.unwrap().is_none());
    assert!(matches!(
        kv.sessions.remove(&id, None).await.unwrap_err(),
        DomainError::NotFound
    ));
    // The key can be used again: a removed aggregate leaves nothing behind.
    kv.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();
    kv.delete_bucket().await;
}

#[tokio::test]
async fn listings_filter_sort_and_page_like_the_in_memory_store() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    for (id, user, visits) in [("c", "gamma", 10), ("a", "Alpha", 9), ("b", "beta", 10)] {
        kv.sessions
            .insert(Session::new(id, user, visits))
            .await
            .unwrap();
    }
    let users = |criteria: Criteria| {
        let sessions = &kv.sessions;
        async move {
            sessions
                .list(&criteria)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.user)
                .collect::<Vec<_>>()
        }
    };
    let sorted = |sort: &str| Criteria::new().with_sort(sort.parse().unwrap());
    let filtered = |filter: &str| Criteria::new().with_filter(filter.parse().unwrap());

    // Ties on visits keep key order: b before c.
    assert_eq!(users(sorted("-visits")).await, ["beta", "gamma", "Alpha"]);
    assert_eq!(users(filtered("user:begins:a")).await, ["Alpha"]);
    assert_eq!(users(filtered("visits:gt:9")).await, ["beta", "gamma"]);
    let page = sorted("user").with_page(Page::new(Some(2), Some(2)));
    assert_eq!(users(page).await, ["gamma"]);
    assert!(matches!(
        kv.sessions
            .list(&filtered("visits:gt:banana"))
            .await
            .unwrap_err(),
        DomainError::Invalid { .. }
    ));
    kv.delete_bucket().await;
}

#[tokio::test]
async fn a_removed_entry_is_not_listed() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    for (id, user) in [("a", "ada"), ("b", "bob"), ("c", "cy")] {
        kv.sessions.insert(Session::new(id, user, 0)).await.unwrap();
    }
    kv.sessions.remove(&"b".to_string(), None).await.unwrap();
    let listed: Vec<String> = kv
        .sessions
        .list(&Criteria::new())
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, ["a", "c"]);
    kv.delete_bucket().await;
}

#[tokio::test]
async fn listings_during_writes_list_each_key_once() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    // Enough keys that a pass lasts long enough for writes to land in it.
    let ids: Vec<String> = (0..400).map(|i| format!("k{i:03}")).collect();
    futures::future::try_join_all(
        ids.iter()
            .map(|id| kv.sessions.insert(Session::new(id, "ada", 0))),
    )
    .await
    .unwrap();
    let gone: Vec<String> = (0..20).map(|i| format!("x{i:02}")).collect();
    for id in &gone {
        kv.sessions
            .insert(Session::new(id, "bob", 0))
            .await
            .unwrap();
    }
    // A listing's consumer also delivers what is written while it runs, so a key
    // rewritten after it was delivered comes again, and a removed one comes back as a
    // delete marker: the later message must win.
    let writes = async {
        for (i, id) in ids.iter().cycle().take(1200).enumerate() {
            let loaded = kv.sessions.find(id).await.unwrap().unwrap();
            kv.sessions.save(loaded).await.unwrap();
            if i % 60 == 0 {
                kv.sessions.remove(&gone[i / 60], None).await.unwrap();
            }
        }
    };
    let listings = async {
        let all = Criteria::new().with_page(Page::new(Some(1), Some(1000)));
        for _ in 0..20 {
            let listed: Vec<String> = kv
                .sessions
                .list(&all)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.id)
                .collect();
            let kept: Vec<&String> = listed.iter().filter(|id| id.starts_with('k')).collect();
            assert_eq!(kept, ids.iter().collect::<Vec<_>>());
            let mut removed: Vec<&String> =
                listed.iter().filter(|id| id.starts_with('x')).collect();
            let listed_removed = removed.len();
            removed.dedup();
            assert_eq!(removed.len(), listed_removed, "a removed key listed twice");
        }
    };
    tokio::join!(writes, listings);
    let listed: Vec<String> = kv
        .sessions
        .list(&Criteria::new().with_page(Page::new(Some(1), Some(1000))))
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, ids);
    kv.delete_bucket().await;
}

#[tokio::test]
async fn an_empty_bucket_lists_nothing_at_once() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    // The bucket exists once a store has used it.
    assert!(
        kv.sessions
            .find(&"none".to_string())
            .await
            .unwrap()
            .is_none()
    );
    let started = std::time::Instant::now();
    assert!(kv.sessions.list(&Criteria::new()).await.unwrap().is_empty());
    // Neither a heartbeat (5 s) nor the listing's idle check (2 s) was waited for: a
    // margin under the idle check, for a loaded CI.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1800),
        "an empty listing took {:?}",
        started.elapsed()
    );
    kv.delete_bucket().await;
}

#[tokio::test]
async fn concurrent_listings_succeed_and_leave_no_consumer() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let mut ids: Vec<String> = (0..20).map(|i| format!("s{i:02}")).collect();
    for id in &ids {
        kv.sessions
            .insert(Session::new(id, "ada", 0))
            .await
            .unwrap();
    }
    ids.sort();
    // `kv::Store::keys` left a consumer behind for 30 s per listing, so this refused
    // new ones with JetStream's 10026 (maximum consumers) long before the last round.
    let all = Criteria::new();
    for _ in 0..20 {
        let listings = (0..64).map(|_| kv.sessions.list(&all));
        for listed in futures::future::join_all(listings).await {
            let listed: Vec<String> = listed.unwrap().into_iter().map(|s| s.id).collect();
            assert_eq!(listed, ids);
        }
    }
    let client = async_nats::connect(&kv.url).await.unwrap();
    let consumers = async_nats::jetstream::new(client)
        .get_stream(format!("KV_{}", kv.bucket))
        .await
        .unwrap()
        .info()
        .await
        .unwrap()
        .state
        .consumer_count;
    assert_eq!(consumers, 0, "listings left consumers behind");
    kv.delete_bucket().await;
}

#[tokio::test]
async fn raised_events_are_published_after_the_write() {
    let Some(kv) = Fixture::new().await else {
        return;
    };
    let recorded = std::sync::Arc::new(RecordedEvents::default());
    let events = Events::new(recorded.clone());
    let cx = Context::new();
    kv.sessions
        .insert(Session::new("s1", "ada", 0))
        .await
        .unwrap();

    kv.sessions
        .change(&"s1".to_string(), Session::close)
        .raising(&events, &cx)
        .await
        .unwrap();
    assert_eq!(recorded.names(), ["session.closed"]);
    kv.delete_bucket().await;
}

#[tokio::test]
async fn operations_are_measured_by_bucket_and_operation_never_by_key() {
    let recording = jenny_core::testing::metrics::recording();
    let Some(kv) = Fixture::new().await else {
        return;
    };
    kv.sessions
        .insert(Session::new("key-4711", "ada", 1))
        .await
        .unwrap();
    kv.sessions
        .change(&"key-4711".to_string(), |s| {
            s.visits += 1;
            Ok::<_, DomainError>(())
        })
        .await
        .unwrap();
    assert!(
        kv.sessions
            .find(&"missing".to_string())
            .await
            .unwrap()
            .is_none()
    );
    kv.sessions.list(&Criteria::default()).await.unwrap();
    kv.sessions
        .remove(&"key-4711".to_string(), None)
        .await
        .unwrap();

    let points: Vec<_> = recording
        .points("jenny.store.operation.duration")
        .into_iter()
        .filter(|p| p.attribute("jenny.store") == Some(kv.bucket.as_str()))
        .collect();
    let operations: std::collections::BTreeSet<_> = points
        .iter()
        .map(|p| {
            assert_eq!(p.keys(), ["jenny.operation", "jenny.store", "outcome"]);
            assert!(
                p.attributes
                    .values()
                    .all(|v| !v.contains("4711") && !v.contains("ada")),
                "{p:?}"
            );
            p.attribute("jenny.operation").unwrap()
        })
        .collect();
    assert_eq!(
        operations,
        ["insert", "list", "load", "remove", "save"].into()
    );
    kv.delete_bucket().await;
}

#[tokio::test]
async fn scopes_and_memberships_round_trip_in_buckets() {
    use jenny_core::domain::scope::{Membership, Scope};
    use jenny_core::port::StoreScopes;
    let Some(url) = nats_url() else {
        return;
    };
    let prefix = format!("kvtest-{}", uuid::Uuid::new_v4().simple());
    let nats = Nats::new(NatsConnectionConfig::new(url.clone()), prefix.clone());
    let buckets = [format!("{prefix}-scopes"), format!("{prefix}-members")];
    let scopes = StoreScopes::new(
        nats.kv_in::<Scope>(&buckets[0]),
        nats.kv_in::<Membership>(&buckets[1]),
    );
    nats.prepare().await.unwrap();
    jenny_core::testing::scopes::round_trip(&scopes).await;
    let jetstream = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
    for bucket in buckets {
        jetstream.delete_key_value(&bucket).await.unwrap();
    }
}

#[tokio::test]
async fn policy_links_round_trip_in_a_bucket() {
    use jenny_core::domain::policy_link::PolicyLink;
    use jenny_core::port::StorePolicyLinks;
    let Some(url) = nats_url() else {
        return;
    };
    let prefix = format!("kvtest-{}", uuid::Uuid::new_v4().simple());
    let nats = Nats::new(NatsConnectionConfig::new(url.clone()), prefix.clone());
    let bucket = format!("{prefix}-policy-links");
    let links = StorePolicyLinks::new(nats.kv_in::<PolicyLink>(&bucket));
    nats.prepare().await.unwrap();
    jenny_core::testing::policy_links::round_trip(&links).await;
    let jetstream = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
    jetstream.delete_key_value(&bucket).await.unwrap();
}
