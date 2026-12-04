//! The caller's own stored profile over HTTP (ADR-024): `GET` and `PATCH
//! <framework_path>/me/profile`, the `profile` endpoint group.
//!
//! Served once [`JennyServer::with_profiles`](crate::JennyServer::with_profiles) gave the
//! runtime somewhere to keep profiles, and [`with_authenticator`](crate::JennyServer::with_authenticator)
//! and [`with_authorizer`](crate::JennyServer::with_authorizer) what gates them. It stays
//! on the API listener with a management one, as end users call it.
//!
//! `GET` answers the values the caller set, for the attributes the identity schema
//! declares `user_editable`, with their version as the `ETag` (none before the first
//! write):
//!
//! ```json
//! { "display_name": "Ada" }
//! ```
//!
//! `PATCH` takes the same shape, a value per name or `null` to remove it, and answers as
//! `GET` does. With `If-Match`, only if the profile is still at that version (`412`
//! otherwise):
//!
//! ```sh
//! curl -X PATCH localhost:8000/j/me/profile -H "authorization: Bearer $TOKEN" \
//!   -H 'if-match: "1"' -H 'content-type: application/json' -d '{"display_name": "Ada"}'
//! ```
//!
//! A name that is not `user_editable`, or a value of the wrong type, is answered `422`,
//! with each name at fault in `errors`. A request without credentials is `401`; the
//! service's own system principals and callers authenticated by a signed API key or a
//! client certificate are `403`, before Cedar is asked; then Cedar must permit
//! `"read-own-profile"` or `"write-own-profile"` on `Profile::"<caller id>"` (see
//! [`jenny_security::profiles`]):
//!
//! ```cedar
//! permit (principal, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);
//! ```
//!
//! While stored scopes are stale Cedar cannot decide, and the answer is `503` with
//! `Retry-After` rather than `403` (ADR-025).
//!
//! What a user sets reaches policies only as `principal.claimed.<name>`.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::Value;

use axum::Json;
use jenny_core::domain::DomainError;
use jenny_core::port::outbound::{Authenticator, Authorizer};
use jenny_rest::security::Authentication;
use jenny_rest::{Ctx, IfMatch, Problem, Versioned};
use jenny_security::UserProfiles;
use jenny_security::profiles::OwnProfile;

#[derive(Clone)]
struct Own {
    profiles: UserProfiles,
    authorizer: Arc<dyn Authorizer>,
}

/// `GET` and `PATCH route`, behind `authenticator`.
pub(crate) fn router(
    profiles: UserProfiles,
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    route: &str,
) -> Router {
    Router::new()
        .route(route, get(read).patch(update))
        .with_state(Own {
            profiles,
            authorizer,
        })
        .layer(Authentication::required(authenticator))
}

async fn read(State(own): State<Own>, cx: Ctx) -> Response {
    let cx = cx.into_inner().with_authorizer(own.authorizer);
    match own.profiles.read_own(&cx).await {
        Ok(profile) => respond(profile),
        Err(e) => Problem::from(e).into_response(),
    }
}

async fn update(
    State(own): State<Own>,
    cx: Ctx,
    IfMatch(expected): IfMatch,
    body: Bytes,
) -> Response {
    let changes = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(changes)) => changes,
        Ok(_) => {
            return Problem::invalid(
                "a profile change is a JSON object: a value per attribute, or null to remove it",
            )
            .into_response();
        }
        Err(e) => return Problem::invalid(format!("invalid profile change: {e}")).into_response(),
    };
    let cx = cx.into_inner().with_authorizer(own.authorizer);
    match own.profiles.update_own(changes, expected, &cx).await {
        Ok(profile) => respond(profile),
        // Well-formed, but names or values the schema refuses.
        Err(DomainError::Invalid { detail, issues }) => Problem::unprocessable(detail)
            .with_errors(issues)
            .into_response(),
        Err(e) => Problem::from(e).into_response(),
    }
}

fn respond(profile: OwnProfile) -> Response {
    let body = ([(header::CACHE_CONTROL, "no-store")], Json(profile.claimed));
    match profile.version {
        Some(version) => Versioned::new(version, body).into_response(),
        None => body.into_response(),
    }
}
