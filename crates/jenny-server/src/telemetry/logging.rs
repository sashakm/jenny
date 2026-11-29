//! Tracing subscriber layer construction.
//!
//! Builds the [`tracing_subscriber`] layer stack from a [`TelemetryConfig`]: one layer
//! per sink, each with its own filter (`Layer::with_filter`), rather than one global
//! filter in front of all of them. All log output — regardless of backend — flows
//! through the `tracing` instrumentation API.

use anyhow::Context;
#[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
use opentelemetry::KeyValue;
#[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::{logs::SdkLoggerProvider, trace::SdkTracerProvider};
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer, Registry,
    fmt::{
        self, FmtContext, FormatEvent, FormatFields, MakeWriter,
        format::{FmtSpan, Writer},
        time::{FormatTime, SystemTime},
    },
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
};

use super::{LogFormat, TelemetryConfig, TelemetryHandle};
#[cfg(feature = "telemetry-otlp")]
use super::{OtlpConfig, OtlpProtocol};

/// A layer of the stack, boxed so that optional layers compose without fighting the
/// type system: `Vec<Box<dyn Layer>>` implements `Layer` itself.
pub(super) type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// The OpenTelemetry providers the OTLP layers export through. Both are `None` without
/// `telemetry-otlp` or without `telemetry.otlp`.
#[derive(Default)]
pub(super) struct Providers {
    pub(super) tracer: Option<SdkTracerProvider>,
    pub(super) logger: Option<SdkLoggerProvider>,
}

/// Targets never exported over OTLP: the exporters' own transports (and the SDK's
/// internal logs) would otherwise report on themselves, each export causing the next.
#[cfg(feature = "telemetry-otlp")]
const EXPORTER_TARGETS: [&str; 5] = ["hyper", "h2", "tonic", "reqwest", "opentelemetry"];

/// Initialise the global `tracing` subscriber from the given config.
///
/// Called by [`TelemetryConfig::init`]. Builds the providers, composes the stdout and
/// OTLP layers, installs the metrics hooks, then installs the subscriber globally.
pub(super) fn init_logging(config: TelemetryConfig) -> anyhow::Result<TelemetryHandle> {
    config.validate()?;
    let rust_log = rust_log();
    // Fail on a bad `RUST_LOG` before any exporter is built.
    stdout_filter(&config, rust_log.as_deref())?;

    // Needed by any backend that labels its output with the service.
    #[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
    let service_name = config.service_name.clone().unwrap_or_default();

    // --- OTLP traces and log records ---
    #[cfg(feature = "telemetry-otlp")]
    let providers = match &config.otlp {
        Some(otlp) => {
            let tracer = tracer_provider_builder(&service_name, config.sampling.ratio)
                .with_batch_exporter(span_exporter(otlp)?)
                .build();
            opentelemetry::global::set_tracer_provider(tracer.clone());
            let logger = logger_provider_builder(&service_name)
                .with_batch_exporter(log_exporter(otlp)?)
                .build();
            Providers {
                tracer: Some(tracer),
                logger: Some(logger),
            }
        }
        None => Providers::default(),
    };
    #[cfg(not(feature = "telemetry-otlp"))]
    let providers = Providers::default();

    // --- Prometheus meter provider (telemetry-prometheus feature) ---
    #[cfg(feature = "telemetry-prometheus")]
    let prometheus_registry = {
        let (registry, provider) = build_prometheus_meter_provider(&service_name)
            .context("failed to build Prometheus meter provider")?;
        opentelemetry::global::set_meter_provider(provider);
        Some(registry)
    };

    // OTLP metric export when prometheus is not enabled
    #[cfg(all(feature = "telemetry-otlp", not(feature = "telemetry-prometheus")))]
    if let Some(otlp) = &config.otlp {
        let provider = build_otlp_meter_provider(&service_name, otlp)
            .context("failed to build OTLP meter provider")?;
        opentelemetry::global::set_meter_provider(provider);
    }

    // --- Use-case metrics and `jenny::metrics`, once a meter provider is in place ---
    // `#[jenny::use_cases]` reports through a process-wide observer, so jenny-core needs
    // no metrics dependency of its own. Installing it before the provider would bind
    // the histogram to the no-op meter for good.
    #[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
    jenny_core::port::observe_use_cases(super::use_cases::UseCaseMetrics::from_global());
    // `jenny::metrics` the same way: handles made before this bind on their next
    // recording, so services and adapters may make theirs whenever they like.
    #[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
    let metrics_installed = jenny_core::metrics::install_metrics_recorder(
        super::metrics::OtelRecorder::from_global(&service_name),
    );

    // --- W3C trace context, for the request span, event headers, the relay and consumers ---
    // Installed whether or not an endpoint is configured: without the OpenTelemetry layer
    // every span's context is empty, so it reads and writes nothing.
    #[cfg(feature = "telemetry-otlp")]
    jenny_core::trace::install_trace_propagation(super::W3cTraceContext::new());

    // --- Compose and install the global subscriber ---
    let layers = layers(
        &config,
        rust_log.as_deref(),
        std::io::stdout,
        true,
        &providers,
    )?;
    tracing_subscriber::registry()
        .with(layers)
        .try_init()
        .context("failed to install global tracing subscriber")?;
    // Said once the subscriber is up, so it is seen.
    #[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
    if !metrics_installed {
        tracing::warn!(
            "a metrics recorder was installed before telemetry started; \
             `jenny::metrics` records to it, not to OpenTelemetry"
        );
    }

    Ok(TelemetryHandle {
        tracer_provider: providers.tracer,
        logger_provider: providers.logger,
        #[cfg(feature = "telemetry-prometheus")]
        prometheus_registry,
    })
}

