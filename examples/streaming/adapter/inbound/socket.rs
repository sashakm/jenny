//! A board's WebSocket, `GET /boards/{id}/ws`: the board's events arrive as text frames,
//! and the client moves cards by sending `{ "card": "<id>", "column": "doing",
//! "position": 0 }`.
//!
//! The handshake passes the gate and the same `subscribe` check as the board's SSE
//! stream (`streams::board_events`), and its `Context` is kept for the connection. After
//! it, no gate sees a message: each one goes to the same `move_card` use case as
//! `POST /cards/{id}/move`, which asks Cedar with that context. A move the caller may not
//! make is answered `{ "error": <problem> }`, and the socket stays open.

use std::sync::Arc;

use jenny::Context;
use jenny::port::EventFeed;
use jenny::rest::socket::{PathParams, Socket, SocketSender};
use jenny::{DomainError, DomainResult};
use serde::Deserialize;
use uuid::Uuid;

use crate::application::cards::{Cards, MoveCard};
use crate::domain::model::{BoardId, CardId, Column};

use super::streams;

/// What a client sends: move one of the board's cards.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    card: Uuid,
    column: String,
    #[serde(default)]
    position: u32,
}

/// The socket: the board's events out, moves in.
pub fn board(cards: &Cards, feed: Arc<dyn EventFeed>) -> Socket {
    let cards = cards.clone();
    Socket::new()
        .events(streams::board_events(feed))
        .on_message(move |message: Move, cx: Arc<Context>, out: SocketSender| {
            let cards = cards.clone();
            async move {
                let board = socket_board(&cx)?;
                let cmd = MoveCard {
                    card: CardId::from_uuid(message.card),
                    column: Column::parse(&message.column)?,
                    position: message.position,
                    on_board: Some(board),
                };
                let card = cards.move_card(cmd, None, &cx).await?;
                out.send(&serde_json::json!({
                    "moved": message.card,
                    "version": card.version().get(),
                }))
                .await
            }
        })
}

/// The board of the route, `{id}`, which the handshake's loader accepted.
fn socket_board(cx: &Context) -> DomainResult<BoardId> {
    let id = cx
        .get::<PathParams>()
        .and_then(|params| params.get("id"))
        .ok_or_else(DomainError::not_found)?;
    BoardId::new(id)
}
