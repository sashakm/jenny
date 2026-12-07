//! The clock in: escalate the tickets whose first answer is overdue.
//!
//! With `tasks.lease.backend: postgres` (`config.yaml`), each slot runs on the one
//! replica that takes its lease, a row in `jenny_leases`, however many replicas run
//! (ADR-029); the others count it as skipped (`jenny.task.skipped`, `lease_held`). A
//! replica that misses a slot leaves those tickets to the next, which finds them still
//! overdue.

use async_trait::async_trait;
use chrono::Utc;
use jenny::Context;
use jenny::task::Task;

use crate::application::tickets::Tickets;

// ANCHOR: task
/// Escalates overdue open tickets. Runs as `System[helpdesk/tasks]`, which
/// `policies/helpdesk.cedar` allows to escalate tickets, and nothing else.
#[derive(Clone)]
pub struct SlaEscalation {
    tickets: Tickets,
}

impl SlaEscalation {
    pub fn new(tickets: Tickets) -> Self {
        Self { tickets }
    }
}

#[async_trait]
impl Task for SlaEscalation {
    async fn execute(&self, cx: &Context) -> anyhow::Result<()> {
        let escalated = self.tickets.escalate_overdue(Utc::now(), cx).await?;
        if escalated > 0 {
            tracing::info!(escalated, "overdue tickets escalated");
        }
        Ok(())
    }
}
// ANCHOR_END: task
