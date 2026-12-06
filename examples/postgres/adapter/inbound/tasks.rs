//! The clock in: cancel the orders left unpaid too long.
//!
//! With `tasks.lease.backend: postgres` (`config.yaml`), each slot runs on the one
//! replica that takes its lease in `jenny_leases`, however many replicas run. A replica
//! that misses a slot leaves those orders to the next one, which finds them still unpaid.

use async_trait::async_trait;
use chrono::{Duration, Utc};
use jenny::Context;
use jenny::task::Task;

use crate::application::orders::Orders;

/// Cancels unpaid orders placed more than `after` ago. Runs as `System[shop/tasks]`.
#[derive(Clone)]
pub struct CancelUnpaid {
    orders: Orders,
    after: Duration,
}

impl CancelUnpaid {
    pub fn new(orders: Orders, after: Duration) -> Self {
        Self { orders, after }
    }
}

#[async_trait]
impl Task for CancelUnpaid {
    async fn execute(&self, cx: &Context) -> anyhow::Result<()> {
        let cancelled = self
            .orders
            .cancel_unpaid(Utc::now() - self.after, cx)
            .await?;
        tracing::info!(cancelled, "unpaid orders cancelled");
        Ok(())
    }
}
