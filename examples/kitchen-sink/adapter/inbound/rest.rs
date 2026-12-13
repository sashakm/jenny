//! The REST driving adapter for notes.
//!
//! Everything HTTP-shaped lives here and nowhere else: the DTOs, the conversions into
//! domain commands, and the status codes. `Body` reads and writes JSON, and binary
//! protobuf too when the `protobuf` feature is on, chosen by `Content-Type` and
//! `Accept`; the handlers do not know which. Each handler is three lines — extract,
//! convert, call — because anything longer would be business logic in the wrong ring.
//!
//! There is no PATCH handler, and the adapter still answers PATCH: it accepts JSON
//! Patch (see `main.rs`), so it derives one from `fetch` and `update`. Two things here
//! make that safe. `fetch` sends the note's version as an `ETag`, and `update` takes
//! `If-Match` and hands it to the use case, so a patch fails with 412 instead of
//! overwriting a change made in between. And `NoteRequest` accepts the whole
//! [`NoteResponse`], ignoring `id` and `archived`, so a patch applies to exactly what a
//! client read — and one that tries to change `archived` is refused with 422.
//!
//! The attachment has a GET and a PUT too, but it is a file, not JSON, so its derived
//! PATCH answers 415: no patch format applies to it.
//!
//! With the `streams` feature, two event streams as Server-Sent Events (ADR-022):
//! `GET /notes/{id}/events`, a note's events, and `GET /notes/events?scope=<id>`, the
//! notes of a scope. And a live note, `GET /notes/{id}/changes` (see below). Each is a
//! `GET` through the gate like any route, then a Cedar `subscribe` check (`policies/notes.cedar`'s `stream-followers`): on the note, as the
//! notes use case reads it (so a missing note is 404), or on the scope. With
//! `server.streams.source: bus`, the default, a stream sees only the events of the
//! replica its client is connected to; `{ nats: { stream } }` shows every replica's.
//!
//! A live note is its patches from the version a client read on: read the note (its
//! `ETag` is `"3"`), open `GET /notes/{id}/changes?since=3`, and apply each `patch`
//! event's operations (RFC 6902) to the copy read; the event's `id` is the version that
//! makes. On `reset`, re-read the note and open the stream again with the new `since`.
//! In Rust, with the `json-patch` crate:
//!
//! ```text
//! let mut note: serde_json::Value = /* GET /api/notes/{id} */;
//! let mut since = /* its ETag, unquoted */;
//! // for each SSE event of GET /api/notes/{id}/changes?since={since}:
//! match event.as_str() {
//!     "patch" => {
//!         let patch: json_patch::Patch = serde_json::from_str(&data)?;
//!         json_patch::patch(&mut note, &patch)?;
//!         since = id; // the version the note is at now
//!     }
//!     // The copy cannot be patched: a change was missed, or it was read before.
//!     // Close this stream: one kept open would send patches the re-read already has.
//!     "reset" => { /* re-read the note, reopen with ?since=<its ETag> */ }
//!     _ => {}
//! }
//! ```
//!
//! The same `stream-followers` grant opens it, on the note as `fetch` reads it.
//!
//! With the `websocket` feature, `GET /notes/{id}/socket` is a WebSocket on a note: its
//! events arrive as text frames, and a client renames a note by sending
//! `{ "title": "…" }`. The handshake passes the gate and the same
//! `subscribe` check as the note's SSE stream; after it, no gate sees a message, so the
//! `rename` use case asks Cedar itself, for each one, with the handshake's context
//! (`policies/notes.cedar`'s `note-renamers`).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, header::CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use jenny::port::Blob;
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Listing, Path, Routes, StatusCode, Versioned};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::Notes;
use crate::application::command::{CreateNote, EditNote};
use crate::domain::model::{Note, NoteId, NoteTitle};
use crate::domain::port::Links;

