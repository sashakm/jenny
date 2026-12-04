//! HTTP-side security: lifting credentials, gating requests, CORS.
//!
//! The split here follows the rule that authentication is per-protocol but
//! verification is not. Getting a bearer token out of an `Authorization` header is the
//! same for REST and gRPC, so it is [`jenny_core::credentials`], which this module wraps
//! for HTTP; deciding whether that token is genuine is an [`Authenticator`]
//! implementation in a driven adapter. That is why these layers take
//! the *port* — swapping JWT verification for something else never touches this file.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use axum::extract::{ConnectInfo, MatchedPath, Request};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http::{Method, header};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower::{Layer, Service};
use tower_http::cors::{Any, CorsLayer};
use tracing::debug;

use jenny_core::credentials::{Connection, MISSING, Refusal};
use jenny_core::domain::{AuthenticationError, ClientCertificate, Credentials, Principal};
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};

use crate::adapter::RouteTable;
use crate::problem::Problem;

pub use jenny_core::credentials::{
    ForwardedCertificateFormat, ForwardedClientCertificates, NGINX_HEADER, NoTrustedProxies,
    XFCC_HEADER,
};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Read `Authorization: Bearer …` or `Authorization: ApiKey …` off a request.
///
/// `Ok(None)` when there is no `Authorization` header at all. A header that is present
/// but unusable (an unknown scheme, nothing after the scheme, more than one header) is
/// an error, so a typo in a scheme name is never mistaken for an anonymous request.
/// Scheme names are matched case-insensitively, as RFC 9110 requires. The HTTP wrapper
/// of [`jenny_core::credentials::from_authorization`].
pub fn credentials_from_headers(
    headers: &header::HeaderMap,
) -> Result<Option<Credentials>, AuthenticationError> {
    jenny_core::credentials::from_authorization(
        headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .map(|value| value.as_bytes()),
    )
}

/// The credentials a request presents: its `Authorization` header, else the client
/// certificate a trusted proxy forwarded, else the one its connection's TLS handshake
/// verified.
///
/// The HTTP wrapper of [`jenny_core::credentials::lift`], which gRPC calls too, so the
/// rules are the same for both. The verified certificate is the [`ClientCertificate`] in
/// the request's extensions, which `jenny-server` puts there for every request on a
/// connection whose client presented a chain its `client_ca` verified (`server.tls`,
/// ADR-023). A forwarded one comes from the header that [`ForwardedClientCertificates`]
/// in the extensions names, and only when the connection's peer
/// (`ConnectInfo<SocketAddr>`, never `X-Forwarded-For`) is one of its trusted proxies;
/// then the connection's own certificate, the proxy's, is not used. The header from any
/// other peer, or either default header (`x-forwarded-client-cert`, `ssl-client-cert`)
/// without a [`ForwardedClientCertificates`], is an error with a warning naming the
/// peer: see [`ForwardedClientCertificates`].
///
/// An `Authorization` header takes precedence over either certificate: a caller that
/// sends a token or a key is authenticated by that, and no certificate is looked at. A
/// malformed header is still an error, never a fallback to a certificate.
pub fn credentials_from_request(
    headers: &header::HeaderMap,
    extensions: &http::Extensions,
) -> Result<Option<Credentials>, AuthenticationError> {
    lift(headers, extensions).map_err(Refusal::into_error)
}

/// [`credentials_from_request`], with the metric reason of a refusal.
fn lift(
    headers: &header::HeaderMap,
    extensions: &http::Extensions,
) -> Result<Option<Credentials>, Refusal> {
    let connection = Connection {
        peer: extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| address.ip()),
        certificate: extensions.get::<ClientCertificate>(),
        forwarded: extensions.get::<ForwardedClientCertificates>(),
    };
    jenny_core::credentials::lift(
        |name| {
            headers
                .get_all(name)
                .iter()
                .map(|value| value.as_bytes())
                .collect()
        },
        connection,
    )
}

/// Verifies credentials and puts the resulting [`Principal`] into the request
/// extensions, where [`Ctx`](crate::Ctx) picks it up.
///
/// The credentials are those of [`credentials_from_request`]: the `Authorization`
/// header, or, without one, the client certificate a trusted proxy forwarded or the
/// connection's TLS verified. A forwarded-certificate header from anyone but a trusted
/// proxy fails the request with 401, behind [`optional`](Self::optional) too.
///
/// An authenticator that answers [`AuthenticationError::Unavailable`] (an identity
/// provider it depends on is down) gets a 503 with `Retry-After` instead of a 401
/// ([`refusal`]).
///
/// ```no_run
/// use std::sync::Arc;
/// use jenny_rest::{RestAdapter, Routes, security::Authentication};
/// # use jenny_core::port::outbound::Authenticator;
/// # fn build(authenticator: Arc<dyn Authenticator>, notes: Routes) -> anyhow::Result<RestAdapter> {
/// Ok(RestAdapter::new("my-notes")?
///     .mount(notes)?
///     .layer(Authentication::required(authenticator)))
/// # }
/// ```
#[derive(Clone)]
pub struct Authentication {
    authenticator: Arc<dyn Authenticator>,
    required: bool,
}

