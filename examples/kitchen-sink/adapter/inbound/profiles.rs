//! An admin route onto jenny's profile use cases (ADR-024).
//!
//! Users read and set their own `user_editable` attributes at `/j/me/profile`, which
//! jenny serves itself. What admins write — trusted attributes such as `department`,
//! which a policy may rely on — goes through a route of the service's own, so it sits
//! behind the same authentication, the same HTTP gate and the same API conventions as
//! the notes. `UserProfiles::update` asks Cedar for `"write-profile"` on
//! `Profile::"<id>"` itself, so passing the HTTP gate is not enough:
//!
//! ```sh
//! curl -X PUT localhost:8000/api/profiles/alice -H "authorization: ApiKey $ADMIN" \
//!   -H 'content-type: application/json' -d '{"attributes": {"department": "editorial"}}'
//! ```

use axum::extract::{Path, State};
use jenny::Dto;
use jenny::rest::{ApiResult, Body, Ctx, IfMatch, Routes, Versioned};
use jenny::security::UserProfiles;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What an admin writes: a value per attribute, or `null` to remove it. The `PUT`
/// merges: names left out keep their values, as `UserProfiles::update` does.
///
/// Free-form maps are `google.protobuf.Struct`s with `protobuf` (ADR-021): their
/// numbers are doubles there, so an integer beyond 2^53 loses precision.
#[derive(Debug, Default, Deserialize, Dto)]
#[serde(deny_unknown_fields)]
pub struct ProfileRequest {
    #[dto(tag = 1)]
    #[serde(default)]
    attributes: Map<String, Value>,
    #[dto(tag = 2)]
    #[serde(default)]
    claimed: Map<String, Value>,
}

/// The profile as stored.
#[derive(Debug, Default, Serialize, Dto)]
pub struct ProfileResponse {
    #[dto(tag = 1)]
    id: String,
    #[dto(tag = 2)]
    attributes: Map<String, Value>,
    #[dto(tag = 3)]
    claimed: Map<String, Value>,
}

async fn update(
    State(profiles): State<UserProfiles>,
    Path(id): Path<String>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(request): Body<ProfileRequest>,
) -> ApiResult<Versioned<Body<ProfileResponse>>> {
    let saved = profiles
        .update(&id, request.attributes, request.claimed, expected, &cx)
        .await?;
    let response = ProfileResponse {
        id: saved.principal_id().to_string(),
        attributes: saved.attributes().clone(),
        claimed: saved.claimed().clone(),
    };
    Ok(Versioned::new(saved.version(), Body(response)))
}

pub fn routes(profiles: UserProfiles) -> Routes {
    Routes::new("profiles")
        .describe("What admins write about a user")
        .put("/profiles/{id}", update)
        .with_state(profiles)
}
