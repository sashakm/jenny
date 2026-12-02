//! W3C trace context end to end (ADR-026): a `traceparent` on a request continues
//! through the request span, the events it raises, the outbox relay and the consumers,
//! and a scheduled run starts a trace of its own.
//!
//! A binary of its own, because it installs the process's global subscriber (an
//! OpenTelemetry layer exporting into memory) and the trace propagation hook, both
//! once per process. Every test filters the exported spans by a trace id, or a span
//! name, only it uses.

#![cfg(all(feature = "telemetry-otlp", feature = "messaging"))]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use jenny_core::domain::{DomainError, DomainEvent};
use jenny_core::port::{Context, TRACEPARENT};
use jenny_rest::{RestAdapter, Routes};
use jenny_server::telemetry::W3cTraceContext;
use jenny_server::{ConfigSource, JennyServer, ServerArgs, ServerConfig};
use opentelemetry::trace::{SpanId, TraceContextExt as _, TraceId, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::layer::SubscriberExt as _;

/// What every test exports into.
fn exporter() -> &'static InMemorySpanExporter {
    static EXPORTER: OnceLock<(InMemorySpanExporter, SdkTracerProvider)> = OnceLock::new();
    &EXPORTER
        .get_or_init(|| {
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build();
            let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("test"));
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
                .unwrap();
            assert!(jenny_core::trace::install_trace_propagation(
                W3cTraceContext::new()
            ));
            (exporter, provider)
        })
        .0
}

/// A fresh, valid `traceparent` and its trace and span ids.
fn traceparent() -> (String, TraceId, SpanId) {
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = &uuid::Uuid::new_v4().simple().to_string()[..16];
    (
        format!("00-{trace}-{span}-01"),
        TraceId::from_hex(&trace).unwrap(),
        SpanId::from_hex(span).unwrap(),
    )
}