/// `RUST_LOG`, when it is set to something.
fn rust_log() -> Option<String> {
    std::env::var("RUST_LOG")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Parse a filter in `RUST_LOG` syntax, naming `key` when it does not parse.
pub(super) fn parse_filter(key: &str, directives: &str) -> anyhow::Result<EnvFilter> {
    EnvFilter::builder()
        .parse(directives)
        .map_err(|e| anyhow::anyhow!("invalid `{key}` {directives:?}: {e}"))
}

/// The stdout filter: `RUST_LOG` when set, else `logs.stdout.level`.
fn stdout_filter(config: &TelemetryConfig, rust_log: Option<&str>) -> anyhow::Result<EnvFilter> {
    match rust_log {
        Some(directives) => parse_filter("RUST_LOG", directives),
        None => parse_filter("telemetry.logs.stdout.level", &config.logs.stdout.level),
    }
}

/// The filter shared by spans and log records exported over OTLP.
#[cfg(feature = "telemetry-otlp")]
fn otlp_filter(config: &TelemetryConfig) -> anyhow::Result<EnvFilter> {
    let mut filter = parse_filter("telemetry.logs.otlp.level", &config.logs.otlp.level)?;
    for target in EXPORTER_TARGETS {
        filter = filter.add_directive(
            format!("{target}=off")
                .parse()
                .expect("a static directive parses"),
        );
    }
    Ok(filter)
}

/// Every layer of the stack, each behind its own filter.
///
/// `rust_log` and `writer` are parameters so that tests can capture stdout and pick the
/// override without touching the process environment.
pub(super) fn layers<W>(
    config: &TelemetryConfig,
    rust_log: Option<&str>,
    writer: W,
    ansi: bool,
    providers: &Providers,
) -> anyhow::Result<Vec<BoxedLayer>>
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let stdout = stdout_layer(config.logs.stdout.format, writer, ansi)
        .with_filter(stdout_filter(config, rust_log)?)
        .boxed();
    let mut layers = otlp_layers(config, providers)?;
    layers.insert(0, stdout);
    Ok(layers)
}

