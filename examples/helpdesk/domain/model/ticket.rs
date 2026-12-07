//! A ticket: what a customer needs, how urgent it is, and the conversation about it.
//!
//! Its shape grows with the product (a channel, tags, a satisfaction score) and nothing
//! outside the service reads it, so it is kept as one `jsonb` document (`main.rs`):
//! adding a field is a change here, never a migration. Its comments are part of it, as
//! they are only ever read with it.
//!
//! A ticket lives in a team, a stored scope nested in its tenant (ADR-025). The team is
//! set when it is opened and never changes here: moving a ticket would be a write in two
//! teams, and who may see it would change under its readers.

use chrono::{DateTime, Duration, Utc};
use jenny::domain::ScopeId;
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::event::{
    EscalationReason, TicketCommented, TicketEscalated, TicketOpened, TicketResolved,
};

/// A ticket's identity, given when it is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TicketId(Uuid);

impl TicketId {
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

impl std::fmt::Display for TicketId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ANCHOR: value_object
/// What a ticket is about: 1 to [`MAX_LEN`](Self::MAX_LEN) characters, trimmed, not
/// blank.
///
/// It deserialises through [`new`](Self::new) (`try_from`), so a stored subject that
/// breaks the rule fails to load instead of reaching the code as if it were valid: the
/// invariant holds for every `Subject` there is, whoever wrote the row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Subject(String);

impl Subject {
    pub const MAX_LEN: usize = 200;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a subject has 1 to {} characters, not all blank",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Subject {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Subject> for String {
    fn from(subject: Subject) -> Self {
        subject.0
    }
}
// ANCHOR_END: value_object

/// Free text: what happened, or a reply. At most [`MAX_LEN`](Self::MAX_LEN) characters;
/// empty is allowed for a description, and refused for a comment by
/// [`Ticket::comment`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Text(String);

impl Text {
    pub const MAX_LEN: usize = 10_000;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        if raw.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a text has at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_blank(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl TryFrom<String> for Text {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Text> for String {
    fn from(text: Text) -> Self {
        text.0
    }
}

/// The name of a file attached to a ticket: 1 to [`MAX_LEN`](Self::MAX_LEN) of
/// `A-Z a-z 0-9 . _ -`, not starting with a dot. One segment of the blob's key, so it
/// can never reach outside its ticket's prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentName(String);

impl AttachmentName {
    pub const MAX_LEN: usize = 100;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if raw.is_empty()
            || raw.len() > Self::MAX_LEN
            || raw.starts_with('.')
            || !raw.chars().all(allowed)
        {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not a file name: 1 to {} of A-Z a-z 0-9 . _ -, not starting with a dot",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How urgent a ticket is, and so how soon someone must first answer it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

impl Priority {
    /// Every priority, in order of urgency: the bounded set the `priority` label of
    /// `helpdesk.tickets.opened` takes its values from.
    pub const ALL: [Priority; 4] = [
        Priority::Low,
        Priority::Normal,
        Priority::High,
        Priority::Urgent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
    }

    /// How long a ticket of this priority may wait for its first answer: the SLA.
    pub fn first_response_within(self) -> Duration {
        match self {
            Priority::Low => Duration::days(3),
            Priority::Normal => Duration::days(1),
            Priority::High => Duration::hours(4),
            Priority::Urgent => Duration::hours(1),
        }
    }
}

impl std::str::FromStr for Priority {
    type Err = DomainError;

    fn from_str(raw: &str) -> DomainResult<Self> {
        Priority::ALL
            .into_iter()
            .find(|priority| priority.as_str() == raw)
            .ok_or_else(|| {
                DomainError::invalid(format!(
                    "`{raw}` is not a priority: `low`, `normal`, `high` or `urgent`"
                ))
            })
    }
}

/// Where a ticket is. Stored and listed as `open`, `pending`, `escalated` or `resolved`.
///
/// `open` waits for a first answer, and is what the SLA watches; `pending` was answered
/// and waits for the customer; `escalated` went to someone more senior, by an agent or
/// by the SLA task; `resolved` is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Open,
    Pending,
    Escalated,
    Resolved,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Pending => "pending",
            Status::Escalated => "escalated",
            Status::Resolved => "resolved",
        }
    }
}

/// One message in a ticket's conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// The id of the principal who wrote it: an agent, or an integration's key owner.
    pub author: String,
    pub body: Text,
    pub at: DateTime<Utc>,
}

// ANCHOR: aggregate
// ANCHOR: ticket
/// The aggregate.
///
/// `scopes = team`: the events its changes raise say which scope it is in, so a feed
/// filtered by scope (ADR-022) would see them. Every field is private: a ticket changes
/// only through the methods below, each of which keeps its rules and returns the event
/// that says what happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
#[aggregate(scopes = team)]
pub struct Ticket {
    id: TicketId,
    /// The team it belongs to: a scope nested in its tenant.
    team: ScopeId,
    subject: Subject,
    description: Text,
    priority: Priority,
    status: Status,
    /// Who opened it: a principal id.
    requester: String,
    opened_at: DateTime<Utc>,
    /// When a first answer is due: `opened_at` plus its priority's response time.
    sla_due_at: DateTime<Utc>,
    comments: Vec<Comment>,
}
// ANCHOR_END: ticket

impl Ticket {
    /// Open a ticket in `team` at `now`, with the event that says so.
    pub fn open(
        team: ScopeId,
        subject: Subject,
        description: Text,
        priority: Priority,
        requester: impl Into<String>,
        now: DateTime<Utc>,
    ) -> (Self, TicketOpened) {
        let ticket = Self {
            id: TicketId::generate(),
            team,
            subject,
            description,
            priority,
            status: Status::Open,
            requester: requester.into(),
            opened_at: now,
            sla_due_at: now + priority.first_response_within(),
            comments: Vec::new(),
        };
        let opened = TicketOpened {
            id: ticket.id,
            team: ticket.team.clone(),
            priority,
            subject: ticket.subject.clone(),
        };
        (ticket, opened)
    }

