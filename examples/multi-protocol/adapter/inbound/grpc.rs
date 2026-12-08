//! gRPC in: the same use cases as `rest.rs`, as the `bookmarks.v1.Bookmarks` service.
//!
//! No generated code (ADR-021): a method is a function taking a message and returning
//! one, declared with `GrpcRoutes`. The messages are `contract.rs`'s where the shapes
//! agree, and a few of gRPC's own where they do not:
//!
//! - gRPC has no path, so which bookmark is a field (`BookmarkRef`, `UpdateBookmark.id`);
//! - nor conditional requests, so `Update` takes the version `Get` returned as
//!   `expected_version` (REST's `If-Match`), and a mismatch is `FAILED_PRECONDITION`
//!   (REST's 412);
//! - nor a query string, so `List` takes REST's listing syntax in string fields, read by
//!   the same parser (`jenny::grpc::listing`).
//!
//! A `DomainError` becomes the status ADR-021 maps it to: `NOT_FOUND`,
//! `INVALID_ARGUMENT`, `PERMISSION_DENIED` and so on.

use jenny::grpc::{GrpcResult, GrpcRoutes, State};
use jenny::{Context, Dto, Loaded, Version};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::adapter::inbound::contract::{BookmarkList, BookmarkRequest, BookmarkResponse};
use crate::application::bookmarks::Bookmarks;
use crate::domain::model::{Bookmark, BookmarkId};

/// Which bookmark.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct BookmarkRef {
    #[dto(tag = 1)]
    pub id: Uuid,
}

/// A bookmark, with the version an `Update` names as `expected_version`: REST's `ETag`.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct VersionedBookmark {
    #[dto(tag = 1)]
    pub bookmark: BookmarkResponse,
    #[dto(tag = 2)]
    #[serde(with = "jenny::proto::json::int64")]
    pub version: u64,
}

// ANCHOR: update_message
/// What replaces a bookmark, written only while it is still at `expected_version` when
/// that is set: gRPC's `If-Match`.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct UpdateBookmark {
    #[dto(tag = 1)]
    pub id: Uuid,
    #[dto(tag = 2)]
    pub bookmark: BookmarkRequest,
    /// The version `Get` returned; left out, the update is unconditional.
    #[dto(tag = 3)]
    #[serde(default, with = "jenny::proto::json::int64")]
    pub expected_version: Option<u64>,
}
// ANCHOR_END: update_message

/// A page of bookmarks, in REST's syntax: `filter` like `title:contains:rust`, `sort`
/// like `-created`; 0 leaves `page` and `page_size` at their defaults.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct ListBookmarks {
    #[dto(tag = 1)]
    #[serde(default)]
    pub filter: Vec<String>,
    #[dto(tag = 2)]
    #[serde(default)]
    pub sort: Vec<String>,
    #[dto(tag = 3)]
    #[serde(default)]
    pub page: u32,
    #[dto(tag = 4)]
    #[serde(default)]
    pub page_size: u32,
}

fn versioned(bookmark: &Loaded<Bookmark>) -> VersionedBookmark {
    VersionedBookmark {
        bookmark: BookmarkResponse::from(&**bookmark),
        version: bookmark.version().get(),
    }
}

// ANCHOR: methods
async fn create(
    State(bookmarks): State<Bookmarks>,
    cx: Context,
    request: BookmarkRequest,
) -> GrpcResult<VersionedBookmark> {
    let created = bookmarks.create(request.try_into()?, &cx).await?;
    Ok(versioned(&created))
}

async fn get(
    State(bookmarks): State<Bookmarks>,
    cx: Context,
    request: BookmarkRef,
) -> GrpcResult<VersionedBookmark> {
    let bookmark = bookmarks
        .fetch(BookmarkId::from_uuid(request.id), &cx)
        .await?;
    Ok(versioned(&bookmark))
}

async fn update(
    State(bookmarks): State<Bookmarks>,
    cx: Context,
    request: UpdateBookmark,
) -> GrpcResult<VersionedBookmark> {
    let id = BookmarkId::from_uuid(request.id);
    let expected = request.expected_version.map(Version::new);
    let updated = bookmarks
        .update(id, request.bookmark.try_into()?, expected, &cx)
        .await?;
    Ok(versioned(&updated))
}
// ANCHOR_END: methods

async fn list(
    State(bookmarks): State<Bookmarks>,
    cx: Context,
    request: ListBookmarks,
) -> GrpcResult<BookmarkList> {
    let criteria = jenny::grpc::listing(
        request.page,
        request.page_size,
        &request.sort,
        &request.filter,
    )?;
    let found = bookmarks.list(&criteria, &cx).await?;
    Ok(BookmarkList::of(&found))
}

async fn delete(
    State(bookmarks): State<Bookmarks>,
    cx: Context,
    request: BookmarkRef,
) -> GrpcResult<BookmarkResponse> {
    let removed = bookmarks
        .delete(BookmarkId::from_uuid(request.id), &cx)
        .await?;
    Ok(BookmarkResponse::from(&removed))
}

// ANCHOR: service
/// The service's methods, before they are given the use cases: what the contract test
/// renders without a running service.
pub fn methods() -> GrpcRoutes<Bookmarks> {
    GrpcRoutes::service("bookmarks.v1.Bookmarks")
        .describe("Bookmarks over gRPC: the use cases the REST routes call.")
        .unary("Create", create)
        .unary("Get", get)
        .unary("List", list)
        .unary("Update", update)
        .unary("Delete", delete)
}

/// The service, ready to mount.
pub fn service(bookmarks: Bookmarks) -> GrpcRoutes {
    methods().with_state(bookmarks)
}
// ANCHOR_END: service

/// The `bookmarks.v1` package: the shared wire types and gRPC's own messages. Mounting
/// adds the service, and fails on a message this does not hold.
pub fn contract() -> jenny::proto::ProtoContract {
    crate::adapter::inbound::contract::contract()
        .message::<BookmarkRef>()
        .message::<VersionedBookmark>()
        .message::<UpdateBookmark>()
        .message::<ListBookmarks>()
}
