//! HTTP in: the DTOs, the routes, and the authorizer each request's context carries.
//!
//! | Route | Use case | Cedar is asked |
//! |---|---|---|
//! | `POST /api/projects/{project}/issues` | [`file`](Issues::file) | `write-issue` on the new `Issue` |
//! | `GET /api/projects/{project}/issues` | [`list`](Issues::list) | `list-issues` on the project's `Issues` |
//! | `GET /api/issues/{id}` | [`fetch`](Issues::fetch) | `read-issue` on the `Issue` |
//! | `PUT /api/issues/{id}` | [`edit`](Issues::edit) | `write-issue` |
//! | `DELETE /api/issues/{id}` | [`delete`](Issues::delete) | `delete-issue` |
//!
//! **No route gate.** jenny-rest's `Authorization` layer asks Cedar about the route
//! template (`Route::"/api/issues/{id}"`), which is in no project. A key scoped to a
//! project (ADR-023) is held to that scope on every question Cedar is asked, so the
//! gate would refuse it every route. The use cases ask about the issue itself instead,
//! inside its project, and this adapter hands them the authorizer to ask, as jenny's own
//! `scopes` endpoint group does. Authentication still guards every route.

use std::sync::Arc;

use axum::extract::{Path, State};
use jenny::domain::ScopeId;
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Listing, Routes, StatusCode, Versioned};
use jenny::{Authorizer, Context, DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};

use crate::application::issues::{EditIssue, Issues};
use crate::domain::model::{Issue, IssueId, Status, Title};

/// A new issue.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct NewIssue {
    #[dto(tag = 1, example = "Login fails on Safari")]
    title: String,
}

/// What an edit sets: the whole of what a client may change.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct IssueUpdate {
    #[dto(tag = 1, example = "Login fails on Safari 17")]
    title: String,
    /// `open` or `closed`.
    #[dto(tag = 2, example = "closed")]
    status: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct IssueResponse {
    #[dto(tag = 1)]
    id: String,
    /// The project's scope id.
    #[dto(tag = 2)]
    project: String,
    #[dto(tag = 3)]
    title: String,
    #[dto(tag = 4)]
    status: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct IssueList {
    #[dto(tag = 1)]
    items: Vec<IssueResponse>,
}

impl From<&Issue> for IssueResponse {
    fn from(issue: &Issue) -> Self {
        Self {
            id: issue.id().to_string(),
            project: issue.project().to_string(),
            title: issue.title().as_str().to_string(),
            status: issue.status().as_str().to_string(),
        }
    }
}

/// The use cases, and the authorizer every request's context carries to them.
#[derive(Clone)]
struct Api {
    issues: Issues,
    authorizer: Arc<dyn Authorizer>,
}

impl Api {
    /// The request's context, with the authorizer attached: what the `Authorization`
    /// layer would have done, without asking about the route.
    fn context(&self, cx: Ctx) -> Context {
        cx.into_inner().with_authorizer(self.authorizer.clone())
    }
}

async fn file(
    State(api): State<Api>,
    Path(project): Path<String>,
    cx: Ctx,
    Body(dto): Body<NewIssue>,
) -> ApiResult<(StatusCode, Versioned<Body<IssueResponse>>)> {
    dto.validate().map_err(DomainError::from)?;
    let cx = api.context(cx);
    let issue = api
        .issues
        .file(ScopeId::new(project)?, Title::new(dto.title)?, &cx)
        .await?;
    Ok((
        StatusCode::CREATED,
        Versioned::new(issue.version(), Body(IssueResponse::from(&*issue))),
    ))
}

async fn list(
    State(api): State<Api>,
    Path(project): Path<String>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<IssueList>> {
    let cx = api.context(cx);
    let found = api
        .issues
        .list(ScopeId::new(project)?, listing.into_inner(), &cx)
        .await?;
    Ok(Body(IssueList {
        items: found.iter().map(IssueResponse::from).collect(),
    }))
}

async fn fetch(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<IssueResponse>>> {
    let cx = api.context(cx);
    let issue = api.issues.fetch(id.parse::<IssueId>()?, &cx).await?;
    Ok(Versioned::new(
        issue.version(),
        Body(IssueResponse::from(&*issue)),
    ))
}

async fn edit(
    State(api): State<Api>,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<IssueUpdate>,
) -> ApiResult<Versioned<Body<IssueResponse>>> {
    dto.validate().map_err(DomainError::from)?;
    let cmd = EditIssue {
        title: Title::new(dto.title)?,
        status: dto.status.parse::<Status>()?,
    };
    let cx = api.context(cx);
    let issue = api
        .issues
        .edit(id.parse::<IssueId>()?, cmd, expected, &cx)
        .await?;
    Ok(Versioned::new(
        issue.version(),
        Body(IssueResponse::from(&*issue)),
    ))
}

async fn delete(
    State(api): State<Api>,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    let cx = api.context(cx);
    api.issues
        .delete(id.parse::<IssueId>()?, expected, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The issue routes, asking `authorizer` through the use cases.
pub fn issues(issues: Issues, authorizer: Arc<dyn Authorizer>) -> Routes {
    Routes::new("issues")
        .describe("Issues, in the projects of tenants and teams")
        .post("/projects/{project}/issues", file)
        .get("/projects/{project}/issues", list)
        .get("/issues/{id}", fetch)
        .put("/issues/{id}", edit)
        .delete("/issues/{id}", delete)
        .with_state(Api { issues, authorizer })
}
