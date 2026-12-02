//! `#[derive(Aggregate)]`, `#[derive(DomainEvent)]` and `#[use_cases]`, through the
//! facade the way a service uses them.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use jenny::domain::ScopeId;
use jenny::memory::Memory;
use jenny::port::UseCaseObserver;
use jenny::testing::RecordedEvents;
use jenny::{
    Aggregate, Context, DomainError, DomainEvent, DomainResult, Events, Store, StoreExt, use_cases,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, Aggregate)]
struct Note {
    id: u32,
    title: String,
    archived: bool,
}

#[derive(Serialize, Deserialize, Aggregate)]
#[aggregate(kind = "line")]
struct OrderLine {
    #[aggregate(id)]
    number: String,
}

#[derive(Serialize, DomainEvent)]
struct NoteArchived {
    id: u32,
}

#[derive(Serialize, DomainEvent)]
#[event(name = "note.purged.v2")]
struct NotePurged;

#[derive(Serialize, DomainEvent)]
#[event(resource = note, scopes = scopes)]
struct NoteFiled {
    note: u32,
    scopes: std::collections::BTreeSet<ScopeId>,
}

#[derive(Serialize, DomainEvent)]
#[event(scopes = tenant)]
struct NoteShared {
    tenant: ScopeId,
}

#[derive(Serialize, DomainEvent)]
#[event(scopes = tenant)]
struct NoteDrafted {
    tenant: Option<ScopeId>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Aggregate)]
#[aggregate(kind = "folder", scopes = scopes)]
struct Folder {
    id: u32,
    name: String,
    scopes: Vec<ScopeId>,
}

fn scope(id: &str) -> ScopeId {
    ScopeId::new(id).unwrap()
}

#[test]
fn an_event_says_what_it_is_about_and_where_from_the_fields_it_names() {
    let filed = NoteFiled {
        note: 7,
        scopes: [scope("acme.eu"), scope("acme")].into(),
    };
    assert_eq!(filed.resource(), Some("7".to_string()));
    assert_eq!(filed.scopes(), [scope("acme"), scope("acme.eu")]);

    let shared = NoteShared {
        tenant: scope("acme"),
    };
    assert_eq!(shared.resource(), None);
    assert_eq!(shared.scopes(), [scope("acme")]);

    assert!(NoteDrafted { tenant: None }.scopes().is_empty());
    assert_eq!(
        NoteDrafted {
            tenant: Some(scope("acme"))
        }
        .scopes(),
        [scope("acme")]
    );

    // Without the options, about nothing and nowhere.
    assert_eq!(NoteArchived { id: 1 }.resource(), None);
    assert!(NotePurged.scopes().is_empty());
}

#[tokio::test]
async fn an_announced_change_is_about_the_aggregate_in_the_scopes_it_ends_in() {
    let folders = Memory::<Folder>::new();
    let recorded = Arc::new(RecordedEvents::default());
    let events = Events::new(recorded.clone());
    let cx = Context::new();
    folders
        .insert(Folder {
            id: 3,
            name: "inbox".into(),
            scopes: vec![scope("acme")],
        })
        .await
        .unwrap();
    assert!(
        Note::scopes(&Note {
            id: 1,
            title: String::new(),
            archived: false
        })
        .is_empty()
    );

    folders
        .change(&3, |folder| {
            folder.scopes.push(scope("acme.eu"));
            Ok(())
        })
        .raising(&events, &cx)
        .announcing_changes()
        .await
        .unwrap();

    let updated = &recorded.envelopes()[0];
    assert_eq!(updated.name(), "folder.updated");
    assert_eq!(updated.resource(), Some("3"));
    assert_eq!(updated.scopes(), [scope("acme"), scope("acme.eu")]);
}

