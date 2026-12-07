//! HTTP in: the DTOs, the routes, and the authorizer each request's context carries.
//!
//! | Route | Use case | Cedar is asked |
//! |---|---|---|
//! | `POST /api/teams/{team}/tickets` | [`open`](Tickets::open) | `ticket.open` on the new `Ticket` |
//! | `GET /api/teams/{team}/tickets` | [`list`](Tickets::list) | `ticket.list` on the team's `Tickets` |
//! | `GET /api/tickets/{id}` | [`fetch`](Tickets::fetch) | `ticket.read` |
//! | `PUT /api/tickets/{id}` | [`edit`](Tickets::edit) | `ticket.update` |
//! | `PATCH /api/tickets/{id}`, derived | [`fetch`](Tickets::fetch), then [`edit`](Tickets::edit) | `ticket.read`, then `ticket.update` |
//! | `POST /api/tickets/{id}/comments` | [`comment`](Tickets::comment) | `ticket.comment` |
//! | `POST /api/tickets/{id}/escalate` | [`escalate`](Tickets::escalate) | `ticket.escalate` |
//! | `POST /api/tickets/{id}/resolve` | [`resolve`](Tickets::resolve) | `ticket.resolve` |
//! | `PUT /api/tickets/{id}/attachments/{name}` | [`attach`](Tickets::attach) | `ticket.attach` |
//! | `GET /api/tickets/{id}/attachments/{name}` | [`attachment`](Tickets::attachment) | `ticket.read` |
//! | `GET /api/tickets/{id}/notifications` | [`of_ticket`](Notifications::of_ticket) | `ticket.read` |
//! | `PUT /api/teams/{team}/agents/{agent}` | [`register`](Agents::register) | `agent.manage` on the `Agent` |
//! | `GET /api/teams/{team}/agents` | [`list`](Agents::list) | `agent.list` on the team's `Agents` |
//!
//! **No route gate.** jenny-rest's `Authorization` layer asks Cedar about the route
//! template (`Route::"/api/tickets/{id}"`), which is in no team. A key held to a tenant
//! (ADR-023) is held to it on every question Cedar is asked, so the gate would refuse
//! it every route. The use cases ask about the ticket itself instead, inside its team,
//! and this adapter hands them the authorizer to ask. Authentication still guards every
//! route (`main.rs`).
//!
//! **JSON Patch.** The adapter accepts JSON Patch (`main.rs`), so a ticket, which has a
//! GET and a PUT, answers `PATCH` too, derived from those two (ADR-014). `fetch` sends
//! the version as an `ETag` and `update` takes `If-Match`, so a patch fails with 412
//! rather than overwrite a change made in between. [`TicketUpdate`] accepts the whole
//! [`TicketResponse`] and changes only subject, description and priority: a patch that
//! touches `status` is refused with 422, not silently dropped. An attachment has a GET
//! and a PUT as well, but it is a file, not JSON, so its derived PATCH answers 415
//! (ADR-018).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use jenny::domain::ScopeId;
use jenny::port::Blob;
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Listing, Routes, StatusCode, Versioned};
use jenny::{Authorizer, Context, DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::agents::Agents;
use crate::application::notifications::Notifications;
use crate::application::tickets::{EditTicket, OpenTicket, Tickets};
use crate::domain::model::agent::{Agent, AgentId, AgentName};
use crate::domain::model::notification::Notification;
use crate::domain::model::ticket::{AttachmentName, Priority, Subject, Text, Ticket, TicketId};

/// A ticket to open.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    #[dto(tag = 1, example = "Cannot log in")]
    subject: String,
    /// What happened; empty when left out.
    #[dto(tag = 2)]
    #[serde(default)]
    description: String,
    /// `low`, `normal`, `high` or `urgent`.
    #[dto(tag = 3, example = "high")]
    priority: String,
}