    /// Answer it, or add to the conversation. An open ticket's first answer stops the
    /// SLA clock: it becomes `pending`, waiting on the customer. A resolved ticket takes
    /// no more comments.
    pub fn comment(
        &mut self,
        author: impl Into<String>,
        body: Text,
        now: DateTime<Utc>,
    ) -> DomainResult<TicketCommented> {
        if body.is_blank() {
            return Err(DomainError::invalid("a comment must not be blank"));
        }
        if self.status == Status::Resolved {
            return Err(DomainError::conflict("the ticket is resolved"));
        }
        let author = author.into();
        self.comments.push(Comment {
            author: author.clone(),
            body,
            at: now,
        });
        if self.status == Status::Open {
            self.status = Status::Pending;
        }
        Ok(TicketCommented {
            id: self.id,
            team: self.team.clone(),
            author,
        })
    }

    /// Escalate it: an agent asks for help. Only a ticket still being worked on can be,
    /// and once: escalating it again is a conflict.
    pub fn escalate(&mut self) -> DomainResult<TicketEscalated> {
        self.escalate_for(EscalationReason::Agent)
    }

    // ANCHOR: escalate_overdue_rule
    /// Escalate it because its first answer is overdue at `now`: still `open`, and past
    /// its `sla_due_at`.
    ///
    /// Checked here again, not only in the query that found it: it may have been
    /// answered since, and then this is a conflict and the ticket stays as it is.
    pub fn escalate_overdue(&mut self, now: DateTime<Utc>) -> DomainResult<TicketEscalated> {
        if self.status != Status::Open {
            return Err(DomainError::conflict(format!(
                "the ticket is {}, not waiting for an answer",
                self.status.as_str()
            )));
        }
        if self.sla_due_at >= now {
            return Err(DomainError::conflict("the ticket is not overdue"));
        }
        self.escalate_for(EscalationReason::Sla)
    }
    // ANCHOR_END: escalate_overdue_rule

    fn escalate_for(&mut self, reason: EscalationReason) -> DomainResult<TicketEscalated> {
        match self.status {
            Status::Open | Status::Pending => {
                self.status = Status::Escalated;
                Ok(TicketEscalated {
                    id: self.id,
                    team: self.team.clone(),
                    priority: self.priority,
                    reason,
                })
            }
            Status::Escalated => Err(DomainError::conflict("the ticket is escalated already")),
            Status::Resolved => Err(DomainError::conflict("the ticket is resolved")),
        }
    }

    /// Resolve it. Resolving twice is a conflict.
    pub fn resolve(&mut self) -> DomainResult<TicketResolved> {
        if self.status == Status::Resolved {
            return Err(DomainError::conflict("the ticket is resolved already"));
        }
        self.status = Status::Resolved;
        Ok(TicketResolved {
            id: self.id,
            team: self.team.clone(),
        })
    }

    /// Rewrite what it is about and how urgent it is. A new priority moves the SLA
    /// deadline with it, counted from when the ticket was opened. A resolved ticket is
    /// not edited.
    pub fn edit(
        &mut self,
        subject: Subject,
        description: Text,
        priority: Priority,
    ) -> DomainResult<()> {
        if self.status == Status::Resolved {
            return Err(DomainError::conflict("the ticket is resolved"));
        }
        self.subject = subject;
        self.description = description;
        self.priority = priority;
        self.sla_due_at = self.opened_at + priority.first_response_within();
        Ok(())
    }

    pub fn id(&self) -> TicketId {
        self.id
    }

    pub fn team(&self) -> &ScopeId {
        &self.team
    }

    pub fn subject(&self) -> &Subject {
        &self.subject
    }

    pub fn description(&self) -> &Text {
        &self.description
    }