impl Authentication {
    /// Reject with 401 unless valid credentials are presented.
    pub fn required(authenticator: Arc<dyn Authenticator>) -> Self {
        Self {
            authenticator,
            required: true,
        }
    }

    /// Attach a principal when credentials are present and valid; carry on anonymously
    /// when there is no `Authorization` header and no client certificate, verified or
    /// forwarded.
    ///
    /// Note the asymmetry: *absent* credentials are fine, but a header that is present
    /// and **invalid** (a bad token, an unknown scheme, a malformed value) still fails
    /// with 401. Silently downgrading a bad credential to anonymous access is how
    /// authentication bypasses happen.
    pub fn optional(authenticator: Arc<dyn Authenticator>) -> Self {
        Self {
            authenticator,
            required: false,
        }
    }
}

impl<S> Layer<S> for Authentication {
    type Service = AuthenticationService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthenticationService {
            inner,
            authenticator: self.authenticator.clone(),
            required: self.required,
        }
    }
}

#[derive(Clone)]
pub struct AuthenticationService<S> {
    inner: S,
    authenticator: Arc<dyn Authenticator>,
    required: bool,
}

impl<S> Service<Request> for AuthenticationService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<Result<Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        // The clone is the ready one; keep it and leave a fresh clone behind.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let authenticator = self.authenticator.clone();
        let required = self.required;

        Box::pin(async move {
            // What is refused here is counted here; what the authenticator refuses, by
            // the authenticator, which knows why.
            let credentials = match lift(req.headers(), req.extensions()) {
                Ok(Some(credentials)) => credentials,
                Ok(None) if !required => return inner.call(req).await,
                Ok(None) => {
                    jenny_core::metrics::framework::auth_failure(MISSING);
                    return Ok(Problem::unauthenticated("credentials required").into_response());
                }
                Err(refusal) => {
                    jenny_core::metrics::framework::auth_failure(refusal.reason());
                    return Ok(Problem::unauthenticated(refusal.to_string()).into_response());
                }
            };

            match authenticator.authenticate(&credentials).await {
                Ok(principal) => {
                    let forwarded_by = match &credentials {
                        Credentials::Certificate(certificate) => certificate.forwarded_by(),
                        _ => None,
                    };
                    debug!(
                        scheme = %credentials,
                        principal = %principal,
                        forwarded_by = forwarded_by.map(tracing::field::display),
                        "authenticated"
                    );
                    req.extensions_mut().insert(principal);
                    inner.call(req).await
                }
                Err(e) => Ok(refusal(e)),
            }
        })
    }
}

/// The response to a refused authentication: `401` when the credentials were refused,
/// `503` with `Retry-After` (whole seconds, at least 1) when a source authentication
/// depends on is down ([`AuthenticationError::Unavailable`]).
pub fn refusal(error: AuthenticationError) -> Response {
    match error.retry_after() {
        Some(retry_after) => Problem::unavailable(error.reason())
            .with_retry_after(retry_after)
            .into_response(),
        None => Problem::unauthenticated(error.reason()).into_response(),
    }
}

/// The entity kind of the matched route in the [`AccessRequest`] [`Authorization`] sends.
pub const ROUTE_KIND: &str = "Route";
/// The entity kind of the [`Routes`](crate::Routes) group a route belongs to.
pub const RESOURCE_KIND: &str = "Resource";
/// The entity kind of the [`RestAdapter`](crate::RestAdapter) a resource is mounted on.
pub const ADAPTER_KIND: &str = "Adapter";

/// Gates every request on an [`Authorizer`], and hands the authorizer on to use cases.
///
/// The question it asks is the coarse one, before dispatch. For
/// `GET /api/orders/2341` on a [`Routes`](crate::Routes) group named `orders`, mounted
/// on the adapter `shop`:
///
/// | | |
/// |---|---|
/// | action | `GET` |
/// | resource | [`ROUTE_KIND`] `/api/orders/{id}`, the route *template*, within [`RESOURCE_KIND`] `urn:shop:orders`, within [`ADAPTER_KIND`] `urn:shop` |
/// | context | `path`: `/api/orders/2341` |
///
/// Rules are written against templates and the resource tree, never against the
/// concrete path, so no pattern can grant `/api/orders/2341/refunds` by accident. With
/// Cedar that reads `resource in Resource::"urn:shop:orders"`.
///
/// Apply it after [`Authentication`] (so it runs inside it). A request without a
/// principal is answered 401, because "may an unknown caller do this" has no useful
/// answer. A denial is answered 403; an authorizer that cannot decide now
/// ([`AuthorizationError::Unavailable`](jenny_core::domain::AuthorizationError::Unavailable),
/// stored scopes past their `max_staleness`) gets a 503 with `Retry-After`. On success the authorizer is attached to the request, where [`Ctx`]
/// puts it into the [`Context`](jenny_core::port::Context), so a use case can ask the
/// fine-grained question with
/// [`Context::authorize`](jenny_core::port::Context::authorize).
///
/// [`Ctx`]: crate::Ctx
#[derive(Clone)]
pub struct Authorization {
    authorizer: Arc<dyn Authorizer>,
}