/// The OTLP layers, behind the shared `logs.otlp.level` filter: none without
/// `telemetry-otlp` or without providers.
#[cfg(feature = "telemetry-otlp")]
fn otlp_layers(config: &TelemetryConfig, providers: &Providers) -> anyhow::Result<Vec<BoxedLayer>> {
    let mut layers = Vec::new();
    // Spans to OTLP, through `tracing-opentelemetry`. It also activates each entered
    // span's OpenTelemetry context, which is what the log records below and the trace
    // ids on stdout read.
    if let Some(provider) = &providers.tracer {
        let service_name = config.service_name.clone().unwrap_or_default();
        let tracer = opentelemetry::trace::TracerProvider::tracer(provider, service_name);
        layers.push(
            tracing_opentelemetry::OpenTelemetryLayer::new(tracer)
                .with_filter(otlp_filter(config)?)
                .boxed(),
        );
    }
    // Events to OTLP log records, with the active span context.
    if let Some(provider) = &providers.logger {
        layers.push(
            opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(provider)
                .with_filter(otlp_filter(config)?)
                .boxed(),
        );
    }
    Ok(layers)
}

#[cfg(not(feature = "telemetry-otlp"))]
fn otlp_layers(_: &TelemetryConfig, _: &Providers) -> anyhow::Result<Vec<BoxedLayer>> {
    Ok(Vec::new())
}

/// The stdout layer in the configured format.
fn stdout_layer<W>(format: LogFormat, writer: W, ansi: bool) -> BoxedLayer
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let layer = fmt::layer().with_writer(writer).with_ansi(ansi);
    match format {
        LogFormat::Pretty => layer
            .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
            .event_format(ShortTraceId(
                fmt::format()
                    .with_target(true)
                    .with_file(true)
                    .with_line_number(true)
                    .without_time(),
            ))
            .boxed(),
        LogFormat::Compact => layer
            .event_format(ShortTraceId(
                fmt::format().compact().with_target(true).without_time(),
            ))
            .boxed(),
        LogFormat::Json => layer
            .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
            .event_format(TraceIds(
                fmt::format()
                    .json()
                    .with_target(true)
                    .with_file(true)
                    .with_line_number(true),
            ))
            .fmt_fields(fmt::format::JsonFields::new())
            .boxed(),
    }
}

/// The trace and span id of the active OpenTelemetry context, when it is a valid one.
///
/// The OpenTelemetry layer activates a span's context when the span is entered, so this
/// is the innermost entered span the OTLP filter let through. Reading it starts no span,
/// so it cannot get in the way of a parent set right after a span is created.
fn active_ids() -> Option<(String, String)> {
    #[cfg(feature = "telemetry-otlp")]
    {
        use opentelemetry::trace::TraceContextExt;
        let cx = opentelemetry::Context::current();
        let span = cx.span();
        let span_context = span.span_context();
        if span_context.is_valid() {
            return Some((
                span_context.trace_id().to_string(),
                span_context.span_id().to_string(),
            ));
        }
    }
    None
}

/// The first 8 hex digits of the trace id, enough to find the trace.
fn short(trace_id: &str) -> &str {
    &trace_id[..8.min(trace_id.len())]
}

/// Writes the timestamp, then the short trace id when there is one, then the line the
/// wrapped format (which writes no time of its own) makes.
struct ShortTraceId<F>(F);

impl<S, N, F> FormatEvent<S, N> for ShortTraceId<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let ansi = writer.has_ansi_escapes();
        if ansi {
            writer.write_str("\x1b[2m")?;
        }
        SystemTime.format_time(&mut writer)?;
        if ansi {
            writer.write_str("\x1b[0m")?;
        }
        writer.write_char(' ')?;
        if let Some((trace_id, _)) = active_ids() {
            write!(writer, "{} ", short(&trace_id))?;
        }
        self.0.format_event(ctx, writer, event)
    }
}

/// Adds `trace_id` and `span_id`, in full, to the object the wrapped JSON format makes.
struct TraceIds<F>(F);

