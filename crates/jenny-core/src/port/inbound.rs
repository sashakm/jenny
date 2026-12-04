//! What an inbound event handler finds in its [`Context`](super::Context), besides the
//! principal.
//!
//! The messaging adapter builds the context from the received envelope and attaches
//! these as extensions; a use case reads them with `cx.get::<InboundEvent>()`.

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The event being handled: for idempotency, because delivery is at least once.
///
/// jenny keeps no deduplication store; a handler whose effect is not idempotent records
/// [`id`](Self::id) next to it and skips an id it has seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundEvent {
    /// The envelope's id, kept across outbox replays and redeliveries.
    pub id: Option<Uuid>,
    /// The event name without the bus namespace, such as `note.created`.
    pub name: String,
    /// When the event occurred, when the message said.
    pub occurred_at: Option<DateTime<Utc>>,
    /// Which delivery this is, from 1.
    pub attempt: u64,
}

/// Who the event was raised for, from its `caller-subject` and `caller-actor` headers.
///
/// Only attached when the transport is trusted: always on the in-process bus, and on a
/// JetStream consumer only over an authenticated NATS connection. Even then it is only as
/// trustworthy as the permissions on who may publish to the subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventCaller {
    /// [`Principal::subject`](crate::domain::Principal::subject): a user's id,
    /// `System[<id>]` or `Certificate[<id>]`.
    pub subject: String,
    pub actor: Option<String>,
}

impl EventCaller {
    /// The client certificate's id when the event was raised by a caller that
    /// authenticated with one: the `<id>` of a `Certificate[<id>]` subject (ADR-023).
    /// `None` for a user or a system principal.
    ///
    /// ```
    /// use jenny_core::port::EventCaller;
    ///
    /// let caller = |subject: &str| EventCaller { subject: subject.into(), actor: None };
    /// assert_eq!(caller("Certificate[billing-batch]").certificate(), Some("billing-batch"));
    /// assert_eq!(caller("billing-batch").certificate(), None);
    /// assert_eq!(caller("Certificate[]").certificate(), None);
    /// ```
    pub fn certificate(&self) -> Option<&str> {
        self.subject
            .strip_prefix("Certificate[")?
            .strip_suffix(']')
            .filter(|id| !id.is_empty())
    }
}

/// Marks a context whose principal was restored from an event's headers (the `envelope`
/// principal policy) rather than authenticated by a credential.
///
/// A restored principal is a plain user with the subject's id, and `act` when there was
/// an actor, and nothing else: no roles, no claims. Role-based policies therefore deny
/// it, which is intended until identities carry their provenance (ADR-024). A
/// `Certificate[<id>]` subject is restored as the certificate `<id>`: a principal whose
/// credential is a [`Certificate`](crate::domain::CredentialKind::Certificate) (without
/// an id), so it is `Certificate::"<id>"` in Cedar and never the user `<id>` (ADR-023).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoredCaller;
