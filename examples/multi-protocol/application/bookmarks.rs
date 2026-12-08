//! The bookmark use cases, the one set both protocols call.

use std::sync::Arc;

use jenny::{Context, Criteria, DomainResult, Loaded, StoreExt, Version, use_cases};

use crate::domain::model::{Bookmark, BookmarkId, BookmarkTitle, BookmarkUrl, Tags};
use crate::domain::port::BookmarkStore;

// ANCHOR: contents
/// What every inbound adapter converges on, whatever it arrived as: a JSON body, a
/// protobuf body or a gRPC message. The fields are domain types already; turning
/// strings into them is the adapter's job, on the way in.
pub struct BookmarkContents {
    pub url: BookmarkUrl,
    pub title: BookmarkTitle,
    pub tags: Tags,
}
// ANCHOR_END: contents

/// Everything a client can do with bookmarks.
#[derive(Clone)]
pub struct Bookmarks {
    store: Arc<BookmarkStore>,
}

// ANCHOR: use_cases
#[use_cases]
impl Bookmarks {
    pub fn new(store: Arc<BookmarkStore>) -> Self {
        Self { store }
    }

    pub async fn create(
        &self,
        contents: BookmarkContents,
        _cx: &Context,
    ) -> DomainResult<Loaded<Bookmark>> {
        let bookmark = Bookmark::create(contents.url, contents.title, contents.tags);
        self.store.insert(bookmark).await
    }

    pub async fn fetch(&self, id: BookmarkId, _cx: &Context) -> DomainResult<Loaded<Bookmark>> {
        self.store.load(&id).await
    }

    /// Paging, sorting and filtering are the store's; what a client may name is the
    /// allowlist `main.rs` built it with.
    pub async fn list(&self, criteria: &Criteria, _cx: &Context) -> DomainResult<Vec<Bookmark>> {
        self.store.list(criteria).await
    }

    /// Replace the contents, if the bookmark is still at `expected` when the caller says
    /// which version it read: an `If-Match` over HTTP, `expected_version` over gRPC.
    pub async fn update(
        &self,
        id: BookmarkId,
        contents: BookmarkContents,
        expected: Option<Version>,
        _cx: &Context,
    ) -> DomainResult<Loaded<Bookmark>> {
        let changed = self
            .store
            .change(&id, |bookmark| {
                bookmark.edit(contents.url, contents.title, contents.tags);
                Ok(())
            })
            .expecting(expected)
            .await?;
        Ok(changed.aggregate)
    }

    pub async fn delete(&self, id: BookmarkId, _cx: &Context) -> DomainResult<Bookmark> {
        self.store.remove(&id, None).await
    }
}
// ANCHOR_END: use_cases

#[cfg(test)]
mod tests {
    use super::*;
    use jenny::DomainError;
    use jenny::memory::Memory;

    fn contents(title: &str) -> BookmarkContents {
        BookmarkContents {
            url: BookmarkUrl::new("https://example.com").unwrap(),
            title: BookmarkTitle::new(title).unwrap(),
            tags: Tags::default(),
        }
    }

    #[tokio::test]
    async fn an_update_names_the_version_it_read() {
        let bookmarks = Bookmarks::new(Arc::new(Memory::<Bookmark>::new()));
        let cx = Context::new();
        let created = bookmarks.create(contents("First"), &cx).await.unwrap();
        let read = created.version();

        let updated = bookmarks
            .update(created.id(), contents("Second"), Some(read), &cx)
            .await
            .unwrap();
        assert_eq!(updated.title().as_str(), "Second");
        assert_eq!(updated.created(), created.created());

        let stale = bookmarks
            .update(created.id(), contents("Third"), Some(read), &cx)
            .await
            .unwrap_err();
        assert!(matches!(stale, DomainError::Stale { .. }), "{stale:?}");
    }
}
