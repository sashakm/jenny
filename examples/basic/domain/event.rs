//! What happened. Definitions only — nothing here knows about a bus.
//!
//! Events derive `Serialize`: what they carry *is* their published contract, so the
//! encoding belongs with the definition rather than in a mapping one ring out.

use jenny::DomainEvent;
use jenny::domain::ScopeId;
use serde::Serialize;

use super::model::{NoteId, NoteTitle};

/// A note was created. Published as `note.created`, the name derived from the type.
///
/// `resource` and `scopes` say what it is about and where (ADR-022): they travel as the
/// `event-resource` and `event-scopes` headers, which event streams filter on. The scope
/// is not part of the payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(resource = id, scopes = scope)]
pub struct NoteCreated {
    pub id: NoteId,
    pub title: NoteTitle,
    #[serde(skip)]
    pub scope: ScopeId,
}

/// A note was archived.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(resource = id, scopes = scope)]
pub struct NoteArchived {
    pub id: NoteId,
    #[serde(skip)]
    pub scope: ScopeId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::notes_scope;

    #[test]
    fn events_name_themselves_in_past_tense() {
        let created = NoteCreated {
            id: NoteId::generate(),
            title: NoteTitle::new("Shopping").unwrap(),
            scope: notes_scope(),
        };
        assert_eq!(created.name(), "note.created");
        let archived = NoteArchived {
            id: created.id,
            scope: notes_scope(),
        };
        assert_eq!(archived.name(), "note.archived");
    }

    #[test]
    fn an_event_carries_its_fields_on_the_wire() {
        let id = NoteId::generate();
        let created = NoteCreated {
            id,
            title: NoteTitle::new("Shopping").unwrap(),
            scope: notes_scope(),
        };
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            serde_json::json!({ "id": id.as_uuid(), "title": "Shopping" })
        );
    }
}
