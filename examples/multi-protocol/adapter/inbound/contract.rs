//! The contract: the wire types both protocols speak (ADR-021).
//!
//! These are plain Rust structs. `#[derive(Dto)]` makes each one validate, and, with the
//! `protobuf` feature, a protobuf message whose field numbers are the `tag`s. JSON comes
//! from serde, protobuf from the derive, and `proto/bookmarks.v1.proto` is rendered from
//! both by [`contract`] (with the gRPC service added in `grpc.rs`): the Rust is the
//! source, the `.proto` is derived from it, and a test fails when the two differ.
//!
//! Doc comments go into the `.proto` as comments, so they are written for its readers.

use chrono::{DateTime, Utc};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::bookmarks::BookmarkContents;
use crate::domain::model::{Bookmark, BookmarkTitle, BookmarkUrl, Tags};

// ANCHOR: request
/// A bookmark to create, or what replaces one.
// The `max_len`s repeat `BookmarkUrl::MAX_LEN` and `BookmarkTitle::MAX_LEN` for the
// derive's message and the OpenAPI schema; the value objects enforce them regardless.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct BookmarkRequest {
    /// An absolute `http` or `https` URL.
    #[dto(
        tag = 1,
        not_empty,
        max_len = 2048,
        example = "https://www.rust-lang.org"
    )]
    pub url: String,
    #[dto(tag = 2, not_empty, max_len = 200, example = "Rust")]
    pub title: String,
    /// Lower-cased, sorted and without repeats once stored.
    #[dto(tag = 3)]
    #[serde(default)]
    pub tags: Vec<String>,
}
// ANCHOR_END: request

// ANCHOR: response
/// A bookmark as clients read it.
///
/// Field 5 was a `description`, removed before 1.0: its number and its name stay
/// reserved, so no later field can reuse either and confuse an old client.
#[derive(Debug, Default, PartialEq, Deserialize, Serialize, Dto)]
#[dto(reserved(5, "description"))]
pub struct BookmarkResponse {
    #[dto(tag = 1)]
    pub id: Uuid,
    #[dto(tag = 2)]
    pub url: String,
    #[dto(tag = 3)]
    pub title: String,
    #[dto(tag = 4)]
    pub tags: Vec<String>,
    /// When it was created, in UTC.
    #[dto(tag = 6)]
    pub created: DateTime<Utc>,
}
// ANCHOR_END: response

/// A page of bookmarks: a message of its own, since protobuf has no top-level arrays.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct BookmarkList {
    #[dto(tag = 1)]
    pub items: Vec<BookmarkResponse>,
}

// ANCHOR: conversions
/// The one place untrusted strings become domain types, for both protocols: the
/// derive's format rules first, then the value objects' own constructors. A failure is
/// a `DomainError::Invalid`, which REST answers 400 and gRPC `INVALID_ARGUMENT`.
impl TryFrom<BookmarkRequest> for BookmarkContents {
    type Error = DomainError;

    fn try_from(dto: BookmarkRequest) -> Result<Self, Self::Error> {
        dto.validate()?;
        Ok(Self {
            url: BookmarkUrl::new(dto.url)?,
            title: BookmarkTitle::new(dto.title)?,
            tags: Tags::new(dto.tags)?,
        })
    }
}

impl From<&Bookmark> for BookmarkResponse {
    fn from(bookmark: &Bookmark) -> Self {
        Self {
            id: bookmark.id().as_uuid(),
            url: bookmark.url().as_str().to_string(),
            title: bookmark.title().as_str().to_string(),
            tags: bookmark.tags().as_slice().to_vec(),
            created: bookmark.created(),
        }
    }
}
// ANCHOR_END: conversions

impl BookmarkList {
    pub fn of(bookmarks: &[Bookmark]) -> Self {
        Self {
            items: bookmarks.iter().map(BookmarkResponse::from).collect(),
        }
    }
}

/// The `bookmarks.v1` package as the shared wire types make it up; `grpc::contract`
/// adds gRPC's own messages, and mounting adds the service.
pub fn contract() -> jenny::proto::ProtoContract {
    jenny::proto::ProtoContract::new("bookmarks.v1")
        .message::<BookmarkRequest>()
        .message::<BookmarkResponse>()
        .message::<BookmarkList>()
}
