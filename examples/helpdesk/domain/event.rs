//! What happened to a ticket. Definitions only: nothing here knows about an outbox, a
//! bus or a JetStream stream.
//!
//! Each event names its ticket as its `resource` and its team as its scope (ADR-022), so
//! they travel as the `event-resource` and `event-scopes` headers.

use jenny::DomainEvent;
use jenny::domain::ScopeId;
use serde::{Deserialize, Serialize};

use super::model::ticket::{Priority, Subject, TicketId};

/// Why a ticket was escalated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EscalationReason {
    /// An agent asked for help.
    Agent,
    /// Its first answer was overdue, and the SLA task escalated it.
    Sla,
}

impl EscalationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EscalationReason::Agent => "agent",
            EscalationReason::Sla => "sla",
        }
    }
}

/// A ticket was opened. Published as `ticket.opened`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "ticket.opened", resource = id, scopes = team)]
pub struct TicketOpened {
    pub id: TicketId,
    pub team: ScopeId,
    pub priority: Priority,
    pub subject: Subject,
}

/// Someone wrote in a ticket's conversation. Published as `ticket.commented`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "ticket.commented", resource = id, scopes = team)]
pub struct TicketCommented {
    pub id: TicketId,
    pub team: ScopeId,
    pub author: String,
}

// ANCHOR: escalated
/// A ticket went to someone more senior. Published as `ticket.escalated`; the
/// notification consumer (`adapter/inbound/events.rs`) reads it back from JetStream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "ticket.escalated", resource = id, scopes = team)]
pub struct TicketEscalated {
    pub id: TicketId,
    pub team: ScopeId,
    pub priority: Priority,
    pub reason: EscalationReason,
}
// ANCHOR_END: escalated

/// A ticket was resolved. Published as `ticket.resolved`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, DomainEvent)]
#[event(name = "ticket.resolved", resource = id, scopes = team)]
pub struct TicketResolved {
    pub id: TicketId,
    pub team: ScopeId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_name_themselves_their_ticket_and_its_team() {
        let team = ScopeId::new("acme.support").unwrap();
        let id = TicketId::generate();
        let escalated = TicketEscalated {
            id,
            team: team.clone(),
            priority: Priority::High,
            reason: EscalationReason::Sla,
        };
        assert_eq!(escalated.name(), "ticket.escalated");
        assert_eq!(escalated.resource(), Some(id.to_string()));
        assert_eq!(escalated.scopes(), vec![team]);
        let json = serde_json::to_value(&escalated).unwrap();
        assert_eq!(json["reason"], "sla");
        assert_eq!(json["priority"], "high");
    }
}