impl Authorization {
    pub fn new(authorizer: Arc<dyn Authorizer>) -> Self {
        Self { authorizer }
    }
}

impl<S> Layer<S> for Authorization {
    type Service = AuthorizationService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthorizationService {
            inner,
            authorizer: self.authorizer.clone(),
        }
    }
}

#[derive(Clone)]
pub struct AuthorizationService<S> {
    inner: S,
    authorizer: Arc<dyn Authorizer>,
}

/// The authorizer an [`Authorization`] layer attached, for [`Ctx`](crate::Ctx).
#[derive(Clone)]
pub(crate) struct AttachedAuthorizer(pub(crate) Arc<dyn Authorizer>);

impl<S> Service<Request> for AuthorizationService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<Result<Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let authorizer = self.authorizer.clone();

        Box::pin(async move {
            let Some(principal) = req.extensions().get::<Principal>().cloned() else {
                return Ok(Problem::unauthenticated("no authenticated principal").into_response());
            };
            // Without a matched route there is nothing to write a rule against. Only
            // reachable when the layer wraps a router's fallback.
            let Some(request) = access_request(&req) else {
                return Ok(Problem::forbidden("the request matched no route").into_response());
            };

            match authorizer.authorize(&principal, &request).await {
                Ok(()) => {
                    req.extensions_mut().insert(AttachedAuthorizer(authorizer));
                    inner.call(req).await
                }
                // 403 for a denial; 503 with `Retry-After` when the authorizer cannot
                // decide now (its stored scopes are stale), so clients ask again.
                Err(e) => Ok(Problem::from(e).into_response()),
            }
        })
    }
}

/// What [`Authorization`] asks about `req`.
fn access_request(req: &Request) -> Option<AccessRequest> {
    let template = req.extensions().get::<MatchedPath>()?.as_str();
    let mut route = Resource::new(ROUTE_KIND, template);
    if let Some(urn) = req
        .extensions()
        .get::<RouteTable>()
        .and_then(|table| table.resource_of(template))
    {
        route = route.within(
            Resource::new(RESOURCE_KIND, urn)
                .within(Resource::new(ADAPTER_KIND, format!("urn:{}", urn.name()))),
        );
    }
    Some(AccessRequest::new(req.method().as_str(), route).with_context("path", original_path(req)))
}

/// Guards a route with HTTP Basic authentication against one fixed credential.
///
/// Meant for operational endpoints — the metrics scrape in particular — where the
/// caller is a Prometheus server rather than a person, and a single shared credential
/// from configuration is the whole requirement. Application traffic wants
/// [`Authentication`] and a real [`Authenticator`] instead.
///
/// **Basic auth sends the credential in every request, base64-encoded, which is not
/// encryption.** Serve it over TLS, or keep the endpoint on a network only your
/// scrapers can reach.
///
/// Both halves are compared in constant time, against SHA-256 digests so that a
/// mismatched *length* cannot be detected from timing either.
///
/// ```
/// use jenny_rest::security::BasicAuth;
///
/// let guard = BasicAuth::new("prometheus", "s3cret").with_realm("metrics");
/// ```
#[derive(Clone)]
pub struct BasicAuth {
    realm: Arc<str>,
    username: Arc<[u8; 32]>,
    password: Arc<[u8; 32]>,
}

impl BasicAuth {
    pub fn new(username: impl AsRef<str>, password: impl AsRef<str>) -> Self {
        Self {
            realm: Arc::from("restricted"),
            username: Arc::new(digest(username.as_ref().as_bytes())),
            password: Arc::new(digest(password.as_ref().as_bytes())),
        }
    }

    /// The realm quoted back in `WWW-Authenticate`.
    pub fn with_realm(mut self, realm: impl AsRef<str>) -> Self {
        self.realm = Arc::from(realm.as_ref());
        self
    }

    fn accepts(&self, header: Option<&header::HeaderValue>) -> bool {
        let Some(encoded) = header
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Basic "))
        else {
            return false;
        };
        let Ok(decoded) = BASE64.decode(encoded.trim()) else {
            return false;
        };
        let Ok(decoded) = String::from_utf8(decoded) else {
            return false;
        };
        // A password may itself contain a colon; a username may not.
        let (username, password) = decoded.split_once(':').unwrap_or((decoded.as_str(), ""));

        // Both halves are always compared, and neither comparison short-circuits, so
        // response time carries no information about which half was wrong.
        let user_ok = digest(username.as_bytes()).ct_eq(self.username.as_ref());
        let pass_ok = digest(password.as_bytes()).ct_eq(self.password.as_ref());
        (user_ok & pass_ok).into()
    }

