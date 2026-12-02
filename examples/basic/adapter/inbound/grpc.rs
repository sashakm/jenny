//! The gRPC driving adapter for notes (ADR-021): the same use cases as `rest`, over the
//! same DTOs where the shapes agree, and a few messages of its own where gRPC needs
//! them.
//!
//! It is mounted as `notes`, the name the REST routes have, on an adapter named
//! `my-notes`, as the REST one is: both are `Resource::"urn:my-notes:notes"` to Cedar, so
//! a policy on that resource, and the scopes in `entities.json`, cover both protocols.
//! Each method is an action of its own, `/notes.v1.Notes/Get` and so on, so a policy can
//! allow one and not another (see `policies/notes.cedar`), and a signed key can be minted
//! for single methods (`"actions": ["/notes.v1.Notes/Get"]`).
//!
//! gRPC has no conditional requests: where REST takes `If-Match`, `Update` takes the
//! version it read as a field, `expected_version`, which `Get` returns beside the note. A
//! mismatch is `FAILED_PRECONDITION`. A listing carries REST's filter syntax in string
//! fields, read by the same parser (`jenny::grpc::listing`).
//!
//! Try it with `grpcurl` once `server.endpoints.grpc_reflection.enabled` is on:
//!
//! ```sh
//! grpcurl -plaintext localhost:8000 list
//! grpcurl -plaintext -d '{"title": "Shopping"}' localhost:8000 notes.v1.Notes/Create
//! grpcurl -plaintext -d '{"filter": ["title:contains:Shop"]}' localhost:8000 notes.v1.Notes/List
//! ```

use jenny::grpc::{GrpcResult, GrpcRoutes, State};
use jenny::port::Version;
use jenny::{Context, Dto};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::adapter::inbound::rest::{Created, NoteList, NoteRequest, NoteResponse};
use crate::application::Notes;
use crate::application::command::EditNote;
use crate::domain::model::{NoteId, NoteTitle};

/// Which note.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct NoteRef {
    #[dto(tag = 1)]
    id: Uuid,
}

/// A note, with the version an `Update` names as `expected_version`.
#[derive(Debug, Default, Serialize, Dto)]
pub struct VersionedNote {
    #[dto(tag = 1)]
    note: NoteResponse,
    #[dto(tag = 2)]
    #[serde(with = "jenny::proto::json::int64")]
    version: u64,
}

/// A note's new contents, written only while the note is still at `expected_version`
/// when that is set: gRPC's `If-Match`.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct UpdateNote {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2, not_empty, max_len = 120)]
    title: String,
    /// Free text, empty when left out.
    #[dto(tag = 3, max_len = 10_000)]
    #[serde(default)]
    body: String,
    /// The version `Get` returned; left out, the update is unconditional.
    #[dto(tag = 4)]
    #[serde(default, with = "jenny::proto::json::int64")]
    expected_version: Option<u64>,
}

/// A page of notes, in REST's syntax: `sort` like `-title`, `filter` like
/// `archived:eq:false`; 0 leaves `page` and `page_size` at their defaults.
#[derive(Debug, Default, Deserialize, Serialize, Dto)]
pub struct ListNotes {
    #[dto(tag = 1)]
    #[serde(default)]
    page: u32,
    #[dto(tag = 2)]
    #[serde(default)]
    page_size: u32,
    #[dto(tag = 3)]
    #[serde(default)]
    sort: Vec<String>,
    #[dto(tag = 4)]
    #[serde(default)]
    filter: Vec<String>,
}

async fn get(
    State(notes): State<Notes>,
    cx: Context,
    request: NoteRef,
) -> GrpcResult<VersionedNote> {
    let note = notes.fetch(NoteId::from_uuid(request.id), &cx).await?;
    Ok(VersionedNote {
        note: NoteResponse::from(&*note),
        version: note.version().get(),
    })
}

async fn create(
    State(notes): State<Notes>,
    cx: Context,
    request: NoteRequest,
) -> GrpcResult<Created> {
    let id = notes.create(request.try_into()?, &cx).await?;
    Ok(Created::new(id.as_uuid()))
}

async fn update(
    State(notes): State<Notes>,
    cx: Context,
    request: UpdateNote,
) -> GrpcResult<VersionedNote> {
    let id = NoteId::from_uuid(request.id);
    let edit = EditNote {
        title: NoteTitle::new(request.title)?,
        body: request.body,
    };
    notes
        .edit(id, edit, request.expected_version.map(Version::new), &cx)
        .await?;
    get(State(notes), cx, NoteRef { id: id.as_uuid() }).await
}

async fn list(State(notes): State<Notes>, cx: Context, request: ListNotes) -> GrpcResult<NoteList> {
    let criteria = jenny::grpc::listing(
        request.page,
        request.page_size,
        &request.sort,
        &request.filter,
    )?;
    let found = notes.list(&criteria, &cx).await?;
    Ok(NoteList::new(
        found.iter().map(NoteResponse::from).collect(),
    ))
}

/// The notes service's methods, before they are given the use cases. Its messages are
/// registered in [`contract`].
pub fn methods() -> GrpcRoutes<Notes> {
    GrpcRoutes::service("notes.v1.Notes")
        .describe("Notes over gRPC: the use cases the REST routes call.")
        .unary("Get", get)
        .unary("Create", create)
        .unary("Update", update)
        .unary("List", list)
}

/// The notes service, ready to mount.
pub fn service(notes: Notes) -> GrpcRoutes {
    methods().with_state(notes)
}

/// The `notes.v1` package: the REST DTOs and gRPC's own messages. The adapter adds the
/// service when it is mounted.
pub fn contract() -> jenny::proto::ProtoContract {
    crate::adapter::inbound::rest::contract()
        .message::<NoteRef>()
        .message::<VersionedNote>()
        .message::<UpdateNote>()
        .message::<ListNotes>()
}
