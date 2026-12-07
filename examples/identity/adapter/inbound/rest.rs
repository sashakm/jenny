//! HTTP in: the DTOs, the routes, and the authorizer each request's context carries.
//!
//! | Route | Use case | Cedar is asked |
//! |---|---|---|
//! | `GET /api/me` | [`me`](Accounts::me) | nothing: the caller's own attributes |
//! | `POST /api/departments/{department}/reports` | [`file`](Reports::file) | `file-report` on the new `Report` |
//! | `GET /api/departments/{department}/reports` | [`list`](Reports::list) | `list-reports` on the department's `Reports` |
//! | `GET /api/reports/{id}` | [`fetch`](Reports::fetch) | `read-report` on the `Report` |
//!
//! **No route gate.** jenny-rest's `Authorization` layer asks Cedar about the route
//! template, an HTTP method on `Route::"…"`. A key restricted to `read-report` (ADR-023)
//! is held to that action on every question Cedar is asked, so the gate would refuse it
//! every route. The use cases ask about the report itself instead, and this adapter
//! hands them the authorizer to ask. Authentication still guards every route.

use std::sync::Arc;

use axum::extract::{Path, State};
use jenny::rest::{ApiResult, Body, Ctx, Listing, Routes, StatusCode, Versioned};
use jenny::{Authorizer, Context, DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::application::accounts::{Account, Accounts};
use crate::application::reports::Reports;
use crate::domain::model::{Department, Report, ReportId, Title};

/// A new report.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct NewReport {
    #[dto(tag = 1, example = "Q3 travel costs")]
    title: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct ReportResponse {
    #[dto(tag = 1)]
    id: String,
    #[dto(tag = 2)]
    department: String,
    #[dto(tag = 3)]
    title: String,
    /// The author's id.
    #[dto(tag = 4)]
    author: String,
    /// The display name the author had set when filing.
    #[dto(tag = 5)]
    author_name: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct ReportList {
    #[dto(tag = 1)]
    items: Vec<ReportResponse>,
}

impl From<&Report> for ReportResponse {
    fn from(report: &Report) -> Self {
        Self {
            id: report.id().to_string(),
            department: report.department().as_str().to_string(),
            title: report.title().as_str().to_string(),
            author: report.author().id.clone(),
            author_name: report.author().name.clone(),
        }
    }
}

/// What `GET /api/me` answers. Plain serde, not a `Dto`: its maps are free-form.
#[derive(Debug, Serialize)]
pub struct AccountResponse {
    id: String,
    credential: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actions: Option<Vec<String>>,
    attributes: std::collections::BTreeMap<String, Value>,
    claimed: std::collections::BTreeMap<String, Value>,
}

impl From<Account> for AccountResponse {
    fn from(account: Account) -> Self {
        Self {
            id: account.id,
            credential: account.credential,
            actions: account.actions,
            attributes: account.attributes,
            claimed: account.claimed,
        }
    }
}

/// The use cases, and the authorizer every request's context carries to them.
#[derive(Clone)]
struct Api {
    accounts: Accounts,
    reports: Reports,
    authorizer: Arc<dyn Authorizer>,
}

impl Api {
    /// The request's context, with the authorizer attached: what the `Authorization`
    /// layer would have done, without asking about the route.
    fn context(&self, cx: Ctx) -> Context {
        cx.into_inner().with_authorizer(self.authorizer.clone())
    }
}

async fn me(State(api): State<Api>, cx: Ctx) -> ApiResult<axum::Json<AccountResponse>> {
    let account = api.accounts.me(&api.context(cx)).await?;
    Ok(axum::Json(account.into()))
}

async fn file(
    State(api): State<Api>,
    Path(department): Path<String>,
    cx: Ctx,
    Body(dto): Body<NewReport>,
) -> ApiResult<(StatusCode, Versioned<Body<ReportResponse>>)> {
    dto.validate().map_err(DomainError::from)?;
    let cx = api.context(cx);
    let report = api
        .reports
        .file(Department::new(department)?, Title::new(dto.title)?, &cx)
        .await?;
    Ok((
        StatusCode::CREATED,
        Versioned::new(report.version(), Body(ReportResponse::from(&*report))),
    ))
}

async fn list(
    State(api): State<Api>,
    Path(department): Path<String>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<ReportList>> {
    let cx = api.context(cx);
    let found = api
        .reports
        .list(Department::new(department)?, listing.into_inner(), &cx)
        .await?;
    Ok(Body(ReportList {
        items: found.iter().map(ReportResponse::from).collect(),
    }))
}

async fn fetch(
    State(api): State<Api>,
    Path(id): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<ReportResponse>>> {
    let cx = api.context(cx);
    let report = api.reports.fetch(id.parse::<ReportId>()?, &cx).await?;
    Ok(Versioned::new(
        report.version(),
        Body(ReportResponse::from(&*report)),
    ))
}

/// The account and report routes, asking `authorizer` through the use cases.
pub fn routes(accounts: Accounts, reports: Reports, authorizer: Arc<dyn Authorizer>) -> Routes {
    Routes::new("reports")
        .describe("Who you are, and the reports of your department")
        .get("/me", me)
        .post("/departments/{department}/reports", file)
        .get("/departments/{department}/reports", list)
        .get("/reports/{id}", fetch)
        .with_state(Api {
            accounts,
            reports,
            authorizer,
        })
}
