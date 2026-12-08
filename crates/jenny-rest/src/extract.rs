//! Extractors: the HTTP-to-domain half of a driving adapter.

use std::ops::{Deref, DerefMut};

use axum::extract::FromRequestParts;
use http::{Method, request::Parts};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use jenny_core::domain::{Criteria, Principal, Urn};
use jenny_core::port::Context;

use crate::problem::Problem;
use crate::request_id::RequestId;
use crate::security::AttachedAuthorizer;

/// Header carrying (or receiving) the id that correlates a request across logs,
/// traces and the `instance` field of a [`Problem`].
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// The invocation [`Context`], extracted from the request.
///
/// A thin newtype rather than an impl on `Context` itself, because both the type and
/// axum's extractor traits are foreign to this crate. It [`Deref`]s to `Context`, so
/// handlers just pass `&cx` where a use case wants `&Context`:
///
/// ```
/// # use std::sync::Arc;
/// # use jenny_core::domain::DomainError;
/// # use jenny_core::port::Context;
/// use jenny_rest::{ApiResult, Body, Ctx};
/// # struct ArchiveNote;
/// # impl ArchiveNote { async fn invoke(&self, _: u32, _: &Context) -> Result<(), DomainError> { Ok(()) } }
/// async fn archive(uc: Arc<ArchiveNote>, cx: Ctx) -> ApiResult<Body<()>> {
///     Ok(Body(uc.invoke(1, &cx).await?))
/// }
/// ```
///
/// The request id is the one [`RequestIdLayer`](crate::RequestIdLayer) assigned, so it
/// matches the logs, the response header and any problem document. Without that layer
/// it is read from an inbound `x-request-id` UUID, or minted. The [`Principal`] comes
/// from the request extensions, where the authentication layer put it; without that
/// layer the context is simply anonymous, which is what
/// [`require_principal`](jenny_core::port::Context::require_principal) then reports.
/// Likewise the authorizer, attached by the
/// [`Authorization`](crate::security::Authorization) layer, for
/// [`Context::authorize`](jenny_core::port::Context::authorize).
#[derive(Debug)]
pub struct Ctx(Context);

impl Ctx {
    pub fn into_inner(self) -> Context {
        self.0
    }
}

impl Deref for Ctx {
    type Target = Context;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Ctx {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Ctx> for Context {
    fn from(ctx: Ctx) -> Self {
        ctx.0
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Ctx {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let request_id = match parts.extensions.get::<RequestId>() {
            Some(id) => id.get(),
            None => parts
                .headers
                .get(REQUEST_ID_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| Uuid::parse_str(value).ok())
                .unwrap_or_else(Uuid::new_v4),
        };

        let mut context = Context::new().with_request_id(request_id);
        if let Some(principal) = parts.extensions.get::<Principal>() {
            context = context.with_principal(principal.clone());
        }
        if let Some(AttachedAuthorizer(authorizer)) = parts.extensions.get::<AttachedAuthorizer>() {
            context = context.with_authorizer(authorizer.clone());
        }
        Ok(Ctx(context))
    }
}

/// Which resource, and what is being done to it.
///
/// The URN is the one the [`Routes`](crate::Routes) group was mounted under, so it
/// identifies the resource the same way whatever the request path looked like. Useful
/// for authorization rules and telemetry that should not be re-derived from string
/// paths.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RouteId {
    method: Method,
    urn: Urn,
}

impl RouteId {
    pub fn new(method: Method, urn: Urn) -> Self {
        Self { method, urn }
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn urn(&self) -> &Urn {
        &self.urn
    }
}

impl std::fmt::Display for RouteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.urn, self.method)
    }
}

/// Set by [`Routes`](crate::Routes) on every route it installs.
#[derive(Clone, Debug)]
pub(crate) struct ResourceUrn(pub(crate) Urn);

impl<S: Send + Sync> FromRequestParts<S> for RouteId {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let urn = parts
            .extensions
            .get::<ResourceUrn>()
            .map(|resource| resource.0.clone())
            .ok_or_else(|| {
                // Only reachable if a handler is mounted outside a `Routes` group.
                Problem::internal("route is not part of a jenny resource")
            })?;
        Ok(RouteId::new(parts.method.clone(), urn))
    }
}

