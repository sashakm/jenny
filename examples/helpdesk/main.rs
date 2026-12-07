//! A multi-tenant helpdesk: the example that puts jenny's pieces together.
//!
//! Companies (tenants) run support teams; customers' problems arrive as tickets, opened
//! by agents or by the company's other systems (a CRM, a monitoring tool); agents
//! answer, escalate and resolve them; a ticket nobody answers in time is escalated by
//! the service itself, and whenever a ticket is escalated the team's agents are told.
//! Each tenant sees its own tickets and nothing of the others'.
//!
//! Which jenny piece carries each part, and why:
//!
//! - **Tenants and teams are stored scopes** (ADR-025): a tenant is a root scope, a team
//!   a scope nested in it, and people are members of them; a tenant's admins are the
//!   members of its `<tenant>.admins` scope. Operators create them at `/j/scopes`; the
//!   service keeps no org chart of its own. Every use case asks Cedar
//!   about its ticket *inside its team's scope* (`application/access.rs`), so "an agent
//!   reads the tickets of their teams, a tenant admin everything in the tenant, nobody
//!   across tenants" is a handful of policies over memberships
//!   (`policies/helpdesk.cedar`), and no path is ever pattern-matched (ADR-011).
//! - **Everything durable is in one Postgres.** Tickets grow with the product and only
//!   this service reads them, so they are `jsonb` documents (`PgDocuments`, ADR-015);
//!   agents have a fixed shape other tools read, so they are a table of their own
//!   (`PgTable`, `migrations/`); scopes, memberships, revoked keys, task leases and the
//!   outbox sit beside them. Listings filter and sort through an allowlist of columns
//!   (ADR-010), never a path the client invents.
//! - **Events go with the write** (ADR-016): opening, commenting, escalating and
//!   resolving raise `ticket.*` events that are committed in the same transaction as the
//!   ticket, relayed to the bus and forwarded to a JetStream stream, so other services
//!   (and this one's other replicas) see exactly what happened, at least once.
//! - **A JetStream consumer** turns `ticket.escalated` into a notification for the
//!   team, idempotent on the event id; a message that keeps failing ends in the dead
//!   letters rather than blocking the stream (ADR-006, `adapter/inbound/events.rs`).
//! - **A leased task** escalates overdue tickets once per slot across replicas
//!   (ADR-029), as `System[helpdesk/tasks]`, which one policy allows to do exactly that
//!   (ADR-033).
//! - **Attachments are files**, so they go through the `Blobs` port to S3 (ADR-018),
//!   keyed under their ticket; a ticket answers JSON Patch, an attachment does not
//!   (ADR-014).
//! - **People log in with JWTs** from the organisation's identity provider; **systems
//!   use signed API keys** the operator mints, each held to a tenant's scope and to
//!   `ticket.open` (ADR-023), and revocable.
//! - **Operations**: `#[use_cases]` times every use case, `helpdesk.tickets.opened`
//!   counts tickets by priority (ADR-026), and health and readiness answer on a
//!   management port of their own (ADR-020), as do metrics when jenny is built with
//!   `telemetry-prometheus`.
//!
//! ## Running it
//!
//! The backends, from the repository's root (the stream and the bucket are
//! infrastructure, which jenny never creates):
//!
//! ```sh
//! docker run -d --name helpdesk-pg -e POSTGRES_PASSWORD=helpdesk -p 5432:5432 postgres:18
//! docker run -d --name helpdesk-nats -p 4222:4222 nats:2-alpine -js
//! nats stream add HELPDESK --subjects 'HELPDESK.>' --defaults   # the NATS CLI
//! docker run -d --name helpdesk-s3 -p 9000:9000 \
//!   -e RUSTFS_ACCESS_KEY=helpdesk -e RUSTFS_SECRET_KEY=helpdesk-secret rustfs/rustfs:1.0.6
//! curl --aws-sigv4 aws:amz:us-east-1:s3 --user helpdesk:helpdesk-secret \
//!   -X PUT http://localhost:9000/helpdesk
//! ```
//!
//! Then the service, with an OIDC provider at `applications.helpdesk.authentication`
//! (`config.yaml`) issuing tokens for the audience `helpdesk` with a `roles` claim:
//!
//! ```sh
//! export JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:helpdesk@localhost:5432/postgres
//! export JENNY__MESSAGING__NATS__URL=nats://localhost:4222
//! export JENNY__OBJECTS__URL=s3://helpdesk AWS_ENDPOINT=http://localhost:9000 \
//!   AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
//!   AWS_ACCESS_KEY_ID=helpdesk AWS_SECRET_ACCESS_KEY=helpdesk-secret
//! cargo run -p jenny \
//!   --features server,persistence,messaging,objects,security,telemetry-prometheus \
//!   --example helpdesk -- --config-path examples/helpdesk/config.yaml
//! ```
//!
//! An operator (a token whose `roles` hold `Operator`) lays out a tenant: the tenant, a
//! team, its admin scope, and who is a member of which.
//!
//! ```sh
//! for scope in '{"id": "acme", "parents": []}' \
//!     '{"id": "acme.support", "parents": ["acme"]}' \
//!     '{"id": "acme.admins", "parents": ["acme"]}'; do
//!   curl -X POST localhost:8000/j/scopes -H "authorization: Bearer $OPERATOR" \
//!     -H 'content-type: application/json' -d "$scope"
//! done
//! curl -X PUT localhost:8000/j/scopes/acme.admins/members/carol \
//!   -H "authorization: Bearer $OPERATOR"
//! curl -X PUT localhost:8000/j/scopes/acme.support/members/alice \
//!   -H "authorization: Bearer $OPERATOR"
//! curl -X PUT localhost:8000/j/scopes/acme/members/crm-bridge \
//!   -H "authorization: Bearer $OPERATOR"
//! ```
//!
//! An integration's key, held to the tenant `acme` and to opening tickets, minted
//! offline by an operator:
//!
//! ```sh
//! cargo run -p jenny --features server,persistence,messaging,objects,security \
//!   --example helpdesk -- --config-path examples/helpdesk/config.yaml \
//!   keys mint --owner crm-bridge --scope acme --action ticket.open \
//!   --attr 'roles=["Integration"]' --expires 30d
//! curl -X POST localhost:8000/api/teams/acme.support/tickets -H "authorization: ApiKey $KEY" \
//!   -H 'content-type: application/json' -d '{"subject": "Payment failed", "priority": "high"}'
//! ```
//!
//! `example_test.rs` walks through all of it against real backends: `just
//! test-helpdesk` starts them.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::{Membership, Scope, ValueKind};
use jenny::port::StoreScopes;
use jenny::rest::RestAdapter;
use jenny::rest::security::Authentication;
use jenny::security::AuthenticationConfig;
use jenny::security::authentication::jwt::OidcConfig;
use jenny::server::JennyServer;
use jenny::task::ScheduledTask;
use jenny::{Authenticator, Authorizer};
use serde::Deserialize;

