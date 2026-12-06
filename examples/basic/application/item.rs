//! The Item use cases.

use std::sync::Arc;

use jenny::{Context, Criteria, DomainResult, Events, Loaded, StoreExt, Version, use_cases};

use crate::domain::model::item::Item;
use crate::domain::model::item::ItemId;
use crate::domain::model::item::ItemName;
use crate::domain::port::item_store::ItemStore;

/// The types every inbound adapter converges on.
///
/// A REST DTO, a protobuf message and a CLI argument struct all differ — they should.
/// What makes them interchangeable *drivers* of the same behaviour is that each converts
/// into one of these. The fields are already domain types: turning a `String` into a
/// [`ItemName`] is the adapter's job, on the way in. Which
/// item a command is about is the use case's other argument.
pub struct CreateItem {
    pub name: ItemName,
}

pub struct RenameItem {
    pub name: ItemName,
}

/// Everything you can do with an Item.
///
/// A plain struct holding its outbound ports, cheap to clone. Swapping the in-memory
/// store for a database is a change in `main.rs` and nowhere else.
#[derive(Clone)]
pub struct Items {
    store: Arc<ItemStore>,
    events: Events,
}

/// `#[use_cases]` gives every `pub async fn` below a `use_case` span —
/// `items.create` and so on — and a `jenny.usecase.duration` measurement
/// labelled with its outcome. It wraps the bodies and generates nothing else.
#[use_cases]
impl Items {
    pub fn new(store: Arc<ItemStore>, events: Events) -> Self {
        Self { store, events }
    }

    pub async fn create(&self, cmd: CreateItem, cx: &Context) -> DomainResult<ItemId> {
        let (entity, created) = Item::create(cmd.name);
        // The entity and the event that says so, together: in one transaction when the
        // store keeps an outbox, published right after the insert otherwise.
        let entity = self
            .store
            .add(entity, created)
            .raising(&self.events, cx)
            .await?;
        Ok(entity.id())
    }

    /// Paging, sorting and filtering are the store's job; which attributes a client may
    /// name is the allowlist it was built with in `main.rs`.
    pub async fn list(&self, criteria: &Criteria, _cx: &Context) -> DomainResult<Vec<Item>> {
        self.store.list(criteria).await
    }

    pub async fn fetch(&self, id: ItemId, _cx: &Context) -> DomainResult<Loaded<Item>> {
        self.store.load(&id).await
    }

    /// Rename — if it is still at `expected`, when the caller says which version it read
    /// (an HTTP `If-Match`).
    ///
    /// Listeners hear a `item.updated` carrying exactly what changed, as a
    /// JSON Patch. A rename to the same name writes and publishes nothing.
    pub async fn rename(
        &self,
        id: ItemId,
        cmd: RenameItem,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<()> {
        // The rule about renaming archived entities lives in the aggregate, not here.
        self.store
            .change(&id, |entity| entity.rename(cmd.name))
            .expecting(expected)
            .raising(&self.events, cx)
            .announcing_changes()
            .await?;
        Ok(())
    }

    pub async fn archive(&self, id: ItemId, _cx: &Context) -> DomainResult<()> {
        self.store.change(&id, Item::archive).await?;
        Ok(())
    }

    pub async fn delete(
        &self,
        id: ItemId,
        expected: Option<Version>,
        _cx: &Context,
    ) -> DomainResult<Item> {
        self.store.remove(&id, expected).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny::DomainError;
    use jenny::domain::ValueKind;
    use jenny::memory::Memory;
    use jenny::testing::RecordedEvents;

    fn subject() -> (Items, Arc<RecordedEvents>) {
        let events = Arc::new(RecordedEvents::default());
        let service = Items::new(
            Arc::new(Memory::<Item>::new().queryable([("name", ValueKind::Text)])),
            Events::new(events.clone()),
        );
        (service, events)
    }

    fn name(raw: &str) -> ItemName {
        ItemName::new(raw).unwrap()
    }

    #[tokio::test]
    async fn creating_stores_and_publishes() {
        let (service, events) = subject();
        let cx = Context::new();

        let id = service
            .create(
                CreateItem {
                    name: name("first"),
                },
                &cx,
            )
            .await
            .unwrap();

        assert_eq!(
            service.fetch(id, &cx).await.unwrap().name().as_str(),
            "first"
        );
        assert_eq!(events.names(), ["item.created"]);
    }

    #[tokio::test]
    async fn fetching_something_absent_is_not_found() {
        let (service, _) = subject();
        let err = service
            .fetch(ItemId::generate(), &Context::new())
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::NotFound));
    }

    #[tokio::test]
    async fn renaming_says_what_changed() {
        let (service, events) = subject();
        let cx = Context::new();
        let id = service
            .create(
                CreateItem {
                    name: name("first"),
                },
                &cx,
            )
            .await
            .unwrap();

        service
            .rename(
                id,
                RenameItem {
                    name: name("second"),
                },
                None,
                &cx,
            )
            .await
            .unwrap();

        assert_eq!(service.fetch(id, &cx).await.unwrap().version().get(), 2);
        let updated = events.payloads("item.updated");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0]["changes"][0]["path"], "/name");
    }

    #[tokio::test]
    async fn a_rename_against_a_version_that_moved_on_is_stale() {
        let (service, _) = subject();
        let cx = Context::new();
        let id = service
            .create(
                CreateItem {
                    name: name("first"),
                },
                &cx,
            )
            .await
            .unwrap();
        let read = service.fetch(id, &cx).await.unwrap().version();
        service
            .rename(
                id,
                RenameItem {
                    name: name("second"),
                },
                Some(read),
                &cx,
            )
            .await
            .unwrap();

        let err = service
            .rename(
                id,
                RenameItem {
                    name: name("third"),
                },
                Some(read),
                &cx,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Stale { .. }), "{err}");
    }

    #[tokio::test]
    async fn archiving_twice_conflicts() {
        let (service, _) = subject();
        let cx = Context::new();
        let id = service
            .create(
                CreateItem {
                    name: name("first"),
                },
                &cx,
            )
            .await
            .unwrap();

        service.archive(id, &cx).await.unwrap();
        assert!(matches!(
            service.archive(id, &cx).await.unwrap_err(),
            DomainError::Conflict { .. }
        ));
    }

    #[tokio::test]
    async fn deleting_returns_what_was_removed() {
        let (service, _) = subject();
        let cx = Context::new();
        let id = service
            .create(
                CreateItem {
                    name: name("first"),
                },
                &cx,
            )
            .await
            .unwrap();

        assert_eq!(service.delete(id, None, &cx).await.unwrap().id(), id);
        assert!(matches!(
            service.delete(id, None, &cx).await.unwrap_err(),
            DomainError::NotFound
        ));
    }
}
