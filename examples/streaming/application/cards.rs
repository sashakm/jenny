//! The card use cases.
//!
//! None of them knows that anything streams. Each write raises its events with the write
//! (`raising`), and the ones that change a card also announce what changed
//! (`announcing_changes`): that `card.updated` is what a live card patches itself with.

use std::sync::Arc;

use jenny::domain::{Check, Filter, Ordering, Sort};
use jenny::port::outbound::{AccessRequest, Resource};
use jenny::{
    Context, Criteria, DomainError, DomainResult, Events, Loaded, StoreExt, Version, use_cases,
};

use crate::domain::model::{Assignee, BoardId, Card, CardId, CardTitle, Column};
use crate::domain::port::CardStore;

/// The Cedar action a move asks about, on `Card::"<id>"` within `Board::"<board>"`.
pub const MOVE_CARD: &str = "move-card";

/// A card to put on a board.
pub struct CreateCard {
    pub board: BoardId,
    pub title: CardTitle,
    pub column: Column,
    pub position: u32,
}

/// Where a card goes.
pub struct MoveCard {
    pub card: CardId,
    pub column: Column,
    pub position: u32,
    /// The board the caller is looking at, when it is one: a board's WebSocket moves
    /// that board's cards only.
    pub on_board: Option<BoardId>,
}

/// Everything the service does with cards. Cheap to clone.
#[derive(Clone)]
pub struct Cards {
    store: Arc<CardStore>,
    events: Events,
}

/// A card as Cedar sees it: `Card::"<id>"`, within its board.
pub fn card_resource(card: &Card) -> Resource {
    Resource::new("Card", card.id().to_string()).within(board_resource(card.board()))
}

/// A board as Cedar sees it: `Board::"<id>"`.
pub fn board_resource(board: &BoardId) -> Resource {
    Resource::new("Board", board.as_str())
}

#[use_cases]
impl Cards {
    pub fn new(store: Arc<CardStore>, events: Events) -> Self {
        Self { store, events }
    }

    /// A board's cards, by column name (`doing`, `done`, `todo`) and position, so a client
    /// lays the columns out itself: what a client reads first, and again
    /// after a stream told it to (`reset`).
    pub async fn board(&self, board: BoardId, _cx: &Context) -> DomainResult<Vec<Card>> {
        let criteria = Criteria::new()
            .with_filter(Filter::new("board", Check::Eq, board.as_str())?)
            .with_sort(Sort::new("column", Ordering::Asc)?)
            .with_sort(Sort::new("position", Ordering::Asc)?);
        self.store.list(&criteria).await
    }

    pub async fn create(&self, cmd: CreateCard, cx: &Context) -> DomainResult<CardId> {
        let (card, created) = Card::create(cmd.board, cmd.title, cmd.column, cmd.position);
        let card = self
            .store
            .add(card, created)
            .raising(&self.events, cx)
            .await?;
        Ok(card.id())
    }

    /// The card and the version it was read at: a live card's patches start there.
    pub async fn fetch(&self, id: CardId, _cx: &Context) -> DomainResult<Loaded<Card>> {
        self.store.load(&id).await
    }

    /// Move a card, from `POST /api/cards/{id}/move` or a board's WebSocket.
    ///
    /// No HTTP gate sees a WebSocket message, only the handshake, so this use case asks
    /// Cedar itself, about [`MOVE_CARD`] on the card, with the caller's context: over
    /// REST that is the request's, over a socket the handshake's (ADR-022). With
    /// `expected` (an `If-Match`), only the card at that version moves.
    pub async fn move_card(
        &self,
        cmd: MoveCard,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Card>> {
        let card = self.store.load(&cmd.card).await?;
        // First, so a caller who may not move the card learns nothing about it.
        cx.authorize(&AccessRequest::new(MOVE_CARD, card_resource(&card)))
            .await?;
        if let Some(board) = &cmd.on_board
            && card.board() != board
        {
            return Err(DomainError::invalid(format!(
                "card {} is not on board `{board}`",
                cmd.card
            )));
        }
        let changed = self
            .store
            .change(&cmd.card, |card| Ok(card.move_to(cmd.column, cmd.position)))
            .expecting(expected.or(Some(card.version())))
            .raising(&self.events, cx)
            .announcing_changes()
            .await?;
        Ok(changed.aggregate)
    }

    /// Give a card to someone, or to no one: raises `card.assigned`, which no board
    /// stream sends, and the `card.updated` a live card shows.
    pub async fn assign(
        &self,
        id: CardId,
        assignee: Option<Assignee>,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Card>> {
        let changed = self
            .store
            .change(&id, |card| Ok(card.assign(assignee)))
            .expecting(expected)
            .raising(&self.events, cx)
            .announcing_changes()
            .await?;
        Ok(changed.aggregate)
    }
}