use adapter::inbound::tasks::SlaEscalation;
use application::agents::Agents;
use application::notifications::Notifications;
use application::tickets::Tickets;
use domain::model::agent::Agent;
use domain::model::notification::Notification;
use domain::model::ticket::Ticket;
use domain::port::{AgentStore, NotificationStore, Scopes, TicketStore};

// ANCHOR: queryable
/// What a ticket listing may sort and filter on: each a field of the `jsonb` document.
/// `team` is the use case's own filter; clients filter on it within their team only.
const TICKET_QUERYABLE: [(&str, ValueKind); 6] = [
    ("team", ValueKind::Text),
    ("status", ValueKind::Text),
    ("priority", ValueKind::Text),
    ("subject", ValueKind::Text),
    ("opened_at", ValueKind::Timestamp),
    ("sla_due_at", ValueKind::Timestamp),
];
// ANCHOR_END: queryable

/// What an agent listing may sort and filter on: each a column of `agents`.
const AGENT_QUERYABLE: [(&str, ValueKind); 2] =
    [("team", ValueKind::Text), ("name", ValueKind::Text)];

/// What the notifications are found by.
const NOTIFICATION_QUERYABLE: [(&str, ValueKind); 2] =
    [("ticket", ValueKind::Text), ("at", ValueKind::Timestamp)];

/// This service's own configuration, from `applications.helpdesk`.
#[derive(Debug, Deserialize)]
struct HelpdeskConfig {
    /// The JetStream stream events are forwarded to and the notifier consumes.
    events_stream: String,
    /// The SLA task's cron schedule, seven fields, seconds first.
    sla_schedule: String,
    /// How people's tokens are verified.
    authentication: OidcConfig,
}

