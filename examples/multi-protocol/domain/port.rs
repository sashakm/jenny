//! Outbound ports the domain owns.
//!
//! Bookmarks are found by id or listed, so the framework's [`Store`] is the whole port.

use jenny::Store;

use super::model::Bookmark;

/// Where bookmarks live: `Memory` in `main.rs`.
pub type BookmarkStore = dyn Store<Bookmark>;