/// What an edit sets. It accepts a whole [`TicketResponse`], so that a JSON Patch
/// applies to exactly what a client read; the other fields are ignored, and a patch
/// that changes one of them is refused.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct TicketUpdate {
    #[dto(tag = 1, example = "Cannot log in since the update")]
    subject: String,
    #[dto(tag = 2)]
    #[serde(default)]
    description: String,
    /// `low`, `normal`, `high` or `urgent`.
    #[dto(tag = 3, example = "urgent")]
    priority: String,
}

/// A message in a ticket's conversation.
#[derive(Debug, Default, Serialize, Dto)]
pub struct CommentResponse {
    #[dto(tag = 1)]
    author: String,
    #[dto(tag = 2)]
    body: String,
    #[dto(tag = 3)]
    at: DateTime<Utc>,
}

/// A ticket as clients read it.
#[derive(Debug, Default, Serialize, Dto)]
pub struct TicketResponse {
    #[dto(tag = 1)]
    id: Uuid,
    /// The team's scope id.
    #[dto(tag = 2)]
    team: String,
    #[dto(tag = 3)]
    subject: String,
    #[dto(tag = 4)]
    description: String,
    /// `low`, `normal`, `high` or `urgent`.
    #[dto(tag = 5)]
    priority: String,
    /// `open`, `pending`, `escalated` or `resolved`.
    #[dto(tag = 6)]
    status: String,
    #[dto(tag = 7)]
    requester: String,
    #[dto(tag = 8)]
    opened_at: DateTime<Utc>,
    /// When a first answer is due.
    #[dto(tag = 9)]
    sla_due_at: DateTime<Utc>,
    #[dto(tag = 10)]
    comments: Vec<CommentResponse>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct TicketList {
    #[dto(tag = 1)]
    items: Vec<TicketResponse>,
}

/// A reply, or more about the problem.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct CommentRequest {
    #[dto(tag = 1, example = "Could you send a screenshot?")]
    body: String,
}