// An adapter's type, never the domain's: it converts into `CreateNote` or `EditNote`,
// and whichever protocol it arrived by is forgotten there.
//
// `#[derive(Dto)]` turns these attributes into a `Validate` impl; with the `openapi`
// feature, the matching OpenAPI schema; and with `protobuf`, a protobuf message whose
// field numbers are the tags (ADR-021), described in the committed
// `proto/notes.v1.proto`. One place to change a bound, and the documentation cannot
// drift from what the code enforces. Doc comments go into the `.proto` too, so they
// are written for its readers.
/// A note to create or replace.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct NoteRequest {
    #[dto(tag = 1, not_empty, max_len = 120, example = "Shopping")]
    title: String,

    /// Free text, empty when left out.
    #[dto(tag = 2, max_len = 10_000, description = "Free-text body")]
    #[serde(default)]
    body: String,
}

/// A note as clients read it.
#[derive(Debug, Default, Serialize, Dto)]
pub struct NoteResponse {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2)]
    title: String,
    #[dto(tag = 3)]
    body: String,
    /// Archived notes are read-only.
    #[dto(tag = 4)]
    archived: bool,
}

/// A page of notes. A list is a message of its own rather than a bare array, since
/// protobuf has no top-level arrays (ADR-021).
#[derive(Debug, Default, Serialize, Dto)]
pub struct NoteList {
    #[dto(tag = 1)]
    items: Vec<NoteResponse>,
}

/// The id of what was created: a message, since protobuf has no top-level scalars.
#[derive(Debug, Default, Serialize, Dto)]
pub struct Created {
    #[dto(tag = 1)]
    id: Uuid,
}

#[cfg(feature = "grpc")]
impl NoteList {
    pub fn new(items: Vec<NoteResponse>) -> Self {
        Self { items }
    }
}

#[cfg(feature = "grpc")]
impl Created {
    pub fn new(id: Uuid) -> Self {
        Self { id }
    }
}

/// The `notes.v1` protobuf package as the REST DTOs make it up (ADR-021); with `grpc`,
/// the gRPC adapter adds its own messages and the service (`grpc::contract`).
#[cfg(feature = "protobuf")]
pub fn contract() -> jenny::proto::ProtoContract {
    jenny::proto::ProtoContract::new("notes.v1")
        .message::<NoteRequest>()
        .message::<NoteResponse>()
        .message::<NoteList>()
        .message::<Created>()
        .message::<LinksResponse>()
}

/// The notes a note refers to, and the notes that refer to it.
#[derive(Debug, Default, Serialize, Dto)]
pub struct LinksResponse {
    #[dto(tag = 1)]
    to: Vec<Uuid>,
    #[dto(tag = 2)]
    from: Vec<Uuid>,
}

impl From<Links> for LinksResponse {
    fn from(links: Links) -> Self {
        let ids = |ids: Vec<NoteId>| ids.iter().map(NoteId::as_uuid).collect();
        Self {
            to: ids(links.to),
            from: ids(links.from),
        }
    }
}

impl From<&Note> for NoteResponse {
    fn from(note: &Note) -> Self {
        Self {
            id: note.id().as_uuid(),
            title: note.title().to_string(),
            body: note.body().to_string(),
            archived: note.is_archived(),
        }
    }
}

/// The `TryFrom` **is** the input validation.
///
/// It is the one place where untrusted strings become domain types, and it fails with
/// a [`DomainError`] that the REST layer already knows how to turn into a 400. No
/// handler ever validates anything itself.
impl TryFrom<NoteRequest> for CreateNote {
    type Error = DomainError;

    fn try_from(dto: NoteRequest) -> Result<Self, Self::Error> {
        // Format rules first, from the derive; then the domain's own constructor,
        // which is what actually makes an invalid title unrepresentable.
        dto.validate()?;
        Ok(CreateNote {
            title: NoteTitle::new(dto.title)?,
            body: dto.body,
        })
    }
}

impl TryFrom<NoteRequest> for EditNote {
    type Error = DomainError;

    fn try_from(dto: NoteRequest) -> Result<Self, Self::Error> {
        let CreateNote { title, body } = dto.try_into()?;
        Ok(EditNote { title, body })
    }
}

async fn list(State(notes): State<Notes>, listing: Listing, cx: Ctx) -> ApiResult<Body<NoteList>> {
    let found = notes.list(&listing, &cx).await?;
    Ok(Body(NoteList {
        items: found.iter().map(NoteResponse::from).collect(),
    }))
}

