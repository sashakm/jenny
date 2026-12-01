//! Managing stored scopes and memberships over HTTP (ADR-025): the `scopes` endpoint
//! group, under `<framework_path>/scopes`.
//!
//! Served when scopes are configured ([`JennyServer::with_scopes`](crate::JennyServer::with_scopes),
//! or `security.scopes.store`), with [`with_authenticator`](crate::JennyServer::with_authenticator)
//! and an authorizer to gate them. It stays on the API listener with a management one:
//! the people who manage a scope are its users, and Cedar decides who they are. Every
//! route is a [`ScopeAdmin`] use case, and asks Cedar about `Scope::"<id>"`:
//!
//! | Route | Use case | Action | Answers |
//! |---|---|---|---|
//! | `POST /scopes` | [`create`](ScopeAdmin::create) | `"create-scope"` on each parent, or on the new scope | `201`, the scope, its version as the `ETag` |
//! | `GET /scopes/{id}` | [`read`](ScopeAdmin::read) | `"read-scope"` | `200`, the scope and its direct `members` |
//! | `PUT /scopes/{id}/parents` | [`set_parents`](ScopeAdmin::set_parents) | `"update-scope"` on it and on each parent added or removed | `200`, the scope |
//! | `DELETE /scopes/{id}` | [`delete`](ScopeAdmin::delete) | `"delete-scope"` | `204` |
//! | `PUT /scopes/{id}/members/{principal}` | [`add_member`](ScopeAdmin::add_member) | `"add-member"` | `204` |
//! | `DELETE /scopes/{id}/members/{principal}` | [`remove_member`](ScopeAdmin::remove_member) | `"remove-member"` | `204` |
//!
//! ```sh
//! curl -X POST localhost:8000/j/scopes -H "authorization: Bearer $TOKEN" \
//!   -H 'content-type: application/json' -d '{"id": "acme.sales", "parents": ["acme"], "name": "Sales"}'
//! curl -X PUT localhost:8000/j/scopes/acme.sales/members/u-1 -H "authorization: Bearer $TOKEN"
//! ```
//!
//! `{principal}` is a user's id; `?kind=system` names a system principal
//! (`<service>/<component>`, `/` written `%2F`). `PUT …/parents` and `DELETE` take an
//! `If-Match` with the version read (`412` when it has moved on).
//!
//! Failures are [`Problem`]s: `400` for a body or id that does not parse, or a parent
//! that does not exist; `401` without credentials; `403` when Cedar denies; `404` for a
//! scope that does not exist; `409` for a scope that exists already, a parent that would
//! close a cycle, or a delete while the scope has children or members.

use std::collections::BTreeSet;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::Deserialize;
use std::sync::Arc;

use axum::Json;
use jenny_core::domain::DomainError;
use jenny_core::domain::scope::{Member, MemberKind, Scope, ScopeId};
use jenny_core::port::outbound::{Authenticator, Authorizer};
use jenny_core::scopes::ScopeAdmin;
use jenny_rest::security::Authentication;
use jenny_rest::{Ctx, IfMatch, Problem, Versioned};

/// The table `security.scopes.store: postgres` keeps scopes in.
pub const SCOPES_TABLE: &str = "jenny_scopes";
/// The table `security.scopes.store: postgres` keeps memberships in.
pub const MEMBERSHIPS_TABLE: &str = "jenny_scope_memberships";

/// The bucket `security.scopes.store: nats` keeps scopes in, for `namespace`.
pub fn scopes_bucket(namespace: &str) -> String {
    format!("{namespace}-scopes")
}

/// The bucket `security.scopes.store: nats` keeps memberships in, for `namespace`.
pub fn memberships_bucket(namespace: &str) -> String {
    format!("{namespace}-scope-memberships")
}

#[derive(Clone)]
struct Admin {
    scopes: ScopeAdmin,
    authorizer: Arc<dyn Authorizer>,
}

/// The routes under `prefix`, behind `authenticator`.
pub(crate) fn router(
    scopes: ScopeAdmin,
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    prefix: &str,
) -> Router {
    let root = if prefix.is_empty() { "/" } else { prefix };
    Router::new()
        .route(root, post(create))
        .route(&format!("{prefix}/{{id}}"), get(read).delete(delete))
        .route(&format!("{prefix}/{{id}}/parents"), put(set_parents))
        .route(
            &format!("{prefix}/{{id}}/members/{{principal}}"),
            put(add_member).delete(remove_member),
        )
        .with_state(Admin { scopes, authorizer })
        .layer(Authentication::required(authenticator))
}

/// `POST /scopes`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewScope {
    id: String,
    #[serde(default)]
    parents: BTreeSet<String>,
    #[serde(default)]
    open_grants: bool,
    #[serde(default)]
    name: Option<String>,
}

