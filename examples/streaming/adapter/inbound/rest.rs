//! HTTP in: the board's REST routes, and its streams as Server-Sent Events.
//!
//! - `GET /boards/{id}/cards`, `POST /boards/{id}/cards`: a board's cards, and a new one;
//! - `GET /cards/{id}`: a card, with its version as `ETag`;
//! - `POST /cards/{id}/move`, `PUT /cards/{id}/assignee`: changes, with an optional
//!   `If-Match`;
//! - `GET /boards/{id}/events`: the board's events (`streams::board_events`), as SSE;
//! - `GET /cards/{id}/live`: a live card (`streams::live_card`), as SSE patches from
//!   `Last-Event-ID: <version>` or `?since=<version>` on;
//! - `GET /boards/{id}/ws`: the board's WebSocket (`socket`).

use std::sync::Arc;

use axum::extract::{Path, State};
use jenny::port::EventFeed;
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Routes, StatusCode, Versioned};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::cards::{Cards, CreateCard, MoveCard};
use crate::domain::model::{Assignee, BoardId, Card, CardId, CardTitle, Column};

use super::{socket, streams};

/// A new card: `{ "title": "Write the post", "column": "todo" }`.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct CardRequest {
    #[dto(tag = 1, not_empty, max_len = 120, example = "Write the post")]
    title: String,
    /// `todo`, `doing` or `done`.
    #[dto(tag = 2, example = "todo")]
    column: String,
    #[dto(tag = 3)]
    #[serde(default)]
    position: u32,
}

/// Where a card goes: `{ "column": "doing", "position": 0 }`.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct MoveRequest {
    #[dto(tag = 1, example = "doing")]
    column: String,
    #[dto(tag = 2)]
    #[serde(default)]
    position: u32,
}

/// Who a card is for: `{ "assignee": "ada" }`, or `null` for no one.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct AssignRequest {
    #[dto(tag = 1)]
    #[serde(default)]
    assignee: Option<String>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct CardResponse {
    #[dto(tag = 1)]
    id: Uuid,
    #[dto(tag = 2)]
    board: String,
    #[dto(tag = 3)]
    title: String,
    #[dto(tag = 4)]
    column: String,
    #[dto(tag = 5)]
    position: u32,
    #[dto(tag = 6)]
    assignee: Option<String>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct CardList {
    #[dto(tag = 1)]
    items: Vec<CardResponse>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct Created {
    #[dto(tag = 1)]
    id: Uuid,
}

impl From<&Card> for CardResponse {
    fn from(card: &Card) -> Self {
        Self {
            id: card.id().as_uuid(),
            board: card.board().to_string(),
            title: card.title().as_str().to_string(),
            column: card.column().as_str().to_string(),
            position: card.position(),
            assignee: card.assignee().map(|a| a.as_str().to_string()),
        }
    }
}

impl MoveRequest {
    fn into_command(self, card: CardId) -> Result<MoveCard, DomainError> {
        self.validate()?;
        Ok(MoveCard {
            card,
            column: Column::parse(&self.column)?,
            position: self.position,
            on_board: None,
        })
    }
}

async fn board(
    State(cards): State<Cards>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Body<CardList>> {
    let found = cards.board(BoardId::new(id)?, &cx).await?;
    Ok(Body(CardList {
        items: found.iter().map(CardResponse::from).collect(),
    }))
}

async fn create(
    State(cards): State<Cards>,
    Path(id): Path<String>,
    cx: Ctx,
    Body(dto): Body<CardRequest>,
) -> ApiResult<(StatusCode, Body<Created>)> {
    dto.validate().map_err(DomainError::from)?;
    let cmd = CreateCard {
        board: BoardId::new(id)?,
        title: CardTitle::new(dto.title)?,
        column: Column::parse(&dto.column)?,
        position: dto.position,
    };
    let id = cards.create(cmd, &cx).await?;
    Ok((StatusCode::CREATED, Body(Created { id: id.as_uuid() })))
}

async fn fetch(
    State(cards): State<Cards>,
    Path(id): Path<Uuid>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<CardResponse>>> {
    let card = cards.fetch(CardId::from_uuid(id), &cx).await?;
    Ok(Versioned::new(
        card.version(),
        Body(CardResponse::from(&*card)),
    ))
}

async fn move_card(
    State(cards): State<Cards>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<MoveRequest>,
) -> ApiResult<Versioned<Body<CardResponse>>> {
    let cmd = dto.into_command(CardId::from_uuid(id))?;
    let card = cards.move_card(cmd, expected, &cx).await?;
    Ok(Versioned::new(
        card.version(),
        Body(CardResponse::from(&*card)),
    ))
}

async fn assign(
    State(cards): State<Cards>,
    Path(id): Path<Uuid>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<AssignRequest>,
) -> ApiResult<Versioned<Body<CardResponse>>> {
    let assignee = dto.assignee.map(Assignee::new).transpose()?;
    let card = cards
        .assign(CardId::from_uuid(id), assignee, expected, &cx)
        .await?;
    Ok(Versioned::new(
        card.version(),
        Body(CardResponse::from(&*card)),
    ))
}

/// The whole REST adapter, streams included. `feed` is the server's (`JennyServer::feed`).
pub fn routes(cards: Cards, feed: Arc<dyn EventFeed>) -> Routes {
    Routes::new("cards")
        .describe("A board of cards, and its changes as they happen")
        .get("/boards/{id}/cards", board)
        .post("/boards/{id}/cards", create)
        .get("/cards/{id}", fetch)
        .post("/cards/{id}/move", move_card)
        .put("/cards/{id}/assignee", assign)
        .events("/boards/{id}/events", streams::board_events(feed.clone()))
        .changes("/cards/{id}/live", streams::live_card(&cards, feed.clone()))
        .socket("/boards/{id}/ws", socket::board(&cards, feed))
        .with_state(cards)
}

/// The `boards.v1` messages these routes read and write, with `protobuf` (ADR-021).
pub fn contract() -> jenny::proto::ProtoContract {
    jenny::proto::ProtoContract::new("boards.v1")
        .message::<CardRequest>()
        .message::<MoveRequest>()
        .message::<AssignRequest>()
        .message::<CardResponse>()
        .message::<CardList>()
        .message::<Created>()
}
