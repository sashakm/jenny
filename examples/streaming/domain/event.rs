//! What happened to a card. Definitions only: nothing here knows about a bus or a stream.
//!
//! Each event names the board it happened on as its `resource` (ADR-022): it travels as
//! the `event-resource` header, and a board's stream follows the events whose resource
//! is that board. The `card.updated` a change announces (`announcing_changes`) is about
//! the card itself, so a live card follows it instead.

use jenny::DomainEvent;
use serde::Serialize;

use super::model::{Assignee, BoardId, CardId, CardTitle, Column};

/// A card was put on a board. Published as `card.created`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(resource = board)]
pub struct CardCreated {
    pub card: CardId,
    pub board: BoardId,
    pub title: CardTitle,
    pub column: Column,
    pub position: u32,
}

/// A card went to another column or place. Published as `card.moved`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(resource = board)]
pub struct CardMoved {
    pub card: CardId,
    pub board: BoardId,
    pub from: Column,
    pub column: Column,
    pub position: u32,
}

/// Someone was made responsible for a card, or no one is any more. Published as
/// `card.assigned`.
///
/// It is about the board too, and no board stream lists it: it names a person, and is
/// meant for a notification service, not for everyone watching the board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(resource = board)]
pub struct CardAssigned {
    pub card: CardId,
    pub board: BoardId,
    pub assignee: Option<Assignee>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_name_themselves_and_the_board_they_are_about() {
        let board = BoardId::new("launch").unwrap();
        let moved = CardMoved {
            card: CardId::generate(),
            board: board.clone(),
            from: Column::Todo,
            column: Column::Doing,
            position: 0,
        };
        assert_eq!(moved.name(), "card.moved");
        assert_eq!(moved.resource().as_deref(), Some("launch"));
        let assigned = CardAssigned {
            card: moved.card,
            board,
            assignee: None,
        };
        assert_eq!(assigned.name(), "card.assigned");
        assert_eq!(assigned.resource().as_deref(), Some("launch"));
    }
}
