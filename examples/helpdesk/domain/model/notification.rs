//! A notification: the agents of a team were told that one of its tickets was
//! escalated.
//!
//! "Told" is recorded rather than sent: the example has no mail server, and what
//! matters is that it happens once per event, however often JetStream delivers it.
//! That is why its id is the event's id (ADR-006: delivery is at least once, and a
//! handler whose effect is not idempotent deduplicates on the event id).

use chrono::{DateTime, Utc};
use jenny::Aggregate;
use jenny::domain::ScopeId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::agent::AgentId;
use super::ticket::TicketId;
use crate::domain::event::EscalationReason;

/// A notification's identity: the id of the event it answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NotificationId(Uuid);

impl NotificationId {
    /// The notification for the event `id`.
    pub fn for_event(id: Uuid) -> Self {
        Self(id)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for NotificationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The aggregate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Notification {
    id: NotificationId,
    ticket: TicketId,
    team: ScopeId,
    reason: EscalationReason,
    /// Who was told: the team's agents when it happened.
    recipients: Vec<AgentId>,
    at: DateTime<Utc>,
}

impl Notification {
    /// Tell `recipients`, the agents of `team`, that `ticket` was escalated.
    pub fn escalation(
        event: Uuid,
        ticket: TicketId,
        team: ScopeId,
        reason: EscalationReason,
        recipients: Vec<AgentId>,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: NotificationId::for_event(event),
            ticket,
            team,
            reason,
            recipients,
            at,
        }
    }

    pub fn id(&self) -> NotificationId {
        self.id
    }

    pub fn ticket(&self) -> TicketId {
        self.ticket
    }

    pub fn reason(&self) -> EscalationReason {
        self.reason
    }

    pub fn recipients(&self) -> &[AgentId] {
        &self.recipients
    }

    pub fn at(&self) -> DateTime<Utc> {
        self.at
    }
}
