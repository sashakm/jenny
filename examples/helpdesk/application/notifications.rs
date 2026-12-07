//! Telling a team that one of its tickets was escalated, once per event.

use std::sync::Arc;

use chrono::Utc;
use jenny::domain::{Check, Filter, MAX_PAGE_SIZE, Ordering, Page, Sort};
use jenny::{Context, Criteria, DomainError, DomainResult, StoreExt, use_cases};
use uuid::Uuid;

use super::access::{self, TICKET, action};
use crate::domain::event::EscalationReason;
use crate::domain::model::notification::{Notification, NotificationId};
use crate::domain::model::ticket::TicketId;
use crate::domain::port::{AgentStore, NotificationStore, Scopes, TicketStore};

/// Everything the helpdesk does with notifications.
#[derive(Clone)]
pub struct Notifications {
    notifications: Arc<NotificationStore>,
    tickets: Arc<TicketStore>,
    agents: Arc<AgentStore>,
    scopes: Arc<dyn Scopes>,
}

#[use_cases]
impl Notifications {
    pub fn new(
        notifications: Arc<NotificationStore>,
        tickets: Arc<TicketStore>,
        agents: Arc<AgentStore>,
        scopes: Arc<dyn Scopes>,
    ) -> Self {
        Self {
            notifications,
            tickets,
            agents,
            scopes,
        }
    }

    // ANCHOR: notify
    /// Tell the agents of the ticket's team that it was escalated, as the event `event`
    /// said, unless that event was handled already.
    ///
    /// Idempotent on the event id: the notification's id *is* the event's, so a
    /// redelivery finds it and does nothing, and two deliveries racing each other
    /// conflict on the insert, which is the same answer.
    pub async fn escalated(
        &self,
        event: Uuid,
        ticket: TicketId,
        reason: EscalationReason,
        cx: &Context,
    ) -> DomainResult<()> {
        if self
            .notifications
            .find(&NotificationId::for_event(event))
            .await?
            .is_some()
        {
            return Ok(());
        }
        // A ticket that does not exist is NotFound, which the consumer terminates and
        // dead-letters at once (`adapter/inbound/events.rs`); a store error is Internal,
        // which JetStream redelivers until `max_deliver`, then dead-letters too.
        let ticket = self.tickets.load(&ticket).await?;
        access::authorize(
            self.scopes.as_ref(),
            action::NOTIFY,
            TICKET,
            &ticket.id().to_string(),
            ticket.team(),
            cx,
        )
        .await?;
        let roster = Criteria::new()
            .with_filter(Filter::new("team", Check::Eq, ticket.team().as_str())?)
            .with_sort(Sort::new("name", Ordering::Asc)?)
            .with_page(Page::new(None, Some(MAX_PAGE_SIZE)));
        let recipients = self
            .agents
            .list(&roster)
            .await?
            .into_iter()
            .filter(|agent| agent.team() == ticket.team())
            .map(|agent| agent.id().clone())
            .collect();
        let notification = Notification::escalation(
            event,
            ticket.id(),
            ticket.team().clone(),
            reason,
            recipients,
            Utc::now(),
        );
        match self.notifications.insert(notification).await {
            Ok(_) | Err(DomainError::Conflict { .. }) => Ok(()),
            Err(other) => Err(other),
        }
    }
    // ANCHOR_END: notify

    /// The notifications about a ticket, oldest first, for whoever may read it.
    pub async fn of_ticket(
        &self,
        ticket: TicketId,
        cx: &Context,
    ) -> DomainResult<Vec<Notification>> {
        let found = self.tickets.load(&ticket).await?;
        access::authorize(
            self.scopes.as_ref(),
            action::READ,
            TICKET,
            &ticket.to_string(),
            found.team(),
            cx,
        )
        .await?;
        let criteria = Criteria::new()
            .with_filter(Filter::new("ticket", Check::Eq, ticket.to_string())?)
            .with_sort(Sort::new("at", Ordering::Asc)?);
        let mut notifications = self.notifications.list(&criteria).await?;
        notifications.retain(|n| n.ticket() == ticket);
        Ok(notifications)
    }
}
