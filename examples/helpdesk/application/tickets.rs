//! The ticket use cases: what people, integrations and the SLA task do with tickets.
//!
//! Each asks Cedar first, through [`access`](super::access), about the ticket inside its
//! team. For an existing ticket the team is the one the store says, never one a request
//! names. Then it changes the ticket through the store, and what the change raised goes
//! with the write (`raising`): with `persistence.postgres.outbox`, the ticket and its
//! event commit in one transaction, and the relay hands the event to the bus, which
//! forwards it to JetStream (ADR-016).

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use jenny::domain::{Check, Filter, MAX_PAGE_SIZE, Ordering, Page, ScopeId, Sort};
use jenny::port::Blob;
use jenny::{
    Context, Criteria, DomainError, DomainResult, Events, Loaded, StoreExt, Version, metrics,
    use_cases,
};

use super::access::{self, TICKET, TICKETS, action};
use crate::domain::model::ticket::{AttachmentName, Priority, Subject, Text, Ticket, TicketId};
use crate::domain::port::{Attachments, Scopes, TicketStore};

// ANCHOR: metric
/// Tickets opened, by priority. Under the service's meter, so it is
/// `helpdesk.tickets.opened` on the management port's `/j/metrics` when jenny is built
/// with `telemetry-prometheus`, or wherever another telemetry backend sends it. Its one
/// label takes its values from [`Priority::ALL`], a fixed set (ADR-026).
static OPENED: LazyLock<metrics::Counter> = LazyLock::new(|| {
    metrics::counter("helpdesk.tickets.opened", "{ticket}")
        .description("Tickets opened, by priority")
        .build()
});
// ANCHOR_END: metric

/// A ticket to open.
pub struct OpenTicket {
    pub subject: Subject,
    pub description: Text,
    pub priority: Priority,
}

/// What an edit sets.
pub struct EditTicket {
    pub subject: Subject,
    pub description: Text,
    pub priority: Priority,
}

// ANCHOR: attachment_key
/// Where a ticket's file is kept: under the ticket, one segment per name.
fn attachment_key(id: TicketId, name: &AttachmentName) -> String {
    format!("tickets/{id}/{}", name.as_str())
}
// ANCHOR_END: attachment_key

/// Everything the helpdesk does with tickets.
#[derive(Clone)]
pub struct Tickets {
    tickets: Arc<TicketStore>,
    scopes: Arc<dyn Scopes>,
    attachments: Arc<Attachments>,
    events: Events,
}

impl Tickets {
    /// Load `id` and ask Cedar about `action` on it.
    async fn authorized(
        &self,
        action: &str,
        id: TicketId,
        cx: &Context,
    ) -> DomainResult<Loaded<Ticket>> {
        let ticket = self.tickets.load(&id).await?;
        access::authorize(
            self.scopes.as_ref(),
            action,
            TICKET,
            &id.to_string(),
            ticket.team(),
            cx,
        )
        .await?;
        Ok(ticket)
    }
}

#[use_cases]
impl Tickets {
    pub fn new(
        tickets: Arc<TicketStore>,
        scopes: Arc<dyn Scopes>,
        attachments: Arc<Attachments>,
        events: Events,
    ) -> Self {
        Self {
            tickets,
            scopes,
            attachments,
            events,
        }
    }

    // ANCHOR: open
    /// Open a ticket in `team`, as the caller. Cedar is asked about the new ticket in
    /// its team, so a key held to a tenant can open tickets in that tenant's teams only.
    pub async fn open(
        &self,
        team: ScopeId,
        cmd: OpenTicket,
        cx: &Context,
    ) -> DomainResult<Loaded<Ticket>> {
        let requester = cx.require_principal()?.id().to_string();
        let (ticket, opened) = Ticket::open(
            team.clone(),
            cmd.subject,
            cmd.description,
            cmd.priority,
            requester,
            Utc::now(),
        );
        access::authorize_in_team(
            self.scopes.as_ref(),
            action::OPEN,
            TICKET,
            &ticket.id().to_string(),
            &team,
            cx,
        )
        .await?;
        // The ticket and `ticket.opened` commit together, or neither does.
        let ticket = self
            .tickets
            .add(ticket, opened)
            .raising(&self.events, cx)
            .await?;
        OPENED.add(1, &[("priority", ticket.priority().as_str())]);
        Ok(ticket)
    }
    // ANCHOR_END: open

    /// The tickets of `team`, filtered, sorted and paged as `criteria` says.
    ///
    /// One question for the whole listing, about the team's [`TICKETS`]: every ticket
    /// in it sits where the team does, so no item needs a question of its own.
    pub async fn list(
        &self,
        team: ScopeId,
        criteria: Criteria,
        cx: &Context,
    ) -> DomainResult<Vec<Ticket>> {
        access::authorize_in_team(
            self.scopes.as_ref(),
            action::LIST,
            TICKETS,
            team.as_str(),
            &team,
            cx,
        )
        .await?;
        let criteria = criteria.with_filter(Filter::new("team", Check::Eq, team.as_str())?);
        let mut found = self.tickets.list(&criteria).await?;
        // Belt and braces: a ticket stored by other means keeps to its own team.
        found.retain(|ticket| ticket.team() == &team);
        Ok(found)
    }

    pub async fn fetch(&self, id: TicketId, cx: &Context) -> DomainResult<Loaded<Ticket>> {
        self.authorized(action::READ, id, cx).await
    }