/// `?kind=` on the member routes: `user`, the default, or `system`. Anything else is a
/// `Problem`, not axum's own rejection.
fn kind(query: Option<String>) -> Result<MemberKind, Problem> {
    let mut kind = MemberKind::User;
    for pair in query.as_deref().unwrap_or_default().split('&') {
        match pair {
            "" => {}
            "kind=user" => kind = MemberKind::User,
            "kind=system" => kind = MemberKind::System,
            other => {
                return Err(Problem::invalid(format!(
                    "unknown query `{other}`: a member route takes `kind=user` (the default) or \
                     `kind=system`"
                )));
            }
        }
    }
    Ok(kind)
}

fn scope_id(raw: &str) -> Result<ScopeId, Problem> {
    ScopeId::new(raw).map_err(Problem::from)
}

fn problem(error: DomainError) -> Response {
    Problem::from(error).into_response()
}

fn body<T: for<'de> Deserialize<'de>>(body: &Bytes, what: &str) -> Result<T, Problem> {
    serde_json::from_slice(body).map_err(|e| Problem::invalid(format!("invalid {what}: {e}")))
}

impl Admin {
    fn context(&self, cx: Ctx) -> jenny_core::port::Context {
        cx.into_inner().with_authorizer(self.authorizer.clone())
    }
}

async fn create(State(admin): State<Admin>, cx: Ctx, raw: Bytes) -> Response {
    let new: NewScope = match body(&raw, "scope") {
        Ok(new) => new,
        Err(problem) => return problem.into_response(),
    };
    let mut scope = match scope_id(&new.id) {
        Ok(id) => Scope::new(id).with_open_grants(new.open_grants),
        Err(problem) => return problem.into_response(),
    };
    if let Some(name) = new.name {
        scope = scope.with_name(name);
    }
    for parent in &new.parents {
        match scope_id(parent) {
            Ok(parent) => scope = scope.with_parent(parent),
            Err(problem) => return problem.into_response(),
        }
    }
    let cx = admin.context(cx);
    match admin.scopes.create(scope, &cx).await {
        Ok(saved) => Versioned::new(
            saved.version(),
            (StatusCode::CREATED, Json(saved.into_inner())),
        )
        .into_response(),
        Err(e) => problem(e),
    }
}

async fn read(State(admin): State<Admin>, cx: Ctx, Path(id): Path<String>) -> Response {
    let id = match scope_id(&id) {
        Ok(id) => id,
        Err(problem) => return problem.into_response(),
    };
    let cx = admin.context(cx);
    match admin.scopes.read(&id, &cx).await {
        Ok(view) => Versioned::new(view.version, Json(view)).into_response(),
        Err(e) => problem(e),
    }
}

async fn set_parents(
    State(admin): State<Admin>,
    cx: Ctx,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
    raw: Bytes,
) -> Response {
    let id = match scope_id(&id) {
        Ok(id) => id,
        Err(problem) => return problem.into_response(),
    };
    let parents: Vec<String> = match body(&raw, "parents: a JSON array of scope ids") {
        Ok(parents) => parents,
        Err(problem) => return problem.into_response(),
    };
    let parents = match parents
        .iter()
        .map(|parent| scope_id(parent))
        .collect::<Result<BTreeSet<_>, _>>()
    {
        Ok(parents) => parents,
        Err(problem) => return problem.into_response(),
    };
    let cx = admin.context(cx);
    match admin.scopes.set_parents(&id, parents, expected, &cx).await {
        Ok(saved) => Versioned::new(saved.version(), Json(saved.into_inner())).into_response(),
        Err(e) => problem(e),
    }
}

async fn delete(
    State(admin): State<Admin>,
    cx: Ctx,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
) -> Response {
    let id = match scope_id(&id) {
        Ok(id) => id,
        Err(problem) => return problem.into_response(),
    };
    let cx = admin.context(cx);
    match admin.scopes.delete(&id, expected, &cx).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => problem(e),
    }
}

/// The scope and member a member route names.
fn member_route(
    (id, principal): (String, String),
    query: Option<String>,
) -> Result<(ScopeId, Member), Problem> {
    let id = scope_id(&id)?;
    let kind = kind(query)?;
    if principal.is_empty() {
        return Err(Problem::invalid("a member's id must not be empty"));
    }
    let member = match kind {
        MemberKind::User => Member::user(principal),
        MemberKind::System => match principal.split_once('/') {
            Some((service, component)) if !service.is_empty() && !component.is_empty() => {
                Member::system(service, component)
            }
            _ => {
                return Err(Problem::invalid(
                    "a system principal is `<service>/<component>` (`/` written `%2F`)",
                ));
            }
        },
    };
    Ok((id, member))
}

async fn add_member(
    State(admin): State<Admin>,
    cx: Ctx,
    Path(path): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (id, member) = match member_route(path, query) {
        Ok(route) => route,
        Err(problem) => return problem.into_response(),
    };
    let cx = admin.context(cx);
    match admin.scopes.add_member(&id, member, &cx).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => problem(e),
    }
}

async fn remove_member(
    State(admin): State<Admin>,
    cx: Ctx,
    Path(path): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (id, member) = match member_route(path, query) {
        Ok(route) => route,
        Err(problem) => return problem.into_response(),
    };
    let cx = admin.context(cx);
    match admin.scopes.remove_member(&id, &member, &cx).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => problem(e),
    }
}