    fn challenge(&self) -> Response {
        let mut response =
            Problem::unauthenticated("basic authentication required").into_response();
        // Replace the bearer/api-key challenge with the one that applies here.
        response.headers_mut().remove(header::WWW_AUTHENTICATE);
        if let Ok(value) = header::HeaderValue::from_str(&format!("Basic realm=\"{}\"", self.realm))
        {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(bytes));
    out
}

impl<S> Layer<S> for BasicAuth {
    type Service = BasicAuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        BasicAuthService {
            inner,
            guard: self.clone(),
        }
    }
}

#[derive(Clone)]
pub struct BasicAuthService<S> {
    inner: S,
    guard: BasicAuth,
}

impl<S> Service<Request> for BasicAuthService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<Result<Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let guard = self.guard.clone();

        Box::pin(async move {
            if guard.accepts(req.headers().get(header::AUTHORIZATION)) {
                inner.call(req).await
            } else {
                Ok(guard.challenge())
            }
        })
    }
}

/// The path as the *client* wrote it.
///
/// Necessary because [`Router::nest`](axum::Router::nest) rewrites the request URI to
/// strip the mount prefix before the nested router sees it. A layer applied inside a
/// [`RestAdapter`](crate::RestAdapter) mounted at `/api` would therefore be handed
/// `/orders` rather than `/api/orders` — and authorization rules are written against
/// the path clients actually call. axum preserves the original in
/// [`OriginalUri`](axum::extract::OriginalUri); this reads it, falling back to the
/// current URI when the adapter is not nested.
fn original_path(req: &Request) -> String {
    req.extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|original| original.0.path().to_owned())
        .unwrap_or_else(|| req.uri().path().to_owned())
}

/// A CORS layer with REST-shaped defaults: the usual methods, the headers a JSON API
/// needs, and a one-hour preflight cache.
///
/// Origins are deliberately **not** set — call `.allow_origin(…)` yourself. A default
/// that allowed every origin would be a security decision the framework has no
/// business making on your behalf.
///
/// ```
/// use jenny_rest::security::cors;
///
/// let layer = cors()
///     .allow_origin("https://app.example.com".parse::<http::HeaderValue>().unwrap());
/// ```
pub fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::ACCEPT,
            header::CONTENT_TYPE,
            header::USER_AGENT,
        ])
        .max_age(Duration::from_secs(3600))
}