impl<S, N, F> FormatEvent<S, N> for TraceIds<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let Some((trace_id, span_id)) = active_ids() else {
            return self.0.format_event(ctx, writer, event);
        };
        let mut line = String::new();
        self.0.format_event(ctx, Writer::new(&mut line), event)?;
        // The JSON format writes one object: insert the ids right after its `{`. Hex
        // ids need no escaping.
        match line.strip_prefix('{') {
            Some(rest) => {
                let separator = if rest.starts_with('}') { "" } else { "," };
                write!(
                    writer,
                    "{{\"trace_id\":\"{trace_id}\",\"span_id\":\"{span_id}\"{separator}{rest}"
                )
            }
            None => writer.write_str(&line),
        }
    }
}

/// OTel SDK resource carrying service identity attributes.
///
/// Shared by every exporter, so it is gated on any of them rather than on OTLP alone.
#[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
fn build_resource(service_name: &str) -> Resource {
    Resource::builder()
        .with_attribute(KeyValue::new("service.name", service_name.to_string()))
        .build()
}

/// `ParentBased(TraceIdRatioBased(ratio))`: the ratio decides for new traces, and a
/// span with a parent follows the parent's decision.
#[cfg(feature = "telemetry-otlp")]
fn sampler(ratio: f64) -> opentelemetry_sdk::trace::Sampler {
    use opentelemetry_sdk::trace::Sampler;
    Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
}

/// A tracer provider with the service's resource and the sampler, still without an
/// exporter.
#[cfg(feature = "telemetry-otlp")]
pub(super) fn tracer_provider_builder(
    service_name: &str,
    ratio: f64,
) -> opentelemetry_sdk::trace::TracerProviderBuilder {
    SdkTracerProvider::builder()
        .with_resource(build_resource(service_name))
        .with_sampler(sampler(ratio))
}

/// A logger provider with the service's resource, still without an exporter.
#[cfg(feature = "telemetry-otlp")]
pub(super) fn logger_provider_builder(
    service_name: &str,
) -> opentelemetry_sdk::logs::LoggerProviderBuilder {
    SdkLoggerProvider::builder().with_resource(build_resource(service_name))
}

/// The URL of one signal under an HTTP collector's base URL. The HTTP exporters use an
/// endpoint they are given as it is, so the path is jenny's to add, as the OTLP
/// specification does for `OTEL_EXPORTER_OTLP_ENDPOINT`.
#[cfg(feature = "telemetry-otlp")]
pub(super) fn signal_endpoint(base: &str, path: &str) -> String {
    format!("{}/{path}", base.trim_end_matches('/'))
}

/// Build the OTLP exporter of one signal over the configured protocol.
#[cfg(feature = "telemetry-otlp")]
macro_rules! otlp_exporter {
    ($exporter:ty, $otlp:expr, $path:literal, $what:literal) => {{
        use opentelemetry_otlp::{Protocol, WithExportConfig};
        let otlp: &OtlpConfig = $otlp;
        match otlp.protocol {
            OtlpProtocol::Grpc => <$exporter>::builder()
                .with_tonic()
                .with_endpoint(otlp.endpoint.as_str())
                .build(),
            OtlpProtocol::Http => <$exporter>::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(signal_endpoint(&otlp.endpoint, $path))
                .build(),
        }
        .context(concat!("failed to build the OTLP ", $what, " exporter"))
    }};
}

/// The OTLP span exporter.
#[cfg(feature = "telemetry-otlp")]
pub(super) fn span_exporter(otlp: &OtlpConfig) -> anyhow::Result<opentelemetry_otlp::SpanExporter> {
    otlp_exporter!(opentelemetry_otlp::SpanExporter, otlp, "v1/traces", "span")
}

/// The OTLP log record exporter.
#[cfg(feature = "telemetry-otlp")]
pub(super) fn log_exporter(otlp: &OtlpConfig) -> anyhow::Result<opentelemetry_otlp::LogExporter> {
    otlp_exporter!(opentelemetry_otlp::LogExporter, otlp, "v1/logs", "log")
}

/// The OTLP metric exporter (used when prometheus is not enabled).
#[cfg(all(feature = "telemetry-otlp", not(feature = "telemetry-prometheus")))]
pub(super) fn metric_exporter(
    otlp: &OtlpConfig,
) -> anyhow::Result<opentelemetry_otlp::MetricExporter> {
    otlp_exporter!(
        opentelemetry_otlp::MetricExporter,
        otlp,
        "v1/metrics",
        "metric"
    )
}

