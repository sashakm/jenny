//! HTTP server metrics, after OpenTelemetry's semantic conventions.

use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context as TaskContext, Poll};
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use http::{Method, header};
use jenny_core::metrics::{Histogram, UpDownCounter, framework};
use tower::{Layer, Service};

/// The route label of a request axum matched to no route.
pub const UNMATCHED: &str = "unmatched";

static DURATION: LazyLock<Histogram> = LazyLock::new(|| {
    framework::duration(
        "http.server.request.duration",
        "How long the server took to answer a request, by method, route and status",
    )
});
static ACTIVE: LazyLock<UpDownCounter> = LazyLock::new(|| {
    framework::up_down_counter("http.server.active_requests", "{request}")
        .description("Requests being answered right now, by method and route")
        .build()
});
static REQUEST_SIZE: LazyLock<Histogram> = LazyLock::new(|| {
    framework::histogram("http.server.request.body.size", "By")
        .description("Request body sizes, when the request declared one")
        .build()
});
static RESPONSE_SIZE: LazyLock<Histogram> = LazyLock::new(|| {
    framework::histogram("http.server.response.body.size", "By")
        .description("Response body sizes, when known before streaming")
        .build()
});

/// Records `http.server.request.duration`, `http.server.active_requests` and the body
/// sizes of every request through it.
///
/// Labels are bounded by construction: `http.request.method` is one of the methods
/// RFC 9110 and RFC 5789 define or `_OTHER`, `http.route` the matched route
/// *template* (`/notes/{id}`, never `/notes/123`) or `unmatched`, and
/// `http.response.status_code` the status. Apply it with `Router::layer`, so it runs
/// once axum has matched the route; the runtime does that for every REST adapter, and
/// for nothing the framework serves itself.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpMetrics;

impl<S> Layer<S> for HttpMetrics {
    type Service = HttpMetricsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HttpMetricsService { inner }
    }
}

#[derive(Clone, Debug)]
pub struct HttpMetricsService<S> {
    inner: S,
}

/// The method as a label: one of the standard ones, or `_OTHER`, as the conventions
/// say, because a client may send any token as a method.
pub fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

/// The matched route template of `request`, mount path included.
pub fn route_template(request: &Request) -> Option<&str> {
    request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
}

/// Takes one off `http.server.active_requests` however the request ends, cancelled
/// included.
struct Active {
    method: &'static str,
    route: String,
}

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.add(
            -1,
            &[
                ("http.request.method", self.method.to_string()),
                ("http.route", self.route.clone()),
            ],
        );
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S, B> Service<Request> for HttpMetricsService<S>
where
    S: Service<Request, Response = http::Response<B>> + Send + 'static,
    S::Future: Send + 'static,
    B: axum::body::HttpBody,
{
    type Response = http::Response<B>;
    type Error = S::Error;
    type Future = BoxFuture<Result<http::Response<B>, S::Error>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        // Nothing to build labels for: no recorder. Decided once per request, so the
        // +1 and -1 of `http.server.active_requests` always come in pairs.
        if !framework::enabled() {
            return Box::pin(self.inner.call(request));
        }
        let method = method_label(request.method());
        let route = route_template(&request).unwrap_or(UNMATCHED).to_string();
        let request_size = declared_length(request.headers());
        let started = Instant::now();
        ACTIVE.add(
            1,
            &[
                ("http.request.method", method.to_string()),
                ("http.route", route.clone()),
            ],
        );
        let active = Active {
            method,
            route: route.clone(),
        };
        let response = self.inner.call(request);
        Box::pin(async move {
            let result = response.await;
            drop(active);
            if let Ok(response) = &result {
                let attributes = [
                    ("http.request.method", method.to_string()),
                    ("http.route", route),
                    (
                        "http.response.status_code",
                        response.status().as_u16().to_string(),
                    ),
                ];
                DURATION.record(started.elapsed().as_secs_f64(), &attributes);
                if let Some(size) = request_size {
                    REQUEST_SIZE.record(size as f64, &attributes);
                }
                let response_size = response
                    .body()
                    .size_hint()
                    .exact()
                    .or_else(|| declared_length(response.headers()));
                if let Some(size) = response_size {
                    RESPONSE_SIZE.record(size as f64, &attributes);
                }
            }
            result
        })
    }
}

fn declared_length(headers: &http::HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::{get, post};
    use jenny_core::testing::metrics::recording;
    use tower::ServiceExt;

    #[tokio::test]
    async fn labels_are_the_route_template_never_the_path() {
        let recording = recording();
        let app = Router::new()
            .route("/metrics-test/notes/{id}", get(|| async { "a note" }))
            .route(
                "/metrics-test/notes",
                post(|body: String| async move { body }),
            )
            .layer(HttpMetrics);

        let response = app
            .clone()
            .oneshot(
                Request::get("/metrics-test/notes/123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        app.clone()
            .oneshot(
                Request::post("/metrics-test/notes")
                    .header(header::CONTENT_LENGTH, "5")
                    .body(Body::from("hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        app.oneshot(
            Request::builder()
                .method("BREW")
                .uri("/metrics-test/notes/123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

        let ours = |name: &str| {
            recording
                .points(name)
                .into_iter()
                .filter(|p| {
                    p.attribute("http.route")
                        .is_some_and(|r| r.starts_with("/metrics-test"))
                })
                .collect::<Vec<_>>()
        };
        let durations = ours("http.server.request.duration");
        assert_eq!(durations.len(), 3, "{durations:?}");
        for point in &durations {
            assert_eq!(
                point.keys(),
                [
                    "http.request.method",
                    "http.response.status_code",
                    "http.route"
                ]
            );
        }
        let get = &durations[0];
        assert_eq!(
            get.attribute("http.route"),
            Some("/metrics-test/notes/{id}")
        );
        assert_eq!(get.attribute("http.request.method"), Some("GET"));
        assert_eq!(get.attribute("http.response.status_code"), Some("200"));
        assert_eq!(
            durations[2].attribute("http.request.method"),
            Some("_OTHER")
        );

        let active = ours("http.server.active_requests");
        assert_eq!(active.len(), 6, "one up and one down per request");
        for point in &active {
            assert_eq!(point.keys(), ["http.request.method", "http.route"]);
        }
        for name in [
            "http.server.request.duration",
            "http.server.active_requests",
            "http.server.request.body.size",
            "http.server.response.body.size",
        ] {
            for point in ours(name) {
                assert!(
                    point.attributes.values().all(|v| !v.contains("123")),
                    "{point:?}"
                );
            }
        }
        let request_sizes = ours("http.server.request.body.size");
        assert_eq!(request_sizes.len(), 1);
        assert_eq!(request_sizes[0].value, jenny_core::metrics::Value::F64(5.0));
        assert!(!ours("http.server.response.body.size").is_empty());
    }

    #[tokio::test]
    async fn a_request_no_route_matched_is_labelled_unmatched() {
        let recording = recording();
        let app = Router::new()
            .route("/known", get(|| async { "" }))
            .fallback(|| async { http::StatusCode::NOT_FOUND })
            .layer(HttpMetrics);
        app.oneshot(
            Request::get("/metrics-test-unmatched/42")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let unmatched: Vec<_> = recording
            .points("http.server.request.duration")
            .into_iter()
            .filter(|p| p.attribute("http.route") == Some(UNMATCHED))
            .collect();
        assert!(!unmatched.is_empty());
        assert!(
            unmatched
                .iter()
                .all(|p| p.attributes.values().all(|v| !v.contains("42")))
        );
    }
}
