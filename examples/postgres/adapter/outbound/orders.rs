//! The domain's [`OrderRepository`], over a jenny document store and one query of its
//! own.
//!
//! Everything `Store` does is [`PgDocuments`]'s, passed through, the `*_raising` writes
//! included: those are what commit an order's events with it through the outbox, so a
//! wrapper that left them to their defaults would publish after the write instead.
//! What the domain adds, the unpaid orders older than a cutoff, is a statement of its
//! own against the same pool. The migration's partial index `orders_unpaid` holds only
//! placed orders, so the query reads those rather than every order ever taken.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jenny::persistence::{PgDocuments, Postgres, RepositoryError, ValueKind};
use jenny::{Criteria, DomainError, DomainResult, EventEnvelope, Loaded, Store, Version};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::model::order::{Order, OrderId};
use crate::domain::port::OrderRepository;

/// What an order listing may sort and filter on: the allowlist turned into SQL, as for
/// any store.
pub const QUERYABLE: [(&str, ValueKind); 2] = [
    ("status", ValueKind::Text),
    ("placed_at", ValueKind::Timestamp),
];

/// Orders as `jsonb` documents in the table `orders`.
pub struct PgOrders {
    documents: PgDocuments<Order>,
    pool: PgPool,
}

impl PgOrders {
    /// The table, created by the runtime before serving (and, for its index, by the
    /// migration before that).
    pub const TABLE: &str = "orders";

    pub fn new(postgres: &Postgres) -> Self {
        Self {
            documents: postgres.documents_in(Self::TABLE).queryable(QUERYABLE),
            pool: postgres.pool().clone(),
        }
    }
}

#[async_trait]
impl Store<Order> for PgOrders {
    async fn find(&self, id: &OrderId) -> DomainResult<Option<Loaded<Order>>> {
        self.documents.find(id).await
    }

    async fn insert(&self, order: Order) -> DomainResult<Loaded<Order>> {
        self.documents.insert(order).await
    }

    async fn save(&self, order: Loaded<Order>) -> DomainResult<Loaded<Order>> {
        self.documents.save(order).await
    }

    async fn remove(&self, id: &OrderId, expected: Option<Version>) -> DomainResult<Order> {
        self.documents.remove(id, expected).await
    }

    async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<Order>> {
        self.documents.list(criteria).await
    }

    async fn insert_raising(
        &self,
        order: Order,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(Loaded<Order>, Vec<EventEnvelope>)> {
        self.documents.insert_raising(order, events).await
    }

    async fn save_raising(
        &self,
        order: Loaded<Order>,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(Loaded<Order>, Vec<EventEnvelope>)> {
        self.documents.save_raising(order, events).await
    }

    async fn remove_raising(
        &self,
        id: &OrderId,
        expected: Option<Version>,
        events: Vec<EventEnvelope>,
    ) -> DomainResult<(Order, Vec<EventEnvelope>)> {
        self.documents.remove_raising(id, expected, events).await
    }
}

#[async_trait]
impl OrderRepository for PgOrders {
    async fn unpaid_placed_before(&self, cutoff: DateTime<Utc>) -> DomainResult<Vec<OrderId>> {
        // A constant statement: the cutoff is a bound parameter, and no identifier comes
        // from anywhere but this line. Its table is `Self::TABLE`, written out.
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM orders \
             WHERE document ->> 'status' = 'placed' \
               AND (document ->> 'placed_at')::timestamptz < $1 \
             ORDER BY (document ->> 'placed_at')::timestamptz, id",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(RepositoryError::from)?;
        ids.iter()
            .map(|id| {
                Uuid::parse_str(id)
                    .map(OrderId::from_uuid)
                    .map_err(|_| DomainError::internal(format!("order id `{id}` is not a UUID")))
            })
            .collect()
    }
}