/// Build an OTLP metrics exporter and meter provider (used when prometheus is not enabled).
#[cfg(all(feature = "telemetry-otlp", not(feature = "telemetry-prometheus")))]
fn build_otlp_meter_provider(
    service_name: &str,
    otlp: &OtlpConfig,
) -> anyhow::Result<opentelemetry_sdk::metrics::SdkMeterProvider> {
    let reader =
        opentelemetry_sdk::metrics::PeriodicReader::builder(metric_exporter(otlp)?).build();

    let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_resource(build_resource(service_name))
        .with_reader(reader)
        .build();

    Ok(provider)
}

/// Build a Prometheus metrics exporter and meter provider.
/// Returns the prometheus `Registry` so the caller can expose it on a `/metrics` endpoint.
#[cfg(feature = "telemetry-prometheus")]
fn build_prometheus_meter_provider(
    service_name: &str,
) -> anyhow::Result<(
    prometheus::Registry,
    opentelemetry_sdk::metrics::SdkMeterProvider,
)> {
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .build()
        .context("failed to build Prometheus exporter")?;

    let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_resource(build_resource(service_name))
        .with_reader(exporter)
        .build();

    Ok((registry, provider))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Captures what the stdout layer writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'w> MakeWriter<'w> for Captured {
        type Writer = Captured;
        fn make_writer(&'w self) -> Self::Writer {
            self.clone()
        }
    }

    fn capturing(
        config: &TelemetryConfig,
        rust_log: Option<&str>,
        providers: &Providers,
    ) -> (impl Subscriber + Send + Sync, Captured) {
        let out = Captured::default();
        let layers = layers(config, rust_log, out.clone(), false, providers).unwrap();
        (tracing_subscriber::registry().with(layers), out)
    }

    #[test]
    fn an_invalid_level_is_an_error_naming_its_key() {
        let error = TelemetryConfig::default()
            .with_stdout_level("info,=[")
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("telemetry.logs.stdout.level"), "{error}");

        let error = TelemetryConfig::default()
            .with_otlp_level("jenny=loud")
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("telemetry.logs.otlp.level"), "{error}");

        let error = TelemetryConfig::default()
            .with_otlp_level("  ")
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("telemetry.logs.otlp.level"), "{error}");
    }

    #[test]
    fn an_invalid_rust_log_is_an_error_naming_it() {
        let error = stdout_filter(&TelemetryConfig::default(), Some("jenny=loud"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("RUST_LOG"), "{error}");
    }

    #[test]
    fn a_ratio_outside_zero_to_one_is_an_error_naming_its_key() {
        for ratio in [-0.1, 1.5, f64::NAN] {
            let error = TelemetryConfig::default()
                .with_sampling_ratio(ratio)
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("telemetry.sampling.ratio"),
                "{ratio}: {error}"
            );
        }
        for ratio in [0.0, 0.5, 1.0] {
            TelemetryConfig::default()
                .with_sampling_ratio(ratio)
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn rust_log_overrides_the_stdout_level() {
        let config = TelemetryConfig::default().with_stdout_format(LogFormat::Compact);
        let (subscriber, out) = capturing(&config, Some("debug"), &Providers::default());
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!("shown under RUST_LOG=debug");
        });
        assert!(
            out.text().contains("shown under RUST_LOG=debug"),
            "{}",
            out.text()
        );

        let (subscriber, out) = capturing(&config, None, &Providers::default());
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!("hidden at info");
            tracing::info!("shown at info");
        });
        assert!(!out.text().contains("hidden at info"), "{}", out.text());
        assert!(out.text().contains("shown at info"));
    }

    #[test]
    fn compact_is_one_line_per_event_and_json_is_one_object() {
        let config = TelemetryConfig::default().with_stdout_format(LogFormat::Compact);
        let (subscriber, out) = capturing(&config, None, &Providers::default());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("outer", k = 1);
            let _entered = span.enter();
            tracing::info!(answer = 42, "one line");
        });
        let text = out.text();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.contains("one line") && text.contains("answer=42"),
            "{text}"
        );

        let config = TelemetryConfig::default().with_stdout_format(LogFormat::Json);
        let (subscriber, out) = capturing(&config, None, &Providers::default());
        tracing::subscriber::with_default(subscriber, || tracing::info!("as json"));
        let value: serde_json::Value = serde_json::from_str(out.text().trim()).unwrap();
        assert_eq!(value["fields"]["message"], "as json");
        assert!(value.get("trace_id").is_none(), "no span context, no ids");
    }

    #[cfg(feature = "telemetry-otlp")]
    mod otlp {
        use super::*;
        use opentelemetry::trace::{
            SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
        };
        use opentelemetry_sdk::{logs::InMemoryLogExporter, trace::InMemorySpanExporter};
        use tracing_opentelemetry::OpenTelemetrySpanExt;

        fn providers(
            config: &TelemetryConfig,
        ) -> (Providers, InMemorySpanExporter, InMemoryLogExporter) {
            let spans = InMemorySpanExporter::default();
            let logs = InMemoryLogExporter::default();
            let providers = Providers {
                tracer: Some(
                    tracer_provider_builder("test", config.sampling.ratio)
                        .with_simple_exporter(spans.clone())
                        .build(),
                ),
                logger: Some(
                    logger_provider_builder("test")
                        .with_simple_exporter(logs.clone())
                        .build(),
                ),
            };
            (providers, spans, logs)
        }

        fn bodies(logs: &InMemoryLogExporter) -> Vec<String> {
            logs.get_emitted_logs()
                .unwrap()
                .iter()
                .filter_map(|log| log.record.body().map(|body| format!("{body:?}")))
                .collect()
        }

        #[test]
        fn a_debug_event_reaches_otlp_at_debug_and_not_stdout_at_info() {
            let config = TelemetryConfig::default()
                .with_stdout_format(LogFormat::Compact)
                .with_otlp_level("debug");
            let (providers, _spans, logs) = providers(&config);
            let (subscriber, out) = capturing(&config, None, &providers);
            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!("only for the collector");
                tracing::info!("for everyone");
            });

            let exported = bodies(&logs);
            assert!(
                exported
                    .iter()
                    .any(|b| b.contains("only for the collector")),
                "{exported:?}"
            );
            assert!(exported.iter().any(|b| b.contains("for everyone")));
            let text = out.text();
            assert!(!text.contains("only for the collector"), "{text}");
            assert!(text.contains("for everyone"), "{text}");
        }

        #[test]
        fn the_exporters_own_targets_never_reach_otlp() {
            // Even when asked for by name: an export must not report on itself.
            let config = TelemetryConfig::default().with_otlp_level("debug,hyper=debug");
            let (providers, _spans, logs) = providers(&config);
            let (subscriber, _out) = capturing(&config, None, &providers);
            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!(target: "hyper::client", "from hyper");
                tracing::debug!(target: "opentelemetry_sdk", "from the sdk");
                tracing::debug!(target: "reqwest::connect", "from reqwest");
                tracing::debug!(target: "jenny_server", "from jenny");
            });
            let exported = bodies(&logs);
            assert_eq!(exported.len(), 1, "{exported:?}");
            assert!(exported[0].contains("from jenny"), "{exported:?}");
        }

        #[test]
        fn spans_share_the_otlp_level() {
            let config = TelemetryConfig::default(); // otlp at info
            let (providers, spans, _logs) = providers(&config);
            let (subscriber, _out) = capturing(&config, None, &providers);
            tracing::subscriber::with_default(subscriber, || {
                tracing::info_span!("kept").in_scope(|| {
                    tracing::debug_span!("dropped").in_scope(|| {});
                });
            });
            let names: Vec<_> = spans
                .get_finished_spans()
                .unwrap()
                .into_iter()
                .map(|s| s.name.to_string())
                .collect();
            assert_eq!(names, ["kept"]);
        }

        #[test]
        fn ratio_zero_exports_no_root_spans_but_follows_a_sampled_parent() {
            let config = TelemetryConfig::default().with_sampling_ratio(0.0);
            let (providers, spans, _logs) = providers(&config);
            let (subscriber, _out) = capturing(&config, None, &providers);
            let remote = SpanContext::new(
                TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap(),
                SpanId::from_hex("00f067aa0ba902b7").unwrap(),
                TraceFlags::SAMPLED,
                true,
                TraceState::default(),
            );
            tracing::subscriber::with_default(subscriber, || {
                tracing::info_span!("root").in_scope(|| {});
                let child = tracing::info_span!("continued");
                child
                    .set_parent(opentelemetry::Context::new().with_remote_span_context(remote))
                    .unwrap();
                child.in_scope(|| {});
            });
            let finished = spans.get_finished_spans().unwrap();
            let names: Vec<_> = finished.iter().map(|s| s.name.to_string()).collect();
            assert_eq!(names, ["continued"]);
            assert_eq!(
                finished[0].span_context.trace_id().to_string(),
                "4bf92f3577b34da6a3ce929d0e0e4736"
            );
        }

        #[test]
        fn a_compact_line_carries_the_short_trace_id() {
            let config = TelemetryConfig::default().with_stdout_format(LogFormat::Compact);
            let (providers, spans, _logs) = providers(&config);
            let (subscriber, out) = capturing(&config, None, &providers);
            tracing::subscriber::with_default(subscriber, || {
                tracing::info_span!("traced").in_scope(|| tracing::info!("inside"));
                tracing::info!("outside");
            });
            let trace_id = spans.get_finished_spans().unwrap()[0]
                .span_context
                .trace_id()
                .to_string();
            let text = out.text();
            let inside = text.lines().find(|l| l.contains("inside")).unwrap();
            let outside = text.lines().find(|l| l.contains("outside")).unwrap();
            assert!(
                inside.contains(&format!(" {} ", &trace_id[..8])),
                "{inside}"
            );
            assert!(!outside.contains(&trace_id[..8]), "{outside}");
            assert!(!inside.contains(&trace_id), "only the short id: {inside}");
        }

        #[test]
        fn a_json_line_carries_the_full_ids() {
            let config = TelemetryConfig::default().with_stdout_format(LogFormat::Json);
            let (providers, spans, _logs) = providers(&config);
            let (subscriber, out) = capturing(&config, None, &providers);
            tracing::subscriber::with_default(subscriber, || {
                tracing::info_span!("traced").in_scope(|| tracing::info!("inside"));
            });
            let span = &spans.get_finished_spans().unwrap()[0];
            let line = out
                .text()
                .lines()
                .find(|l| l.contains("inside"))
                .unwrap()
                .to_string();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["trace_id"], span.span_context.trace_id().to_string());
            assert_eq!(value["span_id"], span.span_context.span_id().to_string());
            assert_eq!(value["fields"]["message"], "inside");
        }

        #[test]
        fn exporters_build_for_both_protocols() {
            // Neither connects when built; the batch processors do, later.
            for otlp in [
                OtlpConfig::new("http://127.0.0.1:4317"),
                OtlpConfig::new("http://127.0.0.1:4318/").with_protocol(OtlpProtocol::Http),
                OtlpConfig::new("https://127.0.0.1:4318").with_protocol(OtlpProtocol::Http),
            ] {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let _guard = runtime.enter();
                span_exporter(&otlp).unwrap();
                log_exporter(&otlp).unwrap();
                #[cfg(not(feature = "telemetry-prometheus"))]
                metric_exporter(&otlp).unwrap();
            }
        }

        #[test]
        fn http_endpoints_get_the_signal_path() {
            assert_eq!(
                signal_endpoint("http://collector:4318/", "v1/traces"),
                "http://collector:4318/v1/traces"
            );
            assert_eq!(
                signal_endpoint("http://collector:4318", "v1/logs"),
                "http://collector:4318/v1/logs"
            );
        }
    }
}
