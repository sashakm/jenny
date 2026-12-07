//! Outbound ports the domain owns.
//!
//! Tickets, agents and notifications are read by id and listed, so jenny's [`Store`] is
//! each one's whole port: no adapter of the example's own is needed, and none is
//! written (`adapter/` holds only what drives the service). Attachments are files, so
//! they go through [`Blobs`] (ADR-018). Where a team sits (its tenant) is jenny's
//! [`Scopes`] port: the stored scopes Cedar sees too, so the helpdesk keeps no org chart
//! of its own (ADR-025).

use jenny::Store;
use jenny::port::Blobs;

use super::model::agent::Agent;
use super::model::notification::Notification;
use super::model::ticket::Ticket;

pub use jenny::port::Scopes;

/// Where tickets live.
pub type TicketStore = dyn Store<Ticket>;

/// Where agents live.
pub type AgentStore = dyn Store<Agent>;

/// Where notifications live.
pub type NotificationStore = dyn Store<Notification>;

/// Where the files attached to tickets live.
pub type Attachments = dyn Blobs;