    /// Rewrite a ticket's subject, description and priority; with `expected` (an
    /// `If-Match`), only the ticket at that version.
    pub async fn edit(
        &self,
        id: TicketId,
        cmd: EditTicket,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Ticket>> {
        self.authorized(action::UPDATE, id, cx).await?;
        let changed = self
            .tickets
            .change(&id, |ticket| {
                ticket.edit(cmd.subject, cmd.description, cmd.priority)
            })
            .expecting(expected)
            .await?;
        Ok(changed.aggregate)
    }

    pub async fn comment(
        &self,
        id: TicketId,
        body: Text,
        cx: &Context,
    ) -> DomainResult<Loaded<Ticket>> {
        let author = cx.require_principal()?.id().to_string();
        self.authorized(action::COMMENT, id, cx).await?;
        let changed = self
            .tickets
            .change(&id, |ticket| ticket.comment(author, body, Utc::now()))
            .raising(&self.events, cx)
            .await?;
        Ok(changed.aggregate)
    }

    // ANCHOR: escalate
    pub async fn escalate(&self, id: TicketId, cx: &Context) -> DomainResult<Loaded<Ticket>> {
        self.authorized(action::ESCALATE, id, cx).await?;
        let changed = self
            .tickets
            .change(&id, Ticket::escalate)
            .raising(&self.events, cx)
            .await?;
        Ok(changed.aggregate)
    }
    // ANCHOR_END: escalate

    pub async fn resolve(&self, id: TicketId, cx: &Context) -> DomainResult<Loaded<Ticket>> {
        self.authorized(action::RESOLVE, id, cx).await?;
        let changed = self
            .tickets
            .change(&id, Ticket::resolve)
            .raising(&self.events, cx)
            .await?;
        Ok(changed.aggregate)
    }

    // ANCHOR: attach
    /// Keep `file` as `name` beside the ticket, replacing a file of that name.
    pub async fn attach(
        &self,
        id: TicketId,
        name: AttachmentName,
        file: Blob,
        cx: &Context,
    ) -> DomainResult<()> {
        self.authorized(action::ATTACH, id, cx).await?;
        self.attachments
            .put(&attachment_key(id, &name), file)
            .await?;
        Ok(())
    }
    // ANCHOR_END: attach

    /// The file `name` attached to a ticket.
    pub async fn attachment(
        &self,
        id: TicketId,
        name: AttachmentName,
        cx: &Context,
    ) -> DomainResult<Blob> {
        self.authorized(action::READ, id, cx).await?;
        match self.attachments.get(&attachment_key(id, &name)).await? {
            Some((file, _)) => Ok(file),
            None => Err(DomainError::not_found()),
        }
    }

    // ANCHOR: escalate_overdue
    /// Escalate every ticket still waiting for its first answer at `now`, past its SLA
    /// deadline, each with its `ticket.escalated`; say how many.
    ///
    /// What the SLA task runs, as `System[helpdesk/tasks]`: Cedar is asked about each
    /// ticket, and `policies/helpdesk.cedar` lets that principal escalate and nothing
    /// else. The most overdue page is taken per run; the next run takes what is left.
    /// Each ticket is read again for its change, and the domain checks again: one
    /// answered since the listing is a conflict, left as it is. Running twice escalates
    /// nothing more.
    ///
    /// One ticket failing (refused, a store error) does not keep the others waiting: it
    /// is logged, the run goes on, and the run fails at the end, naming how many failed,
    /// so the next run tries them again. A listing that fails ends the run at once.
    pub async fn escalate_overdue(&self, now: DateTime<Utc>, cx: &Context) -> DomainResult<usize> {
        let overdue = Criteria::new()
            .with_filter(Filter::new("status", Check::Eq, "open")?)
            .with_filter(Filter::new("sla_due_at", Check::St, now.to_rfc3339())?)
            .with_sort(Sort::new("sla_due_at", Ordering::Asc)?)
            .with_page(Page::new(None, Some(MAX_PAGE_SIZE)));
        let mut escalated = 0;
        let mut failed = 0;
        for ticket in self.tickets.list(&overdue).await? {
            let id = ticket.id();
            match self.escalate_one(&id, ticket.team(), now, cx).await {
                Ok(true) => escalated += 1,
                Ok(false) => {}
                Err(error) => {
                    failed += 1;
                    tracing::warn!(ticket = %id, %error, "overdue ticket not escalated");
                }
            }
        }
        if failed > 0 {
            return Err(DomainError::internal(format!(
                "{failed} overdue tickets not escalated ({escalated} were)"
            )));
        }
        Ok(escalated)
    }

    /// Escalate one overdue ticket; `false` when it was answered or removed meanwhile.
    async fn escalate_one(
        &self,
        id: &TicketId,
        team: &ScopeId,
        now: DateTime<Utc>,
        cx: &Context,
    ) -> DomainResult<bool> {
        access::authorize(
            self.scopes.as_ref(),
            action::ESCALATE,
            TICKET,
            &id.to_string(),
            team,
            cx,
        )
        .await?;
        let change = self
            .tickets
            .change(id, |ticket| ticket.escalate_overdue(now))
            .raising(&self.events, cx)
            .await;
        match change {
            Ok(_) => Ok(true),
            Err(DomainError::Conflict { .. } | DomainError::NotFound) => Ok(false),
            Err(other) => Err(other),
        }
    }
    // ANCHOR_END: escalate_overdue
}
