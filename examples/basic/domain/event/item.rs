//! What happened to an Item. Definitions only — nothing here knows about
//! a bus.
//!
//! Events derive `Serialize`: what they carry *is* their published contract, so the
//! encoding belongs with the definition.

use jenny::DomainEvent;
use serde::Serialize;

use crate::domain::model::item::ItemId;
use crate::domain::model::item::ItemName;

/// An Item was created. Published as `item.created`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "item.created")]
pub struct ItemCreated {
    pub id: ItemId,
    pub name: ItemName,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_name_themselves_in_past_tense() {
        let event = ItemCreated {
            id: ItemId::generate(),
            name: ItemName::new("first").unwrap(),
        };
        assert_eq!(event.name(), "item.created");
    }
}
