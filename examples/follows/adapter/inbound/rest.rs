//! HTTP in: the DTOs, their conversion into commands, and the status codes.
//!
//! A malformed handle is 400, a taken one 409, an unknown person 404, and following
//! yourself 422: a [`FollowError`] of the domain's own, which [`From`] below turns into
//! problem JSON. Everything else is jenny's `DomainError` mapping.

use axum::extract::{Path, Query, State};
use jenny::rest::{ApiResult, Body, Ctx, Problem, Routes, StatusCode, Versioned};
use jenny::{DomainError, Dto, Validate};
use serde::{Deserialize, Serialize};

use crate::application::people::{Join, People};
use crate::domain::model::{DisplayName, FollowError, Handle, Person, SuggestionLimit};

/// Someone joining.
#[derive(Debug, Default, Deserialize, Dto)]
pub struct PersonRequest {
    #[dto(tag = 1, not_empty, max_len = 30, example = "ada")]
    handle: String,
    #[dto(tag = 2, not_empty, max_len = 80, example = "Ada Lovelace")]
    display_name: String,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct PersonResponse {
    #[dto(tag = 1)]
    handle: String,
    #[dto(tag = 2)]
    display_name: String,
}

/// The people someone follows, or who follow them, by handle.
#[derive(Debug, Default, Serialize, Dto)]
pub struct HandleList {
    #[dto(tag = 1)]
    items: Vec<String>,
}

/// Someone to follow, and through how many of the people you follow.
#[derive(Debug, Default, Serialize, Dto)]
pub struct SuggestionResponse {
    #[dto(tag = 1)]
    handle: String,
    #[dto(tag = 2)]
    via: u32,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct SuggestionList {
    #[dto(tag = 1)]
    items: Vec<SuggestionResponse>,
}

/// `?limit=5`: how many suggestions, at most.
#[derive(Debug, Deserialize)]
pub struct SuggestionQuery {
    limit: Option<u32>,
}

impl From<&Person> for PersonResponse {
    fn from(person: &Person) -> Self {
        Self {
            handle: person.handle().to_string(),
            display_name: person.display_name().as_str().to_string(),
        }
    }
}

impl TryFrom<PersonRequest> for Join {
    type Error = DomainError;

    fn try_from(dto: PersonRequest) -> Result<Self, Self::Error> {
        dto.validate()?;
        Ok(Join {
            handle: Handle::new(dto.handle)?,
            display_name: DisplayName::new(dto.display_name)?,
        })
    }
}

impl From<FollowError> for Problem {
    fn from(error: FollowError) -> Self {
        match error {
            FollowError::Yourself => Problem::unprocessable(error.to_string()),
            FollowError::Domain(error) => error.into(),
        }
    }
}

fn handles(found: Vec<Handle>) -> Body<HandleList> {
    Body(HandleList {
        items: found.into_iter().map(String::from).collect(),
    })
}

async fn join(
    State(people): State<People>,
    cx: Ctx,
    Body(dto): Body<PersonRequest>,
) -> ApiResult<(StatusCode, Versioned<Body<PersonResponse>>)> {
    let person = people.join(dto.try_into()?, &cx).await?;
    Ok((
        StatusCode::CREATED,
        Versioned::new(person.version(), Body(PersonResponse::from(&*person))),
    ))
}

async fn fetch(
    State(people): State<People>,
    Path(handle): Path<String>,
    cx: Ctx,
) -> ApiResult<Versioned<Body<PersonResponse>>> {
    let person = people.fetch(Handle::new(handle)?, &cx).await?;
    Ok(Versioned::new(
        person.version(),
        Body(PersonResponse::from(&*person)),
    ))
}

async fn follow(
    State(people): State<People>,
    Path((who, whom)): Path<(String, String)>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    people
        .follow(Handle::new(who)?, Handle::new(whom)?, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unfollow(
    State(people): State<People>,
    Path((who, whom)): Path<(String, String)>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    people
        .unfollow(Handle::new(who)?, Handle::new(whom)?, &cx)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn follows(
    State(people): State<People>,
    Path(who): Path<String>,
    cx: Ctx,
) -> ApiResult<Body<HandleList>> {
    Ok(handles(people.follows(Handle::new(who)?, &cx).await?))
}

async fn followers(
    State(people): State<People>,
    Path(whom): Path<String>,
    cx: Ctx,
) -> ApiResult<Body<HandleList>> {
    Ok(handles(people.followers(Handle::new(whom)?, &cx).await?))
}

async fn suggestions(
    State(people): State<People>,
    Path(who): Path<String>,
    Query(query): Query<SuggestionQuery>,
    cx: Ctx,
) -> ApiResult<Body<SuggestionList>> {
    let limit = query
        .limit
        .map_or_else(|| Ok(SuggestionLimit::default()), SuggestionLimit::new)?;
    let found = people.suggestions(Handle::new(who)?, limit, &cx).await?;
    Ok(Body(SuggestionList {
        items: found
            .into_iter()
            .map(|s| SuggestionResponse {
                handle: s.handle.into(),
                via: s.via,
            })
            .collect(),
    }))
}

/// `POST /people`, `GET /people/{handle}`, and who follows whom.
pub fn people(people: People) -> Routes {
    Routes::new("people")
        .describe("People, as documents; whom they follow, as a graph beside them")
        .post("/people", join)
        .get("/people/{handle}", fetch)
        .put("/people/{handle}/follows/{other}", follow)
        .delete("/people/{handle}/follows/{other}", unfollow)
        .get("/people/{handle}/follows", follows)
        .get("/people/{handle}/followers", followers)
        .get("/people/{handle}/suggestions", suggestions)
        .with_state(people)
}