// ANCHOR: composition
/// Wire the service together: who is calling, the driven adapters, the use cases, and
/// what drives them.
///
/// `main` serves the server it returns. The SLA task comes back too, so the end-to-end
/// test can name it; the scheduler runs it either way.
fn build(mut server: JennyServer) -> Result<(JennyServer, SlaEscalation)> {
    let config: HelpdeskConfig = server
        .context()
        .app_section("helpdesk")
        .context("set applications.helpdesk, as examples/helpdesk/config.yaml does")?;

    // ANCHOR: authentication
    // --- who is calling: people's JWTs, integrations' signed keys --------------------
    let keys = server
        .signed_keys()
        .context("set security.signed_keys, as examples/helpdesk/config.yaml does")?;
    let authenticator: Arc<dyn Authenticator> = Arc::new(
        AuthenticationConfig::default()
            .with_jwt_enabled(config.authentication.auth_context_config()?)
            .with_signed_keys_enabled(keys),
    );
    // Also what guards `/j/scopes` and `/j/keys`, which jenny serves once it is set.
    server.with_authenticator(authenticator.clone());
    // ANCHOR_END: authentication

    // --- driven adapters ----------------------------------------------------------------
    // ANCHOR: stores
    let postgres = server.postgres()?.context(
        "the helpdesk keeps its state in Postgres: set persistence.postgres.url, best as \
         JENNY__PERSISTENCE__POSTGRES__URL",
    )?;
    // The agents' table, embedded in the binary and run in `bind`, before jenny's
    // tables and before serving. Relative to `crates/jenny`, where cargo builds this
    // example; a service of its own writes `sqlx::migrate!()`.
    postgres.migrate(sqlx::migrate!("../../examples/helpdesk/migrations"));
    let tickets: Arc<TicketStore> = Arc::new(
        postgres
            .documents_in::<Ticket>("tickets")
            .queryable(TICKET_QUERYABLE),
    );
    let agents: Arc<AgentStore> =
        Arc::new(postgres.table::<Agent>("agents").queryable(AGENT_QUERYABLE));
    let notifications: Arc<NotificationStore> = Arc::new(
        postgres
            .documents_in::<Notification>("notifications")
            .queryable(NOTIFICATION_QUERYABLE),
    );
    // Tenants, teams and memberships, beside the tickets. Attached to the
    // `security.policies` authorizer before `bind` loads its schema; the same stores
    // are the port the use cases read a team's tenant from: one tree for both.
    let scopes = StoreScopes::new(
        postgres.documents::<Scope>(),
        postgres.documents::<Membership>(),
    );
    server.with_scopes(scopes.clone())?;
    let scopes: Arc<dyn Scopes> = Arc::new(scopes);
    let attachments = server.objects()?.context(
        "attachments are kept in object storage: set objects.url, best as JENNY__OBJECTS__URL",
    )?;
    // ANCHOR_END: stores

    // ANCHOR: events
    // What use cases raise events through. With the outbox, a store keeps them with
    // the write, and the relay hands them to the bus; the gateway forwards every
    // `<namespace>.*` topic to the stream, as `<stream>.<namespace>.<event name>`.
    let events = server.events()?;
    let nats = server.nats().context(
        "events go to NATS JetStream: set messaging.nats.url, best as JENNY__MESSAGING__NATS__URL",
    )?;
    let namespace = server.namespace();
    server.subscribe(nats.gateway(
        config.events_stream.clone(),
        format!("{namespace}.*").as_str(),
    ))?;
    // ANCHOR_END: events
    // From `security.policies`; already the server's authorizer, so the task and the
    // notifier are asked through it too.
    let authorizer: Arc<dyn Authorizer> = server
        .policies()
        .context("set security.policies, as examples/helpdesk/config.yaml does")?
        .clone();

    // --- application ----------------------------------------------------------------------
    let tickets_cases = Tickets::new(tickets.clone(), scopes.clone(), attachments, events);
    let agents_cases = Agents::new(agents.clone(), scopes.clone());
    let notifications_cases = Notifications::new(notifications, tickets, agents, scopes);

    // --- driving adapters: JetStream, the clock, HTTP -------------------------------------
    let server = server.register_messaging(adapter::inbound::events::escalations(
        notifications_cases.clone(),
        &config.events_stream,
        &namespace,
    )?);
    let sla = SlaEscalation::new(tickets_cases.clone());
    let server = server.schedule(ScheduledTask::new(
        "sla-escalation",
        sla.clone(),
        &config.sla_schedule,
    )?);
    // JSON Patch before mounting: every route with a GET and a PUT answers PATCH too.
    // Authentication after: it wraps what was mounted before it.
    let rest = RestAdapter::new("helpdesk")?
        .describe("Support tickets of tenants and their teams")
        .accept_json_patch()?
        .mount(adapter::inbound::rest::routes(
            tickets_cases,
            agents_cases,
            notifications_cases,
            authorizer,
        ))?
        .layer(Authentication::required(authenticator));

    Ok((server.register(rest)?, sla))
}
// ANCHOR_END: composition

#[tokio::main]
async fn main() -> Result<()> {
    let (server, _) = build(JennyServer::from_args(jenny::service!())?)?;
    server.run().await
}
