//! HTTP in: the DTOs, their conversion into commands, and the status codes.
//!
//! A flag's `GET` carries its version as an `ETag`, and a `PUT` with that tag in
//! `If-Match` changes it only if no one did since: otherwise `412 Precondition Failed`,
//! as problem JSON. A `PUT` without one sets the flag whatever it was, creating it
//! (`201`) when there is none.

use axum::extract::State;
use jenny::rest::{
    ApiResult, Body, Ctx, IfMatch, Listing, Path, Query, Routes, StatusCode, Versioned,
};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};

use crate::application::flags::{Flags, SetFlag};
use crate::domain::model::{Flag, FlagName, Rollout};

/// What to set a flag to.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct FlagRequest {
    #[dto(tag = 1, example = true)]
    enabled: bool,
    /// The percentage of callers it is on for; absent, everyone.
    #[dto(tag = 2, example = 25)]
    #[serde(default)]
    rollout_percent: Option<u32>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct FlagResponse {
    #[dto(tag = 1)]
    name: String,
    #[dto(tag = 2)]
    enabled: bool,
    #[dto(tag = 3)]
    rollout_percent: Option<u32>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct FlagList {
    #[dto(tag = 1)]
    items: Vec<FlagResponse>,
}

/// Whom to greet: `?name=ada`. The rollout's subject, so a caller keeps the answer it got.
#[derive(Debug, Deserialize)]
pub struct GreetingQuery {
    name: Option<String>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct GreetingResponse {
    #[dto(tag = 1)]
    greeting: String,
    /// Whether `new-greeting` was on for this caller.
    #[dto(tag = 2)]
    new: bool,
}

impl From<&Flag> for FlagResponse {
    fn from(flag: &Flag) -> Self {
        Self {
            name: flag.name().to_string(),
            enabled: flag.enabled(),
            rollout_percent: flag.rollout().map(Rollout::percent),
        }
    }
}

impl FlagRequest {
    fn into_command(self, name: FlagName) -> Result<SetFlag, DomainError> {
        self.validate()?;
        Ok(SetFlag {
            name,
            enabled: self.enabled,
            rollout: self.rollout_percent.map(Rollout::new).transpose()?,
        })
    }
}

async fn list(State(flags): State<Flags>, listing: Listing, cx: Ctx) -> ApiResult<Body<FlagList>> {
    let found = flags.list(&listing, &cx).await?;
    Ok(Body(FlagList {
        items: found.iter().map(FlagResponse::from).collect(),
    }))
}

async fn fetch(
    State(flags): State<Flags>,
    Path(name): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<FlagResponse>>> {
    let flag = flags.fetch(FlagName::new(name)?, &cx).await?;
    Ok(Versioned::new(
        flag.version(),
        Body(FlagResponse::from(&*flag)),
    ))
}

async fn set(
    State(flags): State<Flags>,
    Path(name): Path<String>,
    IfMatch(expected): IfMatch,
    cx: Ctx,
    Body(dto): Body<FlagRequest>,
) -> ApiResult<(StatusCode, Versioned<Body<FlagResponse>>)> {
    let cmd = dto.into_command(FlagName::new(name)?)?;
    let set = flags.set(cmd, expected, &cx).await?;
    let status = if set.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Versioned::new(set.flag.version(), Body(FlagResponse::from(&*set.flag))),
    ))
}

async fn greeting(
    State(flags): State<Flags>,
    Query(query): Query<GreetingQuery>,
    cx: Ctx,
) -> ApiResult<Body<GreetingResponse>> {
    let greeting = flags.greeting(query.name, &cx).await?;
    Ok(Body(GreetingResponse {
        greeting: greeting.text,
        new: greeting.new,
    }))
}

/// `GET /flags?filter=enabled:eq:true`, `GET /flags/{name}`, `PUT /flags/{name}`.
pub fn flags(flags: Flags) -> Routes {
    Routes::new("flags")
        .describe("Feature flags, shared by every replica through one NATS bucket")
        .get("/flags", list)
        .get("/flags/{name}", fetch)
        .put("/flags/{name}", set)
        .with_state(flags)
}

/// `GET /greeting?name=ada`: what a flag is for, read on every request.
pub fn greeting_routes(flags: Flags) -> Routes {
    Routes::new("greeting")
        .describe("A greeting whose wording the `new-greeting` flag decides")
        .get("/greeting", greeting)
        .with_state(flags)
}
