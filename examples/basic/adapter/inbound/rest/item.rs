//! The REST driving adapter for items.
//!
//! Everything HTTP-shaped lives here and nowhere else: the DTOs, the conversions into
//! domain commands, and the status codes. `Body` reads and writes JSON. The DTOs going
//! out derive `Dto` like those coming in, and a list or an id is wrapped in one; every
//! field has a `#[dto(tag = n)]` and every DTO a `Default`, so turning on jenny's
//! `protobuf` feature, which makes `Body` speak binary protobuf too, changes no handler:
//! the tags are the protobuf contract's field numbers (ADR-021), and must never be
//! reused. Each handler is a few lines — extract,
//! convert, call — because anything longer would be business logic in the wrong ring.
//!
//! There is no PATCH handler, and the adapter still answers PATCH: it accepts JSON
//! Patch, so it derives one from `fetch` and `rename`. `fetch` sends the version as an
//! `ETag` and `rename` takes `If-Match`, so a patch fails with 412 instead of
//! overwriting a change made in between. The request DTO accepts the whole response
//! shape, ignoring what it does not take, so a patch applies to exactly what a client
//! read — and one that tries to change an ignored field is refused with 422.

use axum::extract::{Path, State};
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Listing, Routes, StatusCode, Versioned};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::item::{CreateItem, Items, RenameItem};
use crate::domain::model::item::Item;
use crate::domain::model::item::ItemId;
use crate::domain::model::item::ItemName;

/// An item to create or replace.
///
/// An adapter's type, never the domain's: it converts into a command, and whichever
/// protocol it arrived by is forgotten there.
///
/// `#[derive(Dto)]` turns these attributes into a `Validate` impl and, with the
/// `openapi` feature, the matching schema. One place to change a bound, and the
/// documentation cannot drift from what the code enforces.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct ItemRequest {
    #[dto(tag = 1, not_empty, max_len = 120, example = "first")]
    name: String,
}

/// What this protocol returns.
#[derive(Debug, Default, Serialize, Dto)]
pub struct ItemResponse {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2)]
    name: String,
    #[dto(tag = 3)]
    archived: bool,
}

/// A page of items: an object rather than a bare array, so it can grow fields
/// (and be a protobuf message, which cannot be an array).
#[derive(Debug, Default, Serialize, Dto)]
pub struct ItemList {
    #[dto(tag = 1)]
    items: Vec<ItemResponse>,
}

/// The id of an item just created.
#[derive(Debug, Default, Serialize, Dto)]
pub struct ItemCreated {
    #[dto(tag = 1)]
    id: Uuid,
}

impl From<&Item> for ItemResponse {
    fn from(entity: &Item) -> Self {
        Self {
            id: entity.id().as_uuid(),
            name: entity.name().to_string(),
            archived: entity.is_archived(),
        }
    }
}

/// The `TryFrom` **is** the input validation.
///
/// The one place where untrusted strings become domain types. It fails with a
/// [`DomainError`], which the REST layer already knows how to turn into a 400, so no
/// handler validates anything itself.
impl TryFrom<ItemRequest> for CreateItem {
    type Error = DomainError;

    fn try_from(dto: ItemRequest) -> Result<Self, Self::Error> {
        // Format rules first, from the derive; then the domain's own constructor, which
        // is what actually makes an invalid name unrepresentable.
        dto.validate()?;
        Ok(CreateItem {
            name: ItemName::new(dto.name)?,
        })
    }
}

impl TryFrom<ItemRequest> for RenameItem {
    type Error = DomainError;

    fn try_from(dto: ItemRequest) -> Result<Self, Self::Error> {
        let CreateItem { name } = dto.try_into()?;
        Ok(RenameItem { name })
    }
}

async fn list(
    State(service): State<Items>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<ItemList>> {
    let found = service.list(&listing, &cx).await?;
    Ok(Body(ItemList {
        items: found.iter().map(ItemResponse::from).collect(),
    }))
}

async fn create(
    State(service): State<Items>,
    cx: Ctx,
    Body(dto): Body<ItemRequest>,
) -> ApiResult<(StatusCode, Body<ItemCreated>)> {
    let id = service.create(dto.try_into()?, &cx).await?;
    Ok((StatusCode::CREATED, Body(ItemCreated { id: id.as_uuid() })))
}

async fn fetch(
    State(service): State<Items>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<ItemResponse>>> {
    let entity = service.fetch(ItemId::from_uuid(id), &cx).await?;
    Ok(Versioned::new(
        entity.version(),
        Body(ItemResponse::from(&*entity)),
    ))
}

async fn rename(
    State(service): State<Items>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<ItemRequest>,
) -> ApiResult<StatusCode> {
    service
        .rename(ItemId::from_uuid(id), dto.try_into()?, expected, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn archive(
    State(service): State<Items>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    service.archive(ItemId::from_uuid(id), &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(
    State(service): State<Items>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
) -> ApiResult<Body<ItemResponse>> {
    let removed = service.delete(ItemId::from_uuid(id), expected, &cx).await?;
    Ok(Body(ItemResponse::from(&removed)))
}

/// The whole adapter, as one value. No trait to implement, nothing to erase.
pub fn routes(service: Items) -> Routes {
    Routes::new("items")
        .describe("Create, read, rename, archive and delete items")
        .label("kind", "crud")
        .get("/items", list)
        .post("/items", create)
        .get("/items/{id}", fetch)
        .put("/items/{id}", rename)
        .delete("/items/{id}", delete)
        .post("/items/{id}/archive", archive)
        .with_state(service)
}