/// What the client asked for about a listing: paging, sorting and filtering.
///
/// The HTTP spelling of [`Criteria`]. Parameters are:
///
/// | Parameter | Repeatable | Form |
/// |---|---|---|
/// | `page` | no | 1-based page number |
/// | `page_size` | no | entries per page |
/// | `sort` | **yes** | `path`, `path:asc`, `path:desc`, or `-path` |
/// | `filter` | **yes** | `path:check:value`, or `path:value` for equality |
///
/// ```text
/// GET /notes?page=2&page_size=20
///           &sort=-created_at&sort=title
///           &filter=status:eq:active&filter=title:contains:milk
/// ```
///
/// Repeated parameters are why this is a hand-written extractor rather than
/// `Query<Criteria>`: `serde_urlencoded` keeps only one value per key, so the second
/// `sort=` would be silently dropped. Any parameter this does not recognise is left
/// alone, so a handler can take both `Listing` and its own `Query<T>`.
///
/// Malformed input is a [`Problem`] with the reason, never a silent misparse. The
/// parsing is [`Criteria::from_query`], in the core, so every driving adapter reads the
/// same syntax.
///
/// ```
/// # use std::sync::Arc;
/// use jenny_rest::{ApiResult, Body, Ctx, Listing};
/// # use jenny_core::domain::{DomainError, Criteria};
/// # use jenny_core::port::Context;
/// # struct Notes;
/// # impl Notes { async fn list(&self, _: &Criteria, _: &Context) -> Result<String, DomainError> { Ok(String::new()) } }
/// // `String` stands in for a list DTO such as `NoteList { items }`.
/// async fn list(notes: Arc<Notes>, listing: Listing, cx: Ctx) -> ApiResult<Body<String>> {
///     Ok(Body(notes.list(&listing, &cx).await?))
/// }
/// ```
#[derive(Clone, Debug, Default)]
pub struct Listing(Criteria);

impl Listing {
    pub fn into_inner(self) -> Criteria {
        self.0
    }
}