    pub fn priority(&self) -> Priority {
        self.priority
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn requester(&self) -> &str {
        &self.requester
    }

    pub fn opened_at(&self) -> DateTime<Utc> {
        self.opened_at
    }

    pub fn sla_due_at(&self) -> DateTime<Utc> {
        self.sla_due_at
    }

    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }
}
// ANCHOR_END: aggregate

#[cfg(test)]
mod tests {
    use super::*;

    fn team() -> ScopeId {
        ScopeId::new("acme.support").unwrap()
    }

    fn ticket(priority: Priority, now: DateTime<Utc>) -> Ticket {
        Ticket::open(
            team(),
            Subject::new("Cannot log in").unwrap(),
            Text::new("Since this morning").unwrap(),
            priority,
            "alice",
            now,
        )
        .0
    }

    #[test]
    fn a_subject_is_trimmed_and_neither_blank_nor_too_long() {
        assert_eq!(Subject::new("  VPN down ").unwrap().as_str(), "VPN down");
        for bad in [String::new(), "  ".into(), "x".repeat(Subject::MAX_LEN + 1)] {
            assert!(Subject::new(bad.clone()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_stored_ticket_that_breaks_a_rule_does_not_load() {
        let stored = serde_json::to_value(ticket(Priority::Normal, Utc::now())).unwrap();
        assert!(serde_json::from_value::<Ticket>(stored.clone()).is_ok());
        let mut blank = stored.clone();
        blank["subject"] = " ".into();
        assert!(serde_json::from_value::<Ticket>(blank).is_err());
        let mut unknown = stored;
        unknown["priority"] = "whenever".into();
        assert!(serde_json::from_value::<Ticket>(unknown).is_err());
    }

    #[test]
    fn opening_sets_the_sla_from_the_priority_and_says_so() {
        let now = Utc::now();
        let (ticket, opened) = Ticket::open(
            team(),
            Subject::new("Outage").unwrap(),
            Text::default(),
            Priority::Urgent,
            "crm-bridge",
            now,
        );
        assert_eq!(ticket.status(), Status::Open);
        assert_eq!(ticket.sla_due_at(), now + Duration::hours(1));
        assert_eq!(opened.id, ticket.id());
        assert_eq!(opened.priority, Priority::Urgent);
        assert_eq!(Aggregate::scopes(&ticket), vec![team()]);
    }

    #[test]
    fn a_first_answer_makes_it_pending_and_a_resolved_ticket_takes_no_more() {
        let mut ticket = ticket(Priority::High, Utc::now());
        assert!(
            ticket
                .comment("alice", Text::new(" ").unwrap(), Utc::now())
                .is_err()
        );
        ticket
            .comment("alice", Text::new("Looking").unwrap(), Utc::now())
            .unwrap();
        assert_eq!(ticket.status(), Status::Pending);
        assert_eq!(ticket.comments().len(), 1);
        ticket.resolve().unwrap();
        assert!(matches!(
            ticket.comment("alice", Text::new("x").unwrap(), Utc::now()),
            Err(DomainError::Conflict { .. })
        ));
        assert!(ticket.resolve().is_err());
    }

    #[test]
    fn only_an_open_ticket_past_its_deadline_is_escalated_by_the_sla() {
        let now = Utc::now();
        let mut ticket = ticket(Priority::Urgent, now);
        assert!(ticket.escalate_overdue(now).is_err(), "not overdue yet");
        let later = now + Duration::hours(2);
        let escalated = ticket.escalate_overdue(later).unwrap();
        assert_eq!(escalated.reason, EscalationReason::Sla);
        assert_eq!(ticket.status(), Status::Escalated);
        assert!(ticket.escalate().is_err(), "once");

        let mut answered = self::ticket(Priority::Urgent, now);
        answered
            .comment("alice", Text::new("On it").unwrap(), now)
            .unwrap();
        assert!(answered.escalate_overdue(later).is_err());
        assert_eq!(answered.escalate().unwrap().reason, EscalationReason::Agent);
    }

    #[test]
    fn a_new_priority_moves_the_deadline_from_the_opening() {
        let now = Utc::now();
        let mut ticket = ticket(Priority::Low, now);
        ticket
            .edit(
                Subject::new("Outage").unwrap(),
                Text::default(),
                Priority::High,
            )
            .unwrap();
        assert_eq!(ticket.sla_due_at(), now + Duration::hours(4));
        ticket.resolve().unwrap();
        assert!(
            ticket
                .edit(Subject::new("x").unwrap(), Text::default(), Priority::Low)
                .is_err()
        );
    }

    #[test]
    fn an_attachment_name_stays_one_segment() {
        assert!(AttachmentName::new("screenshot-1.png").is_ok());
        for bad in ["", ".env", "a/b", "../x", "a b", &"x".repeat(101)] {
            assert!(AttachmentName::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_priority_reads_back_from_its_name() {
        for priority in Priority::ALL {
            assert_eq!(priority.as_str().parse::<Priority>().unwrap(), priority);
        }
        assert!("p1".parse::<Priority>().is_err());
    }
}