#[test]
fn an_option_that_names_no_field_does_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/events/*.rs");
}

impl Note {
    fn archive(&mut self) -> DomainResult<NoteArchived> {
        if self.archived {
            return Err(DomainError::conflict("already archived"));
        }
        self.archived = true;
        Ok(NoteArchived { id: self.id })
    }
}

#[test]
fn an_aggregate_takes_its_identity_from_the_id_field_or_the_marked_one() {
    let note = Note {
        id: 7,
        title: "t".into(),
        archived: false,
    };
    assert_eq!(note.id(), 7);
    assert_eq!(Note::KIND, "note");

    let line = OrderLine {
        number: "A-1".into(),
    };
    assert_eq!(line.id(), "A-1");
    assert_eq!(OrderLine::KIND, "line");
}

#[test]
fn an_event_is_named_after_its_type_unless_told_otherwise() {
    assert_eq!(NoteArchived { id: 1 }.name(), "note.archived");
    assert_eq!(NotePurged.name(), "note.purged.v2");
}

#[derive(Clone)]
struct Notes {
    notes: Arc<dyn Store<Note>>,
    events: Events,
}

#[use_cases]
impl Notes {
    pub async fn create(&self, title: &str, _cx: &Context) -> DomainResult<u32> {
        let id = self.notes.list(&Default::default()).await?.len() as u32 + 1;
        self.notes
            .insert(Note {
                id,
                title: title.to_string(),
                archived: false,
            })
            .await?;
        Ok(id)
    }

    pub async fn archive(&self, id: u32, cx: &Context) -> DomainResult<()> {
        self.notes
            .change(&id, Note::archive)
            .raising(&self.events, cx)
            .await?;
        Ok(())
    }

    /// Early returns and `?` inside the body behave as they would unwrapped.
    #[use_case(name = "title_of")]
    pub async fn title(&self, id: u32, _cx: &Context) -> DomainResult<String> {
        if id == 0 {
            return Err(DomainError::invalid("ids start at 1"));
        }
        Ok(self.notes.load(&id).await?.title.clone())
    }

    #[use_case(skip)]
    pub async fn unobserved(&self) -> DomainResult<()> {
        Ok(())
    }

    /// Private: a helper, not a use case.
    async fn helper(&self) -> usize {
        self.notes
            .list(&Default::default())
            .await
            .map_or(0, |n| n.len())
    }

    pub fn count_hint(&self) -> &'static str {
        "synchronous methods are left alone"
    }
}

/// `(use case, outcome)` pairs, in the order they finished.
type Seen = Arc<Mutex<Vec<(&'static str, &'static str)>>>;

/// Everything the observer has seen, process-wide: the hook is installed once.
fn seen() -> &'static Seen {
    static SEEN: OnceLock<Seen> = OnceLock::new();

    struct Record(Seen);
    impl UseCaseObserver for Record {
        fn finished(&self, use_case: &'static str, outcome: &'static str, _: Duration) {
            self.0.lock().unwrap().push((use_case, outcome));
        }
    }

    SEEN.get_or_init(|| {
        let seen = Seen::default();
        jenny::port::observe_use_cases(Record(Arc::clone(&seen)));
        seen
    })
}

fn notes() -> (Notes, Arc<RecordedEvents>) {
    let recorded = Arc::new(RecordedEvents::default());
    let notes = Notes {
        notes: Arc::new(Memory::<Note>::new()),
        events: Events::new(recorded.clone()),
    };
    (notes, recorded)
}

#[tokio::test]
async fn every_public_async_method_is_observed_with_its_outcome() {
    let seen = seen();
    let (notes, recorded) = notes();
    let cx = Context::new();

    let id = notes.create("Shopping", &cx).await.unwrap();
    notes.archive(id, &cx).await.unwrap();
    assert!(matches!(
        notes.archive(id, &cx).await.unwrap_err(),
        DomainError::Conflict { .. }
    ));
    assert_eq!(recorded.names(), ["note.archived"]);

    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&("notes.create", "ok")), "{seen:?}");
    assert!(seen.contains(&("notes.archive", "ok")), "{seen:?}");
    assert!(seen.contains(&("notes.archive", "conflict")), "{seen:?}");
}

#[tokio::test]
async fn early_returns_and_question_marks_keep_their_meaning() {
    let seen = seen();
    let (notes, _) = notes();
    let cx = Context::new();

    assert!(matches!(
        notes.title(0, &cx).await.unwrap_err(),
        DomainError::Invalid { .. }
    ));
    assert!(matches!(
        notes.title(99, &cx).await.unwrap_err(),
        DomainError::NotFound
    ));
    let id = notes.create("Gardening", &cx).await.unwrap();
    assert_eq!(notes.title(id, &cx).await.unwrap(), "Gardening");

    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&("notes.title_of", "invalid")), "{seen:?}");
    assert!(seen.contains(&("notes.title_of", "not_found")), "{seen:?}");
    assert!(seen.contains(&("notes.title_of", "ok")), "{seen:?}");
}

#[tokio::test]
async fn skipped_private_and_synchronous_methods_are_left_alone() {
    let seen = seen();
    let (notes, _) = notes();

    notes.unobserved().await.unwrap();
    assert_eq!(notes.helper().await, 0);
    assert_eq!(notes.count_hint(), "synchronous methods are left alone");

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|(name, _)| !name.ends_with("unobserved") && !name.ends_with("helper")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn the_event_feed_is_reachable_from_the_facade() {
    use futures::StreamExt;
    use jenny::{EventFeed, FeedFilter, FeedItem, FeedRequest, MemoryFeed, ScopeTree};

    let feed = MemoryFeed::new().with_scope_tree(std::sync::Arc::new(jenny::ExactScopes));
    let port: &dyn EventFeed = &feed;
    let mut followed = port
        .subscribe(
            FeedRequest::new(["note.filed"], FeedFilter::Resource("7".into())).unwrap(),
            &Context::new(),
        )
        .await
        .unwrap();
    let raised = jenny::EventEnvelope::event(&NoteFiled {
        note: 7,
        scopes: [scope("acme")].into(),
    })
    .unwrap();
    feed.publish(&raised);
    assert!(matches!(
        followed.next().await,
        Some(FeedItem::Event { .. })
    ));
    assert_eq!(
        jenny::ExactScopes.is_within(&scope("acme"), &scope("acme")),
        Ok(true)
    );
    let _: Option<jenny::CredentialExpiry> = None;
    let _: Option<jenny::ScopesStale> = None;
    let _: Option<jenny::Feed> = None;
}

#[cfg(feature = "messaging")]
#[test]
fn the_stream_hub_is_reachable_from_the_facade() {
    let hub = jenny::StreamHub::on_bus("facade", |_| Ok(())).with_capacity(3);
    assert_eq!(hub.capacity(), 3);
}