async fn create(
    State(notes): State<Notes>,
    cx: Ctx,
    Body(dto): Body<NoteRequest>,
) -> ApiResult<(StatusCode, Body<Created>)> {
    let id = notes.create(dto.try_into()?, &cx).await?;
    Ok((StatusCode::CREATED, Body(Created { id: id.as_uuid() })))
}

async fn fetch(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<NoteResponse>>> {
    let note = notes.fetch(NoteId::from_uuid(id), &cx).await?;
    Ok(Versioned::new(
        note.version(),
        Body(NoteResponse::from(&*note)),
    ))
}

async fn update(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<NoteRequest>,
) -> ApiResult<StatusCode> {
    notes
        .edit(NoteId::from_uuid(id), dto.try_into()?, expected, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn archive(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    notes.archive(NoteId::from_uuid(id), &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
) -> ApiResult<Body<NoteResponse>> {
    let removed = notes.delete(NoteId::from_uuid(id), expected, &cx).await?;
    Ok(Body(NoteResponse::from(&removed)))
}

/// The body as it came, with its media type: an attachment is whatever the client sent.
async fn attach(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    cx: Ctx,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let mut file = Blob::new(body);
    if let Some(media) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        file = file.with_content_type(media);
    }
    notes.attach(NoteId::from_uuid(id), file, &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn attachment(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Response> {
    let file = notes.attachment(NoteId::from_uuid(id), &cx).await?;
    // A blob stored without a content type, or in a `file://` directory, which keeps none.
    let media = file
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();
    Ok(([(CONTENT_TYPE, media)], file.into_bytes()).into_response())
}

async fn link(
    State(notes): State<Notes>,
    Path((id, target)): Path<(Uuid, Uuid)>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    notes
        .link(NoteId::from_uuid(id), NoteId::from_uuid(target), &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unlink(
    State(notes): State<Notes>,
    Path((id, target)): Path<(Uuid, Uuid)>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    notes
        .unlink(NoteId::from_uuid(id), NoteId::from_uuid(target), &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn links(
    State(notes): State<Notes>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Body<LinksResponse>> {
    let links = notes.links(NoteId::from_uuid(id), &cx).await?;
    Ok(Body(links.into()))
}

/// The whole adapter, as one value. No trait to implement, nothing to erase.
///
/// With `streams`, `feed` is what the event streams follow (`JennyServer::feed`).
pub fn routes(
    notes: Notes,
    #[cfg(feature = "streams")] feed: std::sync::Arc<dyn jenny::port::EventFeed>,
) -> Routes {
    let routes = Routes::new("notes")
        .describe("Create, read, update, archive and delete notes, attach a file, link them")
        .label("kind", "crud")
        .get("/notes", list)
        .post("/notes", create)
        .get("/notes/{id}", fetch)
        .put("/notes/{id}", update)
        .delete("/notes/{id}", delete)
        .post("/notes/{id}/archive", archive)
        .get("/notes/{id}/attachment", attachment)
        .put("/notes/{id}/attachment", attach)
        .get("/notes/{id}/links", links)
        .put("/notes/{id}/links/{target}", link)
        .delete("/notes/{id}/links/{target}", unlink);
    #[cfg(feature = "websocket")]
    let routes = socket::routes(routes, &notes, feed.clone());
    #[cfg(feature = "streams")]
    let routes = streams::routes(routes, &notes, feed);
    routes.with_state(notes)
}

/// A note's WebSocket (see the module documentation).
#[cfg(feature = "websocket")]
mod socket {
    use std::sync::Arc;

    use async_trait::async_trait;
    use jenny::port::EventFeed;
    use jenny::rest::Routes;
    use jenny::rest::socket::{PathParams, Socket, SocketHandler, SocketSender};
    use jenny::streams::EventStream;
    use jenny::{Context, DomainError, DomainResult};
    use serde::Deserialize;
    use uuid::Uuid;

    use crate::application::Notes;
    use crate::domain::model::{NoteId, NoteTitle};

    /// What a client sends: rename the socket's note, `{ "title": "…" }`.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Rename {
        title: String,
    }

    /// Hands each message to the use case, which authorizes it: no gate sees a message.
    struct Renames(Notes);

    #[async_trait]
    impl SocketHandler<Rename> for Renames {
        async fn handle(
            &self,
            rename: Rename,
            cx: &Context,
            out: &SocketSender,
        ) -> DomainResult<()> {
            // The note of the route, `{id}`, which the handshake's loader found.
            let id = cx
                .get::<PathParams>()
                .and_then(|params| params.get("id"))
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(DomainError::not_found)?;
            self.0
                .rename(NoteId::from_uuid(id), NoteTitle::new(rename.title)?, cx)
                .await?;
            out.send(&serde_json::json!({ "renamed": id })).await
        }
    }

    pub(super) fn routes(
        routes: Routes<Notes>,
        notes: &Notes,
        feed: Arc<dyn EventFeed>,
    ) -> Routes<Notes> {
        let reader = notes.clone();
        routes.socket(
            "/notes/{id}/socket",
            Socket::new()
                .events(
                    EventStream::of(super::streams::NOTE_EVENTS)
                        .for_resource("id", move |id: String, cx: Context| {
                            let notes = reader.clone();
                            async move { super::streams::note(&notes, id, cx).await }
                        })
                        .feed(feed),
                )
                .on_message(Renames(notes.clone())),
        )
    }
}

/// The event streams (see the module documentation); the gRPC adapter serves the same
/// ones.
#[cfg(feature = "streams")]
pub(crate) mod streams {
    use std::sync::Arc;

    use jenny::port::EventFeed;
    use jenny::port::outbound::Resource;
    use jenny::rest::Routes;
    use jenny::streams::{EventStream, LiveResource};
    use jenny::{Context, DomainError, DomainResult};
    use uuid::Uuid;

    use crate::application::Notes;
    use crate::domain::model::{Note, NoteId};

    /// What a note's own stream carries. Only these ever reach the feed: nothing a
    /// client sends names a kind.
    pub(crate) const NOTE_EVENTS: [&str; 2] = ["note.updated", "note.archived"];
    /// What a scope's stream carries: its notes' creation too.
    const SCOPE_EVENTS: [&str; 3] = ["note.created", "note.updated", "note.archived"];

    pub(super) fn routes(
        routes: Routes<Notes>,
        notes: &Notes,
        feed: Arc<dyn EventFeed>,
    ) -> Routes<Notes> {
        let reader = notes.clone();
        routes
            .events(
                "/notes/{id}/events",
                EventStream::of(NOTE_EVENTS)
                    .for_resource("id", move |id: String, cx: Context| {
                        let notes = reader.clone();
                        async move { note(&notes, id, cx).await }
                    })
                    .feed(feed.clone()),
            )
            .events(
                "/notes/events",
                EventStream::of(SCOPE_EVENTS)
                    .within_scope()
                    .feed(feed.clone()),
            )
            .changes("/notes/{id}/changes", live(notes, feed))
    }

    /// A live note: its `note.updated` patches, from the version a client read on. The
    /// note's `edit` and `rename` announce them (`announcing_changes`).
    pub(crate) fn live(notes: &Notes, feed: Arc<dyn EventFeed>) -> LiveResource<Note> {
        let notes = notes.clone();
        LiveResource::<Note>::of("id", move |id: NoteId, cx: Context| {
            let notes = notes.clone();
            async move {
                let note = notes.fetch(id, &cx).await?;
                let resource =
                    Resource::new("Note", note.id()).within(Resource::new("Scope", note.scope()));
                Ok((note.version(), resource))
            }
        })
        .feed(feed)
    }

    /// The note as Cedar sees it, read through the use case: `Note::"<id>"`, in its scope.
    /// Its id is the one its events carry as their resource, so the stream follows them.
    pub(crate) async fn note(notes: &Notes, id: String, cx: Context) -> DomainResult<Resource> {
        let id = Uuid::parse_str(&id).map_err(|_| DomainError::not_found())?;
        let note = notes.fetch(NoteId::from_uuid(id), &cx).await?;
        Ok(Resource::new("Note", note.id()).within(Resource::new("Scope", note.scope())))
    }
}