/// The exported spans matching `which`, once there is at least one; panics after 10 s.
async fn exported(which: impl Fn(&SpanData) -> bool) -> Vec<SpanData> {
    for _ in 0..1000 {
        let spans: Vec<SpanData> = exporter()
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .filter(|span| which(span))
            .collect();
        if !spans.is_empty() {
            return spans;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no such span was exported");
}

fn config(prefix: &str) -> (ServerConfig, ConfigSource) {
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        env_prefix: Some(format!("JENNY_TEST_TRACE_{prefix}")),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let config = source.server_config(&args).unwrap();
    (config, source)
}

/// A plain HTTP/1.0 GET carrying `traceparent`; returns the status line.
async fn get(addr: std::net::SocketAddr, path: &str, traceparent: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\ntraceparent: {traceparent}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.lines().next().unwrap_or_default().to_string()
}

/// The trace the current span belongs to.
fn current_trace() -> TraceId {
    tracing::Span::current()
        .context()
        .span()
        .span_context()
        .trace_id()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Raised {
    id: u32,
}

impl DomainEvent for Raised {
    fn name(&self) -> &str {
        "note.raised"
    }
}

#[tokio::test]
async fn a_request_continues_its_callers_trace_into_the_events_it_raises() {
    exporter();
    let (traceparent, trace_id, caller_span) = traceparent();
    let (config, source) = config("REST");
    let mut server =
        JennyServer::from_config(config, source, jenny_core::Service::new("traced", "1.0.0"))
            .unwrap();
    let handled = Arc::new(Mutex::new(None));
    let record = handled.clone();
    server
        .handle("traced.note.raised", move |_: Raised, cx: Context| {
            let record = record.clone();
            async move {
                *record.lock().unwrap() = Some((current_trace(), cx.request_id()));
                Ok::<(), DomainError>(())
            }
        })
        .unwrap();
    let events = server.events().unwrap();
    let parts = server
        .register(
            RestAdapter::new("notes")
                .unwrap()
                .mount(Routes::new("notes").get("/raise", move || {
                    let events = events.clone();
                    async move {
                        events.publish(&Raised { id: 1 }, &Context::new()).await;
                        "raised"
                    }
                }))
                .unwrap(),
        )
        .unwrap()
        .bind()
        .await
        .unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let status = get(addr, "/api/raise", &traceparent).await;
    assert!(status.contains("200"), "{status}");

    let request = exported(|s| s.span_context.trace_id() == trace_id && s.name == "GET /api/raise")
        .await
        .remove(0);
    assert_eq!(request.parent_span_id, caller_span, "a child of the caller");
    assert!(
        request
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "request_id"),
        "the request id is still recorded: {:?}",
        request.attributes
    );

    let process =
        exported(|s| s.span_context.trace_id() == trace_id && s.name == "process note.raised")
            .await
            .remove(0);
    let (handled_in, _) = handled.lock().unwrap().expect("the bus handler ran");
    assert_eq!(
        handled_in, trace_id,
        "the handler runs in the caller's trace"
    );
    assert_eq!(
        process.parent_span_id,
        request.span_context.span_id(),
        "the event carries the context it was raised in"
    );

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_malformed_traceparent_is_ignored_and_the_request_starts_a_new_trace() {
    exporter();
    let (_, trace_id, _) = traceparent();
    let malformed = format!("ff-{trace_id}-b7ad6b7169203331-01");
    let (config, source) = config("MALFORMED");
    let parts =
        JennyServer::from_config(config, source, jenny_core::Service::new("traced", "1.0.0"))
            .unwrap()
            .register(
                RestAdapter::new("notes")
                    .unwrap()
                    .mount(Routes::new("notes").get("/malformed", || async { "ok" }))
                    .unwrap(),
            )
            .unwrap()
            .bind()
            .await
            .unwrap();
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let status = get(addr, "/api/malformed", &malformed).await;
    assert!(status.contains("200"), "{status}");
    let request = exported(|s| s.name == "GET /api/malformed").await.remove(0);
    assert_ne!(request.span_context.trace_id(), trace_id);
    assert_eq!(request.parent_span_id, SpanId::INVALID, "a root");

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn each_task_run_is_a_root_span() {
    use jenny_core::task::{ScheduledTask, Task, TaskScheduler};
    use tracing::Instrument as _;

    struct Traced;

    #[async_trait::async_trait]
    impl Task for Traced {
        async fn execute(&self, _: &Context) -> anyhow::Result<()> {
            Ok(())
        }
    }

    exporter();
    let (traceparent, trace_id, _) = traceparent();
    // The scheduler itself runs inside a trace; its runs must not join it.
    let outer = tracing::info_span!("scheduling");
    assert!(jenny_core::trace::continue_from(&outer, |name| {
        (name == TRACEPARENT).then_some(traceparent.as_str())
    }));
    let scheduler = TaskScheduler::default()
        .with_task(ScheduledTask::new("trace-root-task", Traced, "*/1 * * * * * *").unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let running = tokio::spawn(
        scheduler
            .run_until(async move {
                let _ = stopped.await;
            })
            .instrument(outer),
    );

    let runs = exported(|s| s.name == "trace-root-task").await;
    stop.send(()).unwrap();
    running.await.unwrap();
    for run in runs {
        assert_eq!(run.parent_span_id, SpanId::INVALID, "a root");
        assert_ne!(run.span_context.trace_id(), trace_id);
    }
}

#[cfg(feature = "persistence")]
#[tokio::test]
async fn the_relay_publishes_each_event_in_the_trace_that_raised_it() {
    use jenny_core::port::StoreExt;
    use tracing::Instrument as _;

    let url = match std::env::var("JENNY_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_POSTGRES_URL must be set in CI")
        }
        Err(_) => return eprintln!("skipping: JENNY_TEST_POSTGRES_URL is not set"),
    };

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Note {
        id: u32,
    }
    impl jenny_core::domain::Aggregate for Note {
        type Id = u32;
        const KIND: &'static str = "note";
        fn id(&self) -> u32 {
            self.id
        }
    }
    #[derive(serde::Serialize)]
    struct Recorded;
    impl DomainEvent for Recorded {
        fn name(&self) -> &str {
            "note.recorded-for-trace"
        }
    }

    exporter();
    let (traceparent, trace_id, _) = traceparent();
    let (mut config, source) = config("OUTBOX");
    config.persistence.postgres.url = Some(url);
    config.persistence.postgres.outbox = true;
    let mut server =
        JennyServer::from_config(config, source, jenny_core::Service::new("traced", "1.0.0"))
            .unwrap();
    let postgres = server.postgres().unwrap().expect("a URL is configured");
    let table = format!("trace_outbox_{}", uuid::Uuid::new_v4().simple());
    let store = postgres.documents_in::<Note>(&table);
    let events = server.events().unwrap();
    let parts = server.bind().await.unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let raising = tracing::info_span!("use_case");
    assert!(jenny_core::trace::continue_from(&raising, |name| {
        (name == TRACEPARENT).then_some(traceparent.as_str())
    }));
    let raised_in = raising.context().span().span_context().span_id();
    async {
        store
            .add(Note { id: 1 }, Recorded)
            .raising(&events, &Context::new())
            .await
    }
    .instrument(raising)
    .await
    .unwrap();

    let publish = exported(|s| s.name == "publish note.recorded-for-trace")
        .await
        .remove(0);
    assert_eq!(publish.span_context.trace_id(), trace_id);
    // The stored context, not one the relay wrote: a replay is never enriched again.
    assert_eq!(publish.parent_span_id, raised_in);
    assert_eq!(publish.links.len(), 1, "linked to the relay pass");
    let pass = publish.links.links[0].span_context.span_id();
    assert_ne!(publish.links.links[0].span_context.trace_id(), trace_id);
    let pass = exported(|s| s.span_context.span_id() == pass)
        .await
        .remove(0);
    assert_eq!(pass.name, "outbox.relay");

    jenny_persistence::sqlx::query(jenny_persistence::sqlx::AssertSqlSafe(format!(
        "DROP TABLE \"{table}\""
    )))
    .execute(postgres.pool())
    .await
    .unwrap();
    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_jetstream_handler_continues_the_publishers_trace() {
    use jenny_messaging::{MessagingAdapter, SubjectBinding};

    let url = match std::env::var("JENNY_TEST_NATS_URL") {
        Ok(url) => url,
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_NATS_URL must be set in CI")
        }
        Err(_) => return eprintln!("skipping: JENNY_TEST_NATS_URL is not set"),
    };
    exporter();
    let (traceparent, trace_id, publisher_span) = traceparent();
    let prefix = format!("trc{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let stream = prefix.to_uppercase();
    let client = async_nats::connect(&url).await.unwrap();
    let jetstream = async_nats::jetstream::new(client);
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: stream.clone(),
            subjects: vec![format!("{prefix}.>")],
            ..Default::default()
        })
        .await
        .unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = MessagingAdapter::new("orders", &prefix)
        .unwrap()
        .stream(&stream)
        .on(
            SubjectBinding::new("orders.created"),
            move |_: serde_json::Value, _: Context| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(current_trace());
                    Ok::<(), DomainError>(())
                }
            },
        );
    let (mut config, source) = config("JETSTREAM");
    config.messaging.nats.url = Some(url);
    let parts = JennyServer::from_config(config, source, jenny_core::Service::new(&prefix, "1"))
        .unwrap()
        .register_messaging(adapter)
        .bind()
        .await
        .unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // As another jenny service's gateway would publish it: the envelope's headers on the
    // message.
    let mut headers = async_nats::HeaderMap::new();
    headers.insert(TRACEPARENT, traceparent.as_str());
    jetstream
        .publish_with_headers(
            format!("{prefix}.orders.created"),
            headers,
            r#"{"id":1}"#.into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    let handled_in = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(handled_in, trace_id);
    let process =
        exported(|s| s.span_context.trace_id() == trace_id && s.name.starts_with("process "))
            .await
            .remove(0);
    assert_eq!(process.parent_span_id, publisher_span);

    handle.shutdown();
    serving.await.unwrap().unwrap();
    jetstream.delete_stream(&stream).await.unwrap();
}

#[cfg(feature = "grpc")]
mod grpc {
    use super::*;
    use jenny_grpc::{GrpcAdapter, GrpcResult, GrpcRoutes, State};
    use jenny_macros::Dto;

    /// A ping.
    #[derive(Clone, Debug, Default, PartialEq, Dto)]
    #[dto(krate = ::jenny_core)]
    pub struct Traced {
        #[dto(tag = 1)]
        text: String,
    }

    async fn echo(State(()): State<()>, _: Context, request: Traced) -> GrpcResult<Traced> {
        Ok(request)
    }

    #[derive(Clone)]
    struct H2(hyper::client::conn::http2::SendRequest<tonic::body::Body>);

    impl tower::Service<http::Request<tonic::body::Body>> for H2 {
        type Response = http::Response<hyper::body::Incoming>;
        type Error = hyper::Error;
        type Future = futures::future::BoxFuture<'static, Result<Self::Response, hyper::Error>>;

        fn poll_ready(
            &mut self,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), hyper::Error>> {
            self.0.poll_ready(cx)
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let mut sender = self.0.clone();
            Box::pin(async move { sender.send_request(request).await })
        }
    }

    #[tokio::test]
    async fn a_grpc_call_continues_its_callers_trace_in_a_call_span_and_no_http_one() {
        exporter();
        let (traceparent, trace_id, caller_span) = traceparent();
        let (config, source) = config("GRPC");
        let adapter = GrpcAdapter::new("traced")
            .unwrap()
            .contract(jenny_core::proto::ProtoContract::new("traced.v1").message::<Traced>())
            .mount(
                "echo",
                GrpcRoutes::service("traced.v1.Echo").unary("Echo", echo),
            )
            .unwrap();
        let parts =
            JennyServer::from_config(config, source, jenny_core::Service::new("traced", "1.0.0"))
                .unwrap()
                .register_grpc(adapter)
                .unwrap()
                .bind()
                .await
                .unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let (sender, connection) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(tokio::net::TcpStream::connect(addr).await.unwrap()),
        )
        .await
        .unwrap();
        tokio::spawn(connection);
        let mut client =
            tonic::client::Grpc::with_origin(H2(sender), "http://localhost".parse().unwrap());
        client.ready().await.unwrap();
        let mut request = tonic::Request::new(Traced { text: "hi".into() });
        request
            .metadata_mut()
            .insert(TRACEPARENT, traceparent.parse().unwrap());
        client
            .unary::<Traced, Traced, _>(
                request,
                http::uri::PathAndQuery::from_static("/traced.v1.Echo/Echo"),
                tonic_prost::ProstCodec::default(),
            )
            .await
            .unwrap();

        let call = exported(|s| s.span_context.trace_id() == trace_id).await;
        assert_eq!(
            call.len(),
            1,
            "one span, the call's, and no HTTP request span: {call:?}"
        );
        let call = &call[0];
        assert_eq!(call.name, "traced.v1.Echo/Echo");
        assert_eq!(call.parent_span_id, caller_span, "a child of the caller");
        let attribute = |key: &str| {
            call.attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(attribute("rpc.system").as_deref(), Some("grpc"));
        assert_eq!(attribute("rpc.service").as_deref(), Some("traced.v1.Echo"));
        assert_eq!(attribute("rpc.method").as_deref(), Some("Echo"));
        assert_eq!(attribute("rpc.grpc.status_code").as_deref(), Some("0"));
        assert!(attribute("request_id").is_some());

        handle.shutdown();
        serving.await.unwrap().unwrap();
    }
}