impl Deref for Listing {
    type Target = Criteria;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<Listing> for Criteria {
    fn from(listing: Listing) -> Self {
        listing.0
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Listing {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Criteria::from_query(parts.uri.query().unwrap_or_default())
            .map(Listing)
            .map_err(Problem::from)
    }
}

/// The query string, deserialized into `T`: axum's
/// [`Query`](axum::extract::Query), rejecting as a [`Problem`].
///
/// On success it is axum's extractor exactly. A query string that does not deserialize
/// (`?limit=abc`, a required parameter missing) is a `400` problem document, type
/// `urn:jenny:problem:invalid`, whose `detail` is axum's message, which names the
/// parameter and what was wrong with it:
///
/// ```json
/// { "type": "urn:jenny:problem:invalid", "title": "Bad Request", "status": 400,
///   "detail": "Failed to deserialize query string: limit: invalid digit found in string" }
/// ```
///
/// axum's own answers in `text/plain`, unlike every other failure a client can provoke
/// (ADR-005). [`Listing`] reads the paging, sorting and filtering parameters; a handler
/// can take both.
///
/// ```
/// use jenny_rest::{ApiResult, Body, Query};
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct Suggestions {
///     limit: Option<u32>,
/// }
///
/// async fn suggestions(Query(query): Query<Suggestions>) -> ApiResult<Body<String>> {
///     Ok(Body(format!("{:?}", query.limit)))
/// }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Query<T>(pub T);

/// The path's parameters, deserialized into `T`: axum's
/// [`Path`](axum::extract::Path), rejecting as a [`Problem`].
///
/// On success it is axum's extractor exactly, and it reads the parameters the router
/// matched, so routing, `MatchedPath` and a derived `PATCH` (ADR-014) see no difference.
/// A segment that does not deserialize (`/notes/not-a-uuid` for a `Path<Uuid>`) is a
/// `400` problem document, type `urn:jenny:problem:invalid`, whose `detail` is axum's
/// message: the value and what was wrong with it (for a `Uuid`, the uuid crate's own
/// words), and for a tuple or a struct which segment. What axum treats as a
/// fault of the service rather than of the request (a `T` with the wrong number of
/// parameters for its route) stays a `500`, its message logged and withheld.
///
/// ```
/// use jenny_rest::{ApiResult, Body, Path};
/// use uuid::Uuid;
///
/// async fn fetch(Path(id): Path<Uuid>) -> ApiResult<Body<String>> {
///     Ok(Body(id.to_string()))
/// }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Path<T>(pub T);

macro_rules! wrapped_extractor {
    ($name:ident) => {
        impl<T> $name<T> {
            pub fn into_inner(self) -> T {
                self.0
            }
        }

        impl<T> Deref for $name<T> {
            type Target = T;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl<T> DerefMut for $name<T> {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.0
            }
        }

        impl<T, S> FromRequestParts<S> for $name<T>
        where
            T: DeserializeOwned + Send,
            S: Send + Sync,
        {
            type Rejection = Problem;

            async fn from_request_parts(
                parts: &mut Parts,
                state: &S,
            ) -> Result<Self, Self::Rejection> {
                match axum::extract::$name::<T>::from_request_parts(parts, state).await {
                    Ok(axum::extract::$name(value)) => Ok(Self(value)),
                    Err(rejection) => Err(rejected(rejection.status(), rejection.body_text())),
                }
            }
        }
    };
}

wrapped_extractor!(Query);
wrapped_extractor!(Path);

/// axum's rejection as a problem: a `400` with its message when the request was at
/// fault, a `500` (the message logged, never sent) when the service was.
fn rejected(status: http::StatusCode, message: String) -> Problem {
    if status.is_client_error() {
        Problem::invalid(message)
    } else {
        Problem::internal(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::routing::get;
    use http::StatusCode;
    use tower::ServiceExt;

    async fn call(router: Router, request: http::Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    #[tokio::test]
    async fn the_context_reuses_an_inbound_request_id() {
        let id = Uuid::new_v4();
        let app = Router::new().route(
            "/",
            get(|cx: Ctx| async move { cx.request_id().to_string() }),
        );
        let response = app
            .oneshot(
                http::Request::get("/")
                    .header(REQUEST_ID_HEADER, id.to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), id.to_string());
    }

    #[tokio::test]
    async fn a_missing_or_unparseable_request_id_gets_a_fresh_one() {
        let app = Router::new().route(
            "/",
            get(|cx: Ctx| async move { cx.request_id().to_string() }),
        );
        for request in [
            http::Request::get("/").body(Body::empty()).unwrap(),
            http::Request::get("/")
                .header(REQUEST_ID_HEADER, "not-a-uuid")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = app.clone().oneshot(request).await.unwrap();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let id: Uuid = String::from_utf8(bytes.to_vec()).unwrap().parse().unwrap();
            assert_ne!(id, Uuid::nil());
        }
    }

    #[tokio::test]
    async fn the_context_picks_up_a_principal_from_the_extensions() {
        let app = Router::new()
            .route(
                "/",
                get(|cx: Ctx| async move {
                    cx.principal()
                        .map(|p| p.id().to_string())
                        .unwrap_or_default()
                }),
            )
            .layer(axum::Extension(Principal::builder("u-1").build()));

        let response = app
            .oneshot(http::Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), "u-1");
    }

    #[tokio::test]
    async fn a_route_id_outside_a_resource_group_is_an_internal_problem() {
        let app = Router::new().route("/", get(|_: RouteId| async { StatusCode::OK }));
        let (status, body) = call(app, http::Request::get("/").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["type"], "urn:jenny:problem:internal");
    }

    #[test]
    fn route_ids_render_as_urn_and_method() {
        let id = RouteId::new(
            Method::GET,
            Urn::root("shop").unwrap().child("orders").unwrap(),
        );
        assert_eq!(id.to_string(), "urn:shop:orders#GET");
    }

    #[tokio::test]
    async fn a_malformed_listing_is_rejected_as_a_problem() {
        let app = Router::new().route(
            "/notes",
            get(|listing: Listing| async move { listing.sort.len().to_string() }),
        );

        for (query, expected) in [
            ("?sort=title:sideways", "asc, desc"),
            ("?filter=a:nope:b", "unknown check"),
            ("?filter=justapath", "missing a value"),
            ("?page=many", "whole number"),
            ("?page_size=0", "between 1 and 1000"),
            ("?page_size=5000", "between 1 and 1000"),
            // The injection attempt never reaches an allowlist — it fails at parsing.
            ("?sort=title;DROP%20TABLE%20notes", "attribute path"),
        ] {
            let (status, body) = call(
                app.clone(),
                http::Request::get(format!("/notes{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "for {query}");
            assert_eq!(body["type"], "urn:jenny:problem:invalid", "for {query}");
            assert!(
                body["detail"].as_str().unwrap().contains(expected),
                "for {query}: expected {expected:?} in {}",
                body["detail"]
            );
        }
    }

    #[tokio::test]
    async fn a_valid_listing_reaches_the_handler() {
        let app = Router::new().route(
            "/notes",
            get(|listing: Listing| async move {
                format!("{} {}", listing.sort.len(), listing.filter.len())
            }),
        );
        let response = app
            .oneshot(
                http::Request::get("/notes?sort=title&filter=a:eq:b&filter=c:gt:1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), "1 2");
    }

    /// A request through `router`, with its status, `Content-Type` and body text.
    async fn raw(router: Router, uri: &str) -> (StatusCode, String, String) {
        let response = router
            .oneshot(http::Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_string())
            .unwrap_or_default();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            content_type,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }

    /// A 400 problem document naming `names`.
    fn assert_invalid(
        (status, content_type, body): (StatusCode, String, String),
        names: &str,
    ) -> serde_json::Value {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(content_type, crate::PROBLEM_CONTENT_TYPE, "{body}");
        let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(problem["type"], "urn:jenny:problem:invalid", "{problem}");
        assert_eq!(problem["status"], 400, "{problem}");
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains(names), "{detail} should name {names}");
        problem
    }

    #[derive(serde::Deserialize)]
    struct Page {
        limit: u32,
        #[serde(default)]
        tag: Option<String>,
    }

    fn query_router() -> Router {
        Router::new().route(
            "/notes",
            get(|Query(page): Query<Page>| async move {
                format!("{} {}", page.limit, page.tag.unwrap_or_default())
            }),
        )
    }

    #[tokio::test]
    async fn a_query_deserializes_as_axums_does() {
        let (status, _, body) = raw(query_router(), "/notes?limit=5&tag=a").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "5 a"));
    }

    #[tokio::test]
    async fn a_malformed_query_value_is_a_400_problem() {
        let problem = assert_invalid(raw(query_router(), "/notes?limit=abc").await, "limit");
        // axum's own message, as it is.
        assert!(
            problem["detail"]
                .as_str()
                .unwrap()
                .starts_with("Failed to deserialize query string"),
            "{problem}"
        );
    }

    #[tokio::test]
    async fn a_missing_query_field_is_a_400_problem() {
        assert_invalid(raw(query_router(), "/notes?tag=a").await, "limit");
    }

    fn path_router() -> Router {
        Router::new()
            .route(
                "/notes/{id}",
                get(|Path(id): Path<Uuid>| async move { id.to_string() }),
            )
            .route(
                "/notes/{id}/pages/{page}",
                get(|Path((id, page)): Path<(Uuid, u32)>| async move { format!("{id} {page}") }),
            )
    }

    #[tokio::test]
    async fn a_path_deserializes_as_axums_does() {
        let id = Uuid::new_v4();
        let (status, _, body) = raw(path_router(), &format!("/notes/{id}")).await;
        assert_eq!((status, body), (StatusCode::OK, id.to_string()));
        let (status, _, body) = raw(path_router(), &format!("/notes/{id}/pages/3")).await;
        assert_eq!((status, body), (StatusCode::OK, format!("{id} 3")));
    }

    #[tokio::test]
    async fn a_malformed_path_segment_is_a_400_problem() {
        assert_invalid(raw(path_router(), "/notes/not-a-uuid").await, "UUID");
        let id = Uuid::new_v4();
        assert_invalid(
            raw(path_router(), &format!("/notes/{id}/pages/abc")).await,
            "abc",
        );
    }

    /// A `Path` whose type does not fit its route is the service's fault: a 500, its
    /// message withheld.
    #[tokio::test]
    async fn a_path_that_does_not_fit_its_route_is_an_internal_problem() {
        let app = Router::new().route(
            "/notes/{id}/pages/{page}",
            get(|Path(id): Path<Uuid>| async move { id.to_string() }),
        );
        let id = Uuid::new_v4();
        let (status, content_type, body) = raw(app, &format!("/notes/{id}/pages/1")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(content_type, crate::PROBLEM_CONTENT_TYPE);
        let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(problem["type"], "urn:jenny:problem:internal");
        assert!(problem.get("detail").is_none(), "{problem}");
    }
}