/// [`cors`] with every origin allowed. Development only — it turns off the protection
/// CORS exists to provide.
pub fn permissive_cors() -> CorsLayer {
    cors().allow_origin(Any)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::routing::{get, post};
    use http::StatusCode;
    use jenny_core::domain::AuthorizationError;
    use tower::ServiceExt;

    use crate::Ctx;

    #[derive(Debug)]
    struct StaticAuthenticator;

    #[async_trait]
    impl Authenticator for StaticAuthenticator {
        async fn authenticate(
            &self,
            credentials: &Credentials,
        ) -> Result<Principal, AuthenticationError> {
            if let Credentials::Certificate(certificate) = credentials {
                return match certificate.leaf() {
                    b"good" => Ok(Principal::builder("cert-1").build()),
                    _ => Err(AuthenticationError::unauthenticated("bad certificate")),
                };
            }
            match credentials.secret() {
                Some("down") => Err(AuthenticationError::unavailable(
                    "introspection timed out",
                    std::time::Duration::from_millis(4500),
                )),
                Some("good") => Ok(Principal::builder("u-1")
                    .with_attribute("roles", vec!["Reader"])
                    .build()),
                _ => Err(AuthenticationError::unauthenticated("bad credentials")),
            }
        }
    }

    #[derive(Debug)]
    struct ReadOnlyAuthorizer;

    #[async_trait]
    impl Authorizer for ReadOnlyAuthorizer {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            if request.action() == "GET" {
                Ok(())
            } else {
                Err(AuthorizationError::denied("read-only"))
            }
        }
    }

    fn whoami_app() -> Router {
        Router::new().route(
            "/whoami",
            get(|cx: Ctx| async move {
                cx.principal()
                    .map(|p| p.id().to_string())
                    .unwrap_or_else(|| "anonymous".to_string())
            }),
        )
    }

    async fn body_string(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn parse(value: &str) -> Result<Option<Credentials>, AuthenticationError> {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        credentials_from_headers(&headers)
    }

    #[test]
    fn credentials_are_parsed_per_scheme_whatever_its_case() {
        for value in ["Bearer token", "bearer token", "BEARER  token "] {
            assert_eq!(
                parse(value).unwrap(),
                Some(Credentials::JsonWebToken("token".into())),
                "{value}"
            );
        }
        for value in ["ApiKey secret", "apikey secret"] {
            assert_eq!(
                parse(value).unwrap(),
                Some(Credentials::ApiKey("secret".into())),
                "{value}"
            );
        }
    }

    #[test]
    fn no_header_is_anonymous_but_a_bad_one_is_a_failure() {
        assert_eq!(
            credentials_from_headers(&header::HeaderMap::new()).unwrap(),
            None
        );

        for value in ["Basic abc", "Bearer", "Bearer   ", "Bearertoken", ""] {
            assert!(parse(value).is_err(), "`{value}` must not parse");
        }

        let mut twice = header::HeaderMap::new();
        twice.append(header::AUTHORIZATION, "Bearer a".parse().unwrap());
        twice.append(header::AUTHORIZATION, "Bearer b".parse().unwrap());
        assert!(credentials_from_headers(&twice).is_err());
    }

    #[tokio::test]
    async fn refusals_before_the_authenticator_are_counted_missing_or_malformed() {
        let recording = jenny_core::testing::metrics::recording();
        let count = |reason: &str| {
            recording
                .points("jenny.auth.failures")
                .iter()
                .filter(|p| p.attribute("reason") == Some(reason))
                .inspect(|p| assert_eq!(p.keys(), ["reason"]))
                .count()
        };
        let (missing, malformed) = (count("missing"), count("malformed"));
        let app = whoami_app().layer(Authentication::required(Arc::new(StaticAuthenticator)));
        app.clone()
            .oneshot(http::Request::get("/whoami").body(Body::empty()).unwrap())
            .await
            .unwrap();
        app.oneshot(
            http::Request::get("/whoami")
                .header(header::AUTHORIZATION, "Basic 4711")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert!(count("missing") > missing);
        assert!(count("malformed") > malformed);
    }

    fn with_certificate(leaf: &[u8], authorization: Option<&str>) -> http::Request<Body> {
        let mut request = http::Request::get("/whoami");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let mut request = request.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(ClientCertificate::new(leaf.to_vec(), []));
        request
    }

    #[test]
    fn a_certificate_counts_only_without_an_authorization_header() {
        let mut extensions = http::Extensions::new();
        extensions.insert(ClientCertificate::new(b"leaf".to_vec(), []));
        let none = header::HeaderMap::new();
        assert_eq!(
            credentials_from_request(&none, &extensions).unwrap(),
            Some(Credentials::Certificate(ClientCertificate::new(
                b"leaf".to_vec(),
                []
            )))
        );
        let mut bearer = header::HeaderMap::new();
        bearer.insert(header::AUTHORIZATION, "Bearer t".parse().unwrap());
        assert_eq!(
            credentials_from_request(&bearer, &extensions).unwrap(),
            Some(Credentials::JsonWebToken("t".into()))
        );
        // A malformed header is refused, not replaced by the certificate.
        let mut basic = header::HeaderMap::new();
        basic.insert(header::AUTHORIZATION, "Basic x".parse().unwrap());
        assert!(credentials_from_request(&basic, &extensions).is_err());
        assert_eq!(
            credentials_from_request(&none, &http::Extensions::new()).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_verified_client_certificate_authenticates_unless_a_header_wins() {
        let app = whoami_app().layer(Authentication::required(Arc::new(StaticAuthenticator)));
        let response = app
            .clone()
            .oneshot(with_certificate(b"good", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_string(response).await, "cert-1");

        let response = app
            .clone()
            .oneshot(with_certificate(b"good", Some("Bearer good")))
            .await
            .unwrap();
        assert_eq!(body_string(response).await, "u-1", "the header wins");

        let response = app.oneshot(with_certificate(b"other", None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn valid_credentials_reach_the_handler_as_a_principal() {
        let app = whoami_app().layer(Authentication::required(Arc::new(StaticAuthenticator)));
        let response = app
            .oneshot(
                http::Request::get("/whoami")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_string(response).await, "u-1");
    }

    #[tokio::test]
    async fn an_unavailable_source_is_a_503_with_retry_after_and_a_refusal_a_401() {
        let app = whoami_app().layer(Authentication::optional(Arc::new(StaticAuthenticator)));
        let request = |token: &str| {
            http::Request::get("/whoami")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let response = app.clone().oneshot(request("down")).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        // Whole seconds, rounded up.
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        let body = body_string(response).await;
        assert!(body.contains("urn:jenny:problem:unavailable"), "{body}");

        let response = app.oneshot(request("bad")).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));

        // Never `Retry-After: 0`.
        let response = refusal(AuthenticationError::unavailable(
            "down",
            std::time::Duration::ZERO,
        ));
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    }

    #[tokio::test]
    async fn required_authentication_rejects_missing_and_invalid_credentials() {
        let app = whoami_app().layer(Authentication::required(Arc::new(StaticAuthenticator)));

        for request in [
            http::Request::get("/whoami").body(Body::empty()).unwrap(),
            http::Request::get("/whoami")
                .header(header::AUTHORIZATION, "Bearer bad")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
        }
    }

    #[tokio::test]
    async fn optional_authentication_lets_anonymous_callers_through() {
        let app = whoami_app().layer(Authentication::optional(Arc::new(StaticAuthenticator)));
        let response = app
            .oneshot(http::Request::get("/whoami").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_string(response).await, "anonymous");
    }

    #[tokio::test]
    async fn optional_authentication_still_rejects_bad_credentials() {
        let app = whoami_app().layer(Authentication::optional(Arc::new(StaticAuthenticator)));
        for value in ["Bearer bad", "Basic abc", "Bearer", "Token good"] {
            let response = app
                .clone()
                .oneshot(
                    http::Request::get("/whoami")
                        .header(header::AUTHORIZATION, value)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "`{value}` must not be downgraded to anonymous access"
            );
        }
    }

    #[tokio::test]
    async fn optional_authentication_accepts_a_lowercase_scheme() {
        let app = whoami_app().layer(Authentication::optional(Arc::new(StaticAuthenticator)));
        let response = app
            .oneshot(
                http::Request::get("/whoami")
                    .header(header::AUTHORIZATION, "bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(body_string(response).await, "u-1");
    }

    #[tokio::test]
    async fn authorization_gates_on_the_method() {
        let app = Router::new()
            .route("/notes", get(|| async { "ok" }).post(|| async { "ok" }))
            .layer(Authorization::new(Arc::new(ReadOnlyAuthorizer)))
            .layer(Authentication::required(Arc::new(StaticAuthenticator)));

        let allowed = app
            .clone()
            .oneshot(
                http::Request::get("/notes")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);

        let denied = app
            .oneshot(
                http::Request::post("/notes")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }

    /// Lets every `GET` through the gate, and cannot decide anything else, as an authorizer
    /// whose stored scopes are stale.
    #[derive(Debug)]
    struct CannotDecide;

    #[async_trait]
    impl Authorizer for CannotDecide {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            if request.action() == "GET" {
                Ok(())
            } else {
                Err(AuthorizationError::unavailable(
                    "the scopes have not loaded yet",
                    std::time::Duration::from_millis(2_500),
                ))
            }
        }
    }

    #[tokio::test]
    async fn an_authorizer_that_cannot_decide_is_a_503_with_retry_after_at_the_gate_and_in_a_use_case()
     {
        use jenny_core::port::outbound::Resource;

        let app = Router::new()
            .route(
                "/notes/{id}",
                get(|cx: Ctx| async move {
                    let note = Resource::new("Note", 7);
                    cx.authorize(&AccessRequest::new("archive", note)).await?;
                    Ok::<_, Problem>("archived")
                })
                .post(|| async { "ok" }),
            )
            .layer(Authorization::new(Arc::new(CannotDecide)))
            .layer(Authentication::required(Arc::new(StaticAuthenticator)));
        let call = |request: http::request::Builder| {
            app.clone().oneshot(
                request
                    .uri("/notes/7")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
        };

        // The gate, and a use case's own question through `Problem::from(DomainError)`.
        for method in [http::Method::POST, http::Method::GET] {
            let response = call(http::Request::builder().method(method.clone()))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{method}"
            );
            assert_eq!(response.headers()[header::RETRY_AFTER], "3", "{method}");
            let body = body_string(response).await;
            assert!(body.contains("urn:jenny:problem:unavailable"), "{body}");
            // A 5xx's detail is for the logs.
            assert!(!body.contains("scopes"), "{body}");
        }

        // A denial is still a 403, without `Retry-After`.
        let app = Router::new()
            .route("/notes/{id}", post(|| async { "ok" }))
            .layer(Authorization::new(Arc::new(ReadOnlyAuthorizer)))
            .layer(Authentication::required(Arc::new(StaticAuthenticator)));
        let denied = app
            .oneshot(
                http::Request::post("/notes/7")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(!denied.headers().contains_key(header::RETRY_AFTER));
    }

    /// Grants only what it was told to expect, and reports what it saw otherwise.
    #[derive(Debug)]
    struct Expecting(AccessRequest);

    #[async_trait]
    impl Authorizer for Expecting {
        async fn authorize(
            &self,
            _: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            if *request == self.0 {
                Ok(())
            } else {
                Err(AuthorizationError::denied(format!("saw {request:?}")))
            }
        }
    }

    #[tokio::test]
    async fn authorization_asks_about_the_route_template_inside_its_resource_and_adapter() {
        use crate::{RestAdapter, Routes};

        let expected = AccessRequest::new(
            "GET",
            Resource::new(ROUTE_KIND, "/api/notes/{id}").within(
                Resource::new(RESOURCE_KIND, "urn:my-notes:notes")
                    .within(Resource::new(ADAPTER_KIND, "urn:my-notes")),
            ),
        )
        // `Router::nest` strips the mount prefix from the URI; the context must still
        // carry the path the client called.
        .with_context("path", "/api/notes/7");

        let app = RestAdapter::new("my-notes")
            .unwrap()
            .mount(Routes::new("notes").get("/notes/{id}", || async { "ok" }))
            .unwrap()
            .layer(Authorization::new(Arc::new(Expecting(expected))))
            .layer(Authentication::required(Arc::new(StaticAuthenticator)))
            .into_router();

        let response = app
            .oneshot(
                http::Request::get("/api/notes/7")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, StatusCode::OK, "{}", body_string(response).await);
    }

    #[tokio::test]
    async fn the_authorizer_reaches_the_use_case_through_the_context() {
        use jenny_core::port::outbound::Resource;

        let app = Router::new()
            .route(
                "/notes/{id}",
                get(|cx: Ctx| async move {
                    // The note's owner decides, which no route-level rule can know.
                    let note = Resource::new("Note", 7).with_attribute("owner", "u-1");
                    match cx.authorize(&AccessRequest::new("archive", note)).await {
                        Ok(()) => "archived".to_string(),
                        Err(e) => e.to_string(),
                    }
                }),
            )
            .layer(Authorization::new(Arc::new(OwnerOrGet)))
            .layer(Authentication::required(Arc::new(StaticAuthenticator)));

        let response = app
            .oneshot(
                http::Request::get("/notes/7")
                    .header(header::AUTHORIZATION, "Bearer good")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(body_string(response).await, "archived");
    }

    /// Allows any `GET`, and `archive` on resources the principal owns.
    #[derive(Debug)]
    struct OwnerOrGet;

    #[async_trait]
    impl Authorizer for OwnerOrGet {
        async fn authorize(
            &self,
            principal: &Principal,
            request: &AccessRequest,
        ) -> Result<(), AuthorizationError> {
            let owns = request.resource().attributes().get("owner")
                == Some(&serde_json::Value::from(principal.id()));
            if request.action() == "GET" || (request.action() == "archive" && owns) {
                Ok(())
            } else {
                Err(AuthorizationError::denied("no"))
            }
        }
    }

    fn basic_header(username: &str, password: &str) -> String {
        format!("Basic {}", BASE64.encode(format!("{username}:{password}")))
    }

    async fn basic_auth_status(header_value: Option<&str>) -> StatusCode {
        let app = Router::new()
            .route("/metrics", get(|| async { "up 1" }))
            .layer(BasicAuth::new("prometheus", "s3cret").with_realm("metrics"));

        let mut request = http::Request::get("/metrics");
        if let Some(value) = header_value {
            request = request.header(header::AUTHORIZATION, value);
        }
        app.oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn basic_auth_admits_the_configured_credential() {
        assert_eq!(
            basic_auth_status(Some(&basic_header("prometheus", "s3cret"))).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn basic_auth_rejects_everything_else() {
        for (case, value) in [
            ("no header", None),
            ("wrong password", Some(basic_header("prometheus", "wrong"))),
            ("wrong username", Some(basic_header("someone", "s3cret"))),
            ("both wrong", Some(basic_header("someone", "wrong"))),
            ("empty", Some(basic_header("", ""))),
            ("not base64", Some("Basic !!!not-base64!!!".to_string())),
            ("wrong scheme", Some("Bearer s3cret".to_string())),
            (
                "no colon",
                Some(format!("Basic {}", BASE64.encode("prometheus"))),
            ),
        ] {
            assert_eq!(
                basic_auth_status(value.as_deref()).await,
                StatusCode::UNAUTHORIZED,
                "case: {case}"
            );
        }
    }

    #[tokio::test]
    async fn a_password_may_contain_colons() {
        let app = Router::new()
            .route("/metrics", get(|| async { "up 1" }))
            .layer(BasicAuth::new("prometheus", "a:b:c"));
        let response = app
            .oneshot(
                http::Request::get("/metrics")
                    .header(header::AUTHORIZATION, basic_header("prometheus", "a:b:c"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_basic_auth_challenge_names_its_realm_and_only_that_scheme() {
        let app = Router::new()
            .route("/metrics", get(|| async { "up 1" }))
            .layer(BasicAuth::new("prometheus", "s3cret").with_realm("metrics"));
        let response = app
            .oneshot(http::Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();

        let challenges: Vec<_> = response
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            challenges,
            ["Basic realm=\"metrics\""],
            "the bearer/api-key challenge must not be offered here"
        );
    }

    #[test]
    fn credentials_are_compared_as_fixed_width_digests() {
        // The guard stores digests, not the secrets, so comparison is over equal-length
        // buffers whatever the caller sends and a length mismatch leaks no timing.
        let guard = BasicAuth::new("prometheus", "s3cret");
        assert_eq!(guard.username.len(), 32);
        assert_eq!(guard.password.len(), 32);

        let header = header::HeaderValue::from_str(&basic_header("prometheus", "s3cret")).unwrap();
        assert!(guard.accepts(Some(&header)));

        // A far shorter and a far longer attempt both simply fail.
        for wrong in ["x", &"x".repeat(4096)] {
            let header = header::HeaderValue::from_str(&basic_header("prometheus", wrong)).unwrap();
            assert!(!guard.accepts(Some(&header)));
        }
    }

    #[tokio::test]
    async fn authorization_without_a_principal_asks_for_credentials() {
        let app = Router::new()
            .route("/notes", get(|| async { "ok" }))
            .layer(Authorization::new(Arc::new(ReadOnlyAuthorizer)));
        let response = app
            .oneshot(http::Request::get("/notes").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A request from `peer` with `headers`, a connection certificate of the peer's
    /// own, and `forwarded` in its extensions, as `jenny-server` would build it.
    fn from_peer(
        peer: &str,
        forwarded: Option<&ForwardedClientCertificates>,
        headers: &[(&str, &str)],
    ) -> http::Request<Body> {
        let mut request = http::Request::get("/whoami");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(Body::empty()).unwrap();
        let extensions = request.extensions_mut();
        extensions.insert(axum::extract::ConnectInfo::<std::net::SocketAddr>(
            peer.parse().unwrap(),
        ));
        extensions.insert(ClientCertificate::new(b"the-proxy".to_vec(), []));
        if let Some(forwarded) = forwarded {
            extensions.insert(forwarded.clone());
        }
        request
    }

    /// `leaf` as a URL-encoded PEM.
    fn forwarded_pem(leaf: &[u8]) -> String {
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            BASE64.encode(leaf)
        );
        percent_encoding::utf8_percent_encode(&pem, percent_encoding::NON_ALPHANUMERIC).to_string()
    }

    #[tokio::test]
    async fn a_forwarded_certificate_authenticates_only_from_a_trusted_proxy() {
        let recording = jenny_core::testing::metrics::recording();
        let untrusted = || {
            recording
                .points("jenny.auth.failures")
                .iter()
                .filter(|p| p.attribute("reason") == Some("untrusted_proxy"))
                .count()
        };
        let before = untrusted();
        let xfcc = ForwardedClientCertificates::new(
            ForwardedCertificateFormat::Xfcc,
            ["10.0.0.0/8".parse().unwrap()],
        )
        .unwrap();
        let header = format!("By=spiffe://mesh;Cert=\"{}\"", forwarded_pem(b"good"));
        let app = whoami_app().layer(Authentication::optional(Arc::new(StaticAuthenticator)));
        let call = |request: http::Request<Body>| async {
            let response = app.clone().oneshot(request).await.unwrap();
            (response.status(), body_string(response).await)
        };

        // From the proxy: the forwarded certificate, never the proxy's own.
        let (status, body) = call(from_peer(
            "10.0.0.5:4000",
            Some(&xfcc),
            &[(XFCC_HEADER, &header)],
        ))
        .await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "cert-1"));
        let (status, body) = call(from_peer("10.0.0.5:4000", Some(&xfcc), &[])).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "anonymous"));
        // An Authorization header still wins.
        let (status, body) = call(from_peer(
            "10.0.0.5:4000",
            Some(&xfcc),
            &[(XFCC_HEADER, &header), ("authorization", "Bearer good")],
        ))
        .await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "u-1"));

        // From anyone else, or while disabled: 401, even behind `optional` and with a
        // good Authorization header or X-Forwarded-For naming the proxy.
        for request in [
            from_peer("192.0.2.1:4000", Some(&xfcc), &[(XFCC_HEADER, &header)]),
            from_peer(
                "192.0.2.1:4000",
                Some(&xfcc),
                &[
                    (XFCC_HEADER, &header),
                    ("x-forwarded-for", "10.0.0.5"),
                    ("authorization", "Bearer good"),
                ],
            ),
            from_peer("10.0.0.5:4000", None, &[(XFCC_HEADER, &header)]),
            from_peer(
                "10.0.0.5:4000",
                None,
                &[(NGINX_HEADER, &forwarded_pem(b"good"))],
            ),
        ] {
            let (status, body) = call(request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert!(body.contains("trusted proxy"), "{body}");
        }
        assert!(untrusted() >= before + 4);

        // Malformed from the proxy: 401, not anonymous.
        let (status, _) = call(from_peer(
            "10.0.0.5:4000",
            Some(&xfcc),
            &[(XFCC_HEADER, "By=spiffe://mesh;Hash=00")],
        ))
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // A forwarded certificate the authenticator refuses: 401.
        let bad = format!("Cert={}", forwarded_pem(b"bad"));
        let (status, _) = call(from_peer(
            "10.0.0.5:4000",
            Some(&xfcc),
            &[(XFCC_HEADER, &bad)],
        ))
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_nginx_certificate_authenticates_from_its_proxy() {
        let nginx = ForwardedClientCertificates::new(
            ForwardedCertificateFormat::Nginx,
            ["2001:db8::/32".parse().unwrap()],
        )
        .unwrap();
        let app = whoami_app().layer(Authentication::required(Arc::new(StaticAuthenticator)));
        let response = app
            .oneshot(from_peer(
                "[2001:db8::7]:443",
                Some(&nginx),
                &[(NGINX_HEADER, &forwarded_pem(b"good"))],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_string(response).await, "cert-1");
    }
}