/// Who an agent is shown as.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct AgentRequest {
    #[dto(tag = 1, example = "Alice Martin")]
    name: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct AgentResponse {
    #[dto(tag = 1)]
    id: String,
    #[dto(tag = 2)]
    team: String,
    #[dto(tag = 3)]
    name: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct AgentList {
    #[dto(tag = 1)]
    items: Vec<AgentResponse>,
}

/// A team was told of an escalation.
#[derive(Debug, Default, Serialize, Dto)]
pub struct NotificationResponse {
    /// The id of the `ticket.escalated` event it answers.
    #[dto(tag = 1)]
    id: Uuid,
    /// `agent` or `sla`.
    #[dto(tag = 2)]
    reason: String,
    #[dto(tag = 3)]
    recipients: Vec<String>,
    #[dto(tag = 4)]
    at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct NotificationList {
    #[dto(tag = 1)]
    items: Vec<NotificationResponse>,
}

impl From<&Ticket> for TicketResponse {
    fn from(ticket: &Ticket) -> Self {
        Self {
            id: ticket.id().as_uuid(),
            team: ticket.team().to_string(),
            subject: ticket.subject().as_str().to_string(),
            description: ticket.description().as_str().to_string(),
            priority: ticket.priority().as_str().to_string(),
            status: ticket.status().as_str().to_string(),
            requester: ticket.requester().to_string(),
            opened_at: ticket.opened_at(),
            sla_due_at: ticket.sla_due_at(),
            comments: ticket
                .comments()
                .iter()
                .map(|comment| CommentResponse {
                    author: comment.author.clone(),
                    body: comment.body.as_str().to_string(),
                    at: comment.at,
                })
                .collect(),
        }
    }
}

impl From<&Agent> for AgentResponse {
    fn from(agent: &Agent) -> Self {
        Self {
            id: agent.id().to_string(),
            team: agent.team().to_string(),
            name: agent.name().as_str().to_string(),
        }
    }
}

impl From<&Notification> for NotificationResponse {
    fn from(notification: &Notification) -> Self {
        Self {
            id: notification.id().as_uuid(),
            reason: notification.reason().as_str().to_string(),
            recipients: notification
                .recipients()
                .iter()
                .map(ToString::to_string)
                .collect(),
            at: notification.at(),
        }
    }
}

impl TryFrom<OpenRequest> for OpenTicket {
    type Error = DomainError;

    fn try_from(dto: OpenRequest) -> Result<Self, Self::Error> {
        dto.validate()?;
        Ok(OpenTicket {
            subject: Subject::new(dto.subject)?,
            description: Text::new(dto.description)?,
            priority: dto.priority.parse::<Priority>()?,
        })
    }
}

impl TryFrom<TicketUpdate> for EditTicket {
    type Error = DomainError;

    fn try_from(dto: TicketUpdate) -> Result<Self, Self::Error> {
        dto.validate()?;
        Ok(EditTicket {
            subject: Subject::new(dto.subject)?,
            description: Text::new(dto.description)?,
            priority: dto.priority.parse::<Priority>()?,
        })
    }
}

/// The use cases, and the authorizer every request's context carries to them.
#[derive(Clone)]
struct Api {
    tickets: Tickets,
    agents: Agents,
    notifications: Notifications,
    authorizer: Arc<dyn Authorizer>,
}

impl Api {
    /// The request's context, with the authorizer attached: what the `Authorization`
    /// layer would have done, without asking about the route.
    fn context(&self, cx: Ctx) -> Context {
        cx.into_inner().with_authorizer(self.authorizer.clone())
    }
}

/// A ticket's id from a path. One that is not a UUID names no ticket.
fn ticket_id(raw: &str) -> Result<TicketId, DomainError> {
    Uuid::parse_str(raw)
        .map(TicketId::from_uuid)
        .map_err(|_| DomainError::not_found())
}

fn versioned(ticket: &jenny::Loaded<Ticket>) -> Versioned<Body<TicketResponse>> {
    Versioned::new(ticket.version(), Body(TicketResponse::from(&**ticket)))
}

async fn open(
    State(api): State<Api>,
    Path(team): Path<String>,
    cx: Ctx,
    Body(dto): Body<OpenRequest>,
) -> ApiResult<(StatusCode, Versioned<Body<TicketResponse>>)> {
    let cmd = OpenTicket::try_from(dto)?;
    let cx = api.context(cx);
    let ticket = api.tickets.open(ScopeId::new(team)?, cmd, &cx).await?;
    Ok((StatusCode::CREATED, versioned(&ticket)))
}

async fn list(
    State(api): State<Api>,
    Path(team): Path<String>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<TicketList>> {
    let cx = api.context(cx);
    let found = api
        .tickets
        .list(ScopeId::new(team)?, listing.into_inner(), &cx)
        .await?;
    Ok(Body(TicketList {
        items: found.iter().map(TicketResponse::from).collect(),
    }))
}

async fn fetch(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<TicketResponse>>> {
    let cx = api.context(cx);
    let ticket = api.tickets.fetch(ticket_id(&id)?, &cx).await?;
    Ok(versioned(&ticket))
}

async fn update(
    State(api): State<Api>,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<TicketUpdate>,
) -> ApiResult<Versioned<Body<TicketResponse>>> {
    let cmd = EditTicket::try_from(dto)?;
    let cx = api.context(cx);
    let ticket = api
        .tickets
        .edit(ticket_id(&id)?, cmd, expected, &cx)
        .await?;
    Ok(versioned(&ticket))
}

async fn comment(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
    Body(dto): Body<CommentRequest>,
) -> ApiResult<Versioned<Body<TicketResponse>>> {
    dto.validate().map_err(DomainError::from)?;
    let cx = api.context(cx);
    let ticket = api
        .tickets
        .comment(ticket_id(&id)?, Text::new(dto.body)?, &cx)
        .await?;
    Ok(versioned(&ticket))
}

async fn escalate(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<TicketResponse>>> {
    let cx = api.context(cx);
    let ticket = api.tickets.escalate(ticket_id(&id)?, &cx).await?;
    Ok(versioned(&ticket))
}

async fn resolve(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<TicketResponse>>> {
    let cx = api.context(cx);
    let ticket = api.tickets.resolve(ticket_id(&id)?, &cx).await?;
    Ok(versioned(&ticket))
}

/// The body as it came, with its media type: an attachment is whatever the client sent.
async fn attach(
    State(api): State<Api>,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
    cx: Ctx,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let mut file = Blob::new(body);
    if let Some(media) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        file = file.with_content_type(media);
    }
    let cx = api.context(cx);
    api.tickets
        .attach(ticket_id(&id)?, AttachmentName::new(name)?, file, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ANCHOR: download
async fn attachment(
    State(api): State<Api>,
    Path((id, name)): Path<(String, String)>,
    cx: Ctx,
) -> ApiResult<Response> {
    let cx = api.context(cx);
    let file = api
        .tickets
        .attachment(ticket_id(&id)?, AttachmentName::new(name)?, &cx)
        .await?;
    let media = file
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();
    // Whatever the uploader said it is, a browser saves it rather than renders it in the
    // API's origin, and does not guess another type.
    let headers = [
        (CONTENT_TYPE, media),
        (CONTENT_DISPOSITION, "attachment".to_string()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
    ];
    Ok((headers, file.into_bytes()).into_response())
}
// ANCHOR_END: download

async fn list_notifications(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Body<NotificationList>> {
    let cx = api.context(cx);
    let found = api.notifications.of_ticket(ticket_id(&id)?, &cx).await?;
    Ok(Body(NotificationList {
        items: found.iter().map(NotificationResponse::from).collect(),
    }))
}

async fn register_agent(
    State(api): State<Api>,
    Path((team, agent)): Path<(String, String)>,
    cx: Ctx,
    Body(dto): Body<AgentRequest>,
) -> ApiResult<Versioned<Body<AgentResponse>>> {
    dto.validate().map_err(DomainError::from)?;
    let cx = api.context(cx);
    let agent = api
        .agents
        .register(
            ScopeId::new(team)?,
            AgentId::new(agent)?,
            AgentName::new(dto.name)?,
            &cx,
        )
        .await?;
    Ok(Versioned::new(
        agent.version(),
        Body(AgentResponse::from(&*agent)),
    ))
}

async fn list_agents(
    State(api): State<Api>,
    Path(team): Path<String>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<AgentList>> {
    let cx = api.context(cx);
    let found = api
        .agents
        .list(ScopeId::new(team)?, listing.into_inner(), &cx)
        .await?;
    Ok(Body(AgentList {
        items: found.iter().map(AgentResponse::from).collect(),
    }))
}

/// The helpdesk's routes, asking `authorizer` through the use cases.
pub fn routes(
    tickets: Tickets,
    agents: Agents,
    notifications: Notifications,
    authorizer: Arc<dyn Authorizer>,
) -> Routes {
    Routes::new("tickets")
        .describe("Tickets of the teams of tenants, their conversation, files and escalations")
        .post("/teams/{team}/tickets", open)
        .get("/teams/{team}/tickets", list)
        .get("/tickets/{id}", fetch)
        .put("/tickets/{id}", update)
        .post("/tickets/{id}/comments", comment)
        .post("/tickets/{id}/escalate", escalate)
        .post("/tickets/{id}/resolve", resolve)
        .get("/tickets/{id}/attachments/{name}", attachment)
        .put("/tickets/{id}/attachments/{name}", attach)
        .get("/tickets/{id}/notifications", list_notifications)
        .put("/teams/{team}/agents/{agent}", register_agent)
        .get("/teams/{team}/agents", list_agents)
        .with_state(Api {
            tickets,
            agents,
            notifications,
            authorizer,
        })
}
