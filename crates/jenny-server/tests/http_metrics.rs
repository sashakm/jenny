//! HTTP metrics and request spans through the runtime: the REST adapters and the API's
//! 404s are measured, by route template; the framework's own groups are not. And the
//! build info a bound server reports.
//!
//! A binary of its own, because it installs the process's global subscriber and the
//! metrics recorder.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jenny_core::testing::metrics::recording;
use jenny_rest::{RestAdapter, Routes};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_subscriber::layer::SubscriberExt as _;

/// The fields of every `request` span opened.
#[derive(Clone, Default)]
struct Spans(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

struct Fields<'a>(&'a mut BTreeMap<String, String>);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Spans {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attributes.metadata().name() == "request" {
            let mut fields = BTreeMap::new();
            attributes.record(&mut Fields(&mut fields));
            self.0.lock().unwrap().push(fields);
        }
    }
}

async fn get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn the_api_is_measured_by_route_template_and_its_spans_named_after_it() {
    let spans = Spans::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(spans.clone()))
        .unwrap();
    let recording = recording();

    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        env_prefix: Some("JENNY_TEST_HTTP_METRICS".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let mut config = source.server_config(&args).unwrap();
    config.server.endpoints.probes.log_requests = true;
    let parts = JennyServer::from_config(config, source, jenny_core::Service::new("m", "1.0.0"))
        .unwrap()
        .register(
            RestAdapter::new("my-notes")
                .unwrap()
                .mount(Routes::new("notes").get("/notes/{id}", || async { "{}" }))
                .unwrap(),
        )
        .unwrap()
        .bind()
        .await
        .unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    assert!(
        get(addr, "/api/notes/123")
            .await
            .starts_with("HTTP/1.0 200")
    );
    assert!(get(addr, "/nowhere/456").await.starts_with("HTTP/1.0 404"));
    assert!(
        get(addr, "/j/health/ready")
            .await
            .starts_with("HTTP/1.0 200")
    );
    handle.shutdown();
    serving.await.unwrap().unwrap();

    let durations = recording.points("http.server.request.duration");
    let routes: Vec<_> = durations
        .iter()
        .map(|p| p.attribute("http.route").unwrap().to_string())
        .collect();
    assert_eq!(
        routes,
        ["/api/notes/{id}", "unmatched"],
        "probes are not measured"
    );
    for point in recording.all() {
        assert!(
            point
                .attributes
                .values()
                .all(|v| !v.contains("123") && !v.contains("456")),
            "{point:?}"
        );
    }
    assert_eq!(
        durations[0].keys(),
        [
            "http.request.method",
            "http.response.status_code",
            "http.route"
        ]
    );

    let build = recording.points("jenny.build.info");
    assert_eq!(build.len(), 1, "{build:?}");
    assert_eq!(build[0].keys(), ["jenny.version", "service.version"]);
    assert_eq!(build[0].attribute("service.version"), Some("1.0.0"));

    let spans = spans.0.lock().unwrap().clone();
    let api = spans
        .iter()
        .find(|s| s.get("http.route").map(String::as_str) == Some("/api/notes/{id}"))
        .unwrap_or_else(|| panic!("{spans:?}"));
    assert_eq!(api["otel.name"], "GET /api/notes/{id}");
    assert!(
        spans
            .iter()
            .any(|s| s["otel.name"] == "GET" && !s.contains_key("http.route")),
        "a 404's span is named by its method alone: {spans:?}"
    );
}
