//! A card on a board, and the value objects it is made of. Invariants live in the types:
//! each value object deserialises through its constructor, so a stored value that breaks
//! one fails to load.

use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::event::{CardAssigned, CardCreated, CardMoved};

/// A board's id, such as `launch`: lower-case ASCII letters, digits and `-`, starting
/// with a letter, at most [`MAX_LEN`](Self::MAX_LEN) characters.
///
/// There is no board aggregate: a board is the cards that name it. Its id is what the
/// board's events carry as their resource, and `Board::"<id>"` to Cedar.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BoardId(String);

impl BoardId {
    pub const MAX_LEN: usize = 40;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let well_formed = raw.len() <= Self::MAX_LEN
            && raw.starts_with(|c: char| c.is_ascii_lowercase())
            && raw
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !well_formed {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not a board id: use lower-case letters, digits and `-`, \
                 starting with a letter, at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BoardId {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<BoardId> for String {
    fn from(id: BoardId) -> Self {
        id.0
    }
}

impl std::fmt::Display for BoardId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A card's identity. Never reused, so a live card's versions always belong to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CardId(Uuid);

impl CardId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for CardId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The id a path names: a live card's (`LiveResource::<Card>`).
impl std::str::FromStr for CardId {
    type Err = uuid::Error;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(id).map(Self)
    }
}

/// What a card says: not blank, at most [`MAX_LEN`](Self::MAX_LEN) characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CardTitle(String);

impl CardTitle {
    pub const MAX_LEN: usize = 120;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::invalid("a card's title cannot be blank"));
        }
        if trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a card's title is at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CardTitle {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<CardTitle> for String {
    fn from(title: CardTitle) -> Self {
        title.0
    }
}

/// Who a card is assigned to: a name, not blank, at most [`MAX_LEN`](Self::MAX_LEN)
/// characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Assignee(String);

impl Assignee {
    pub const MAX_LEN: usize = 64;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "an assignee is a name of 1 to {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Assignee {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Assignee> for String {
    fn from(assignee: Assignee) -> Self {
        assignee.0
    }
}

/// The columns of every board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Column {
    Todo,
    Doing,
    Done,
}

impl Column {
    pub fn parse(raw: &str) -> DomainResult<Self> {
        match raw {
            "todo" => Ok(Self::Todo),
            "doing" => Ok(Self::Doing),
            "done" => Ok(Self::Done),
            _ => Err(DomainError::invalid(format!(
                "`{raw}` is not a column: todo, doing or done"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Doing => "doing",
            Self::Done => "done",
        }
    }
}

/// The aggregate: one card, stored as one key of the bucket under its id.
///
/// Its changes are announced as `card.updated` with what changed as a JSON Patch
/// (`announcing_changes`), which is what a live card streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Card {
    id: CardId,
    board: BoardId,
    title: CardTitle,
    column: Column,
    position: u32,
    assignee: Option<Assignee>,
}

impl Card {
    /// A new card on `board`, with the event that says so.
    pub fn create(
        board: BoardId,
        title: CardTitle,
        column: Column,
        position: u32,
    ) -> (Self, CardCreated) {
        let card = Self {
            id: CardId::generate(),
            board,
            title,
            column,
            position,
            assignee: None,
        };
        let created = CardCreated {
            card: card.id,
            board: card.board.clone(),
            title: card.title.clone(),
            column: card.column,
            position: card.position,
        };
        (card, created)
    }

    pub fn id(&self) -> CardId {
        self.id
    }

    pub fn board(&self) -> &BoardId {
        &self.board
    }

    pub fn title(&self) -> &CardTitle {
        &self.title
    }

    pub fn column(&self) -> Column {
        self.column
    }

    pub fn position(&self) -> u32 {
        self.position
    }

    pub fn assignee(&self) -> Option<&Assignee> {
        self.assignee.as_ref()
    }

    /// Move the card. Where it already is, nothing happens and nothing is raised.
    pub fn move_to(&mut self, column: Column, position: u32) -> Option<CardMoved> {
        if (self.column, self.position) == (column, position) {
            return None;
        }
        let from = self.column;
        self.column = column;
        self.position = position;
        Some(CardMoved {
            card: self.id,
            board: self.board.clone(),
            from,
            column,
            position,
        })
    }

    /// Give the card to someone, or to no one. The same again raises nothing.
    pub fn assign(&mut self, assignee: Option<Assignee>) -> Option<CardAssigned> {
        if self.assignee == assignee {
            return None;
        }
        self.assignee = assignee;
        Some(CardAssigned {
            card: self.id,
            board: self.board.clone(),
            assignee: self.assignee.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> Card {
        Card::create(
            BoardId::new("launch").unwrap(),
            CardTitle::new("Write the post").unwrap(),
            Column::Todo,
            0,
        )
        .0
    }

    #[test]
    fn value_objects_refuse_what_breaks_them_also_when_stored() {
        assert!(BoardId::new("Launch").is_err());
        assert!(BoardId::new("1st").is_err());
        assert!(BoardId::new("a".repeat(41)).is_err());
        assert!(CardTitle::new("  ").is_err());
        assert!(Assignee::new("").is_err());
        assert!(Column::parse("later").is_err());
        let stored = serde_json::json!({
            "id": Uuid::new_v4(), "board": "launch", "title": " ", "column": "todo",
            "position": 0, "assignee": null
        });
        assert!(serde_json::from_value::<Card>(stored).is_err());
    }

    #[test]
    fn a_move_says_where_from_and_a_move_to_the_same_place_says_nothing() {
        let mut card = card();
        let moved = card.move_to(Column::Doing, 2).unwrap();
        assert_eq!(
            (moved.from, moved.column, moved.position),
            (Column::Todo, Column::Doing, 2)
        );
        assert_eq!(card.column(), Column::Doing);
        assert!(card.move_to(Column::Doing, 2).is_none());
    }

    #[test]
    fn assigning_the_same_person_again_says_nothing() {
        let mut card = card();
        let ada = Assignee::new("ada").unwrap();
        assert!(card.assign(Some(ada.clone())).is_some());
        assert!(card.assign(Some(ada)).is_none());
        assert_eq!(card.assign(None).unwrap().assignee, None);
    }
}
