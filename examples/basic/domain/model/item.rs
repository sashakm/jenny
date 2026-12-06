//! The Item aggregate. Invariants live in the types.
//!
//! The aggregate and its value objects derive serde, which is what lets any store
//! persist it without mapping code. The invariants survive that: the name deserialises
//! through its constructor, so a stored blank name fails to load instead of becoming a
//! Item the domain would never have built.

use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::event::item::ItemCreated;

/// An Item's identity. A newtype rather than a bare `Uuid`, so it can
/// never be passed where some other id was meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(Uuid);

impl ItemId {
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

impl std::fmt::Display for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An Item's name, guaranteed non-empty and bounded.
///
/// "Make illegal states unrepresentable" at work: because the only way to obtain one is
/// through [`new`](ItemName::new), no code downstream ever has to
/// re-check whether a name is blank. The check happens once, and the type carries the
/// proof afterwards — including on the way back from storage, because serde goes
/// through `TryFrom<String>` too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ItemName(String);

impl ItemName {
    pub const MAX_LEN: usize = 120;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::invalid("name must not be empty"));
        }
        if trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "name must be at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ItemName {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<ItemName> for String {
    fn from(name: ItemName) -> Self {
        name.0
    }
}

impl std::fmt::Display for ItemName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The aggregate.
///
/// State changes go through methods that enforce the rules and hand back the event they
/// raised. The aggregate does not publish anything — raising and publishing are separate
/// jobs. The use case hands what was raised to the write that persists the change, which
/// publishes it with the write, in one transaction where it can.
///
/// `#[derive(Aggregate)]` makes `id` its identity, which is all a store needs to know.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Item {
    id: ItemId,
    name: ItemName,
    archived: bool,
}

impl Item {
    /// Create one, returning it together with the event that says so.
    pub fn create(name: ItemName) -> (Self, ItemCreated) {
        let entity = Self {
            id: ItemId::generate(),
            name,
            archived: false,
        };
        let event = ItemCreated {
            id: entity.id,
            name: entity.name.clone(),
        };
        (entity, event)
    }

    pub fn id(&self) -> ItemId {
        self.id
    }

    pub fn name(&self) -> &ItemName {
        &self.name
    }

    pub fn is_archived(&self) -> bool {
        self.archived
    }

    /// Rename. Archived entities are immutable.
    pub fn rename(&mut self, name: ItemName) -> DomainResult<()> {
        if self.archived {
            return Err(DomainError::conflict("an archived item cannot be edited"));
        }
        self.name = name;
        Ok(())
    }

    /// Archive. Archiving twice is a conflict, not a silent no-op — the caller asked for
    /// a state change that cannot happen, and deserves to hear about it.
    pub fn archive(&mut self) -> DomainResult<()> {
        if self.archived {
            return Err(DomainError::conflict("item is already archived"));
        }
        self.archived = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(raw: &str) -> ItemName {
        ItemName::new(raw).unwrap()
    }

    #[test]
    fn a_name_must_carry_something() {
        assert!(ItemName::new("").is_err());
        assert!(ItemName::new("   ").is_err());
    }

    #[test]
    fn a_name_is_trimmed_and_bounded() {
        assert_eq!(name("  hello  ").as_str(), "hello");
        assert!(ItemName::new("x".repeat(ItemName::MAX_LEN)).is_ok());
        assert!(ItemName::new("x".repeat(ItemName::MAX_LEN + 1)).is_err());
    }

    #[test]
    fn creating_raises_the_matching_event() {
        let (entity, event) = Item::create(name("first"));
        assert_eq!(event.id, entity.id());
        assert_eq!(event.name.as_str(), "first");
        assert!(!entity.is_archived());
    }

    #[test]
    fn archiving_twice_is_a_conflict() {
        let (mut entity, _) = Item::create(name("first"));
        entity.archive().unwrap();
        assert!(entity.is_archived());
        assert!(matches!(
            entity.archive().unwrap_err(),
            DomainError::Conflict { .. }
        ));
    }

    #[test]
    fn a_stored_entity_with_a_blank_name_does_not_load() {
        let stored = serde_json::json!({
            "id": ItemId::generate(),
            "name": "   ",
            "archived": false,
        });
        let err = serde_json::from_value::<Item>(stored).unwrap_err();
        assert!(err.to_string().contains("name must not be empty"), "{err}");
    }

    #[test]
    fn an_archived_entity_cannot_be_renamed() {
        let (mut entity, _) = Item::create(name("first"));
        entity.rename(name("second")).unwrap();
        assert_eq!(entity.name().as_str(), "second");

        entity.archive().unwrap();
        assert!(matches!(
            entity.rename(name("third")).unwrap_err(),
            DomainError::Conflict { .. }
        ));
    }
}
