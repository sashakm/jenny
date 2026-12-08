//! HTTP in: the bookmarks as a REST resource, in JSON or binary protobuf.
//!
//! `Body` reads a request by its `Content-Type` (`application/json` or
//! `application/protobuf`, else 415) and writes the response the `Accept` header prefers
//! (JSON on a tie or without one; 406 for a read when neither is acceptable). The
//! handlers do not know which: each translates, calls the use case, and wraps the
//! answer. A failure is a problem document in JSON, whatever was asked for.
//!
//! `GET` and the writes return the version as an `ETag`; `PUT` takes it back as
//! `If-Match` and answers 412 when the bookmark has moved on.

use axum::extract::{Path, State};
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Listing, Routes, StatusCode, Versioned};
use uuid::Uuid;

use crate::adapter::inbound::contract::{BookmarkList, BookmarkRequest, BookmarkResponse};
use crate::application::bookmarks::Bookmarks;
use crate::domain::model::BookmarkId;

// ANCHOR: handlers
async fn create(
    State(bookmarks): State<Bookmarks>,
    cx: Ctx,
    Body(request): Body<BookmarkRequest>,
) -> ApiResult<(StatusCode, Versioned<Body<BookmarkResponse>>)> {
    let created = bookmarks.create(request.try_into()?, &cx).await?;
    let body = Body(BookmarkResponse::from(&*created));
    Ok((StatusCode::CREATED, Versioned::new(created.version(), body)))
}

async fn fetch(
    State(bookmarks): State<Bookmarks>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<BookmarkResponse>>> {
    let bookmark = bookmarks.fetch(BookmarkId::from_uuid(id), &cx).await?;
    let body = Body(BookmarkResponse::from(&*bookmark));
    Ok(Versioned::new(bookmark.version(), body))
}

async fn update(
    State(bookmarks): State<Bookmarks>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(request): Body<BookmarkRequest>,
) -> ApiResult<Versioned<Body<BookmarkResponse>>> {
    let id = BookmarkId::from_uuid(id);
    let updated = bookmarks
        .update(id, request.try_into()?, expected, &cx)
        .await?;
    let body = Body(BookmarkResponse::from(&*updated));
    Ok(Versioned::new(updated.version(), body))
}
// ANCHOR_END: handlers

/// `?filter=title:contains:rust&sort=-created&page=1&page_size=20` (ADR-010), on the
/// attributes `main.rs` allows.
async fn list(
    State(bookmarks): State<Bookmarks>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<BookmarkList>> {
    let found = bookmarks.list(&listing, &cx).await?;
    Ok(Body(BookmarkList::of(&found)))
}

async fn delete(
    State(bookmarks): State<Bookmarks>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Body<BookmarkResponse>> {
    let removed = bookmarks.delete(BookmarkId::from_uuid(id), &cx).await?;
    Ok(Body(BookmarkResponse::from(&removed)))
}

// ANCHOR: routes
/// The resource, named `bookmarks`: to Cedar, each route template is in
/// `Resource::"urn:bookmarks:bookmarks"`, the name the gRPC service is mounted under too.
pub fn routes(bookmarks: Bookmarks) -> Routes {
    Routes::new("bookmarks")
        .describe("Create, read, list, update and delete bookmarks")
        .get("/bookmarks", list)
        .post("/bookmarks", create)
        .get("/bookmarks/{id}", fetch)
        .put("/bookmarks/{id}", update)
        .delete("/bookmarks/{id}", delete)
        .with_state(bookmarks)
}
// ANCHOR_END: routes
