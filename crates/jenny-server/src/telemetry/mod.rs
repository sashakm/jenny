//! Observability: OpenTelemetry-compliant logging, distributed tracing, and metrics.
//!
//! All instrumentation within the framework uses the [`tracing`] crate as the unified API.
//! This module configures and wires up the backends at application startup.
//!
//! # Supported backends
//!
//! | Signal | Backend | Feature flag |
//! |---|---|---|
//! | Logs | Stdout (pretty / compact / JSON) | always |
//! | Logs + Traces | OTLP (gRPC or HTTP) → OTel Collector or Alloy → Loki / Tempo | `telemetry-otlp` |
//! | Metrics (pull) | Prometheus scrape, the `metrics` endpoint group | `telemetry-prometheus` |
//! | Metrics (push) | OTLP → OTel Collector → Mimir / Prometheus | `telemetry-otlp` |
//!
//! There is no direct Loki push: OTLP through Alloy (or an OpenTelemetry Collector) to
//! Loki is the path for logs (ADR-008, ADR-026).
//!
//! # Usage
//!
//! Call [`TelemetryConfig::init`] once at application startup, before any `tracing`
//! instrumentation fires. Hold the returned [`TelemetryHandle`] for the lifetime of the
//! process — dropping it triggers a graceful flush of all OTel exporters.
//!
//! ```ignore
//! use jenny_server::telemetry::{LogFormat, OtlpConfig, OtlpProtocol, TelemetryConfig};
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let _telemetry = TelemetryConfig::new("my-service")
//!         .with_stdout_format(LogFormat::Compact)
//!         .with_otlp_level("debug")
//!         .with_otlp(OtlpConfig::new("http://otel-collector:4318").with_protocol(OtlpProtocol::Http))
//!         .with_sampling_ratio(0.25)
//!         .init()?;
//!
//!     tracing::info!("service started");
//!     Ok(())
//! }
//! ```
//!
//! # Configuration via file
//!
//! When an application is hosted by the `jenny-server` runtime, the `telemetry` section
//! of its config file maps directly to [`TelemetryConfig`] and the runtime initialises
//! the stack during bootstrap:
//!
//! ```yaml
//! telemetry:
//!   service_name: my-service   # optional: defaults to the top-level `service_name`
//!   logs:
//!     stdout: { format: pretty, level: info }  # pretty | compact | json; RUST_LOG syntax
//!     otlp:   { level: debug }                 # log records and spans exported over OTLP
//!   otlp:                                      # requires the telemetry-otlp feature
//!     endpoint: "http://otel-collector:4317"
//!     protocol: grpc                           # grpc | http (http/protobuf, port 4318)
//!   sampling:
//!     ratio: 1.0                               # parent-based; 0.0..=1.0
//! ```
//!
//! Each sink has its own filter, in `RUST_LOG` syntax: a terminal can show `info` while
//! the collector receives `debug` records and spans. `RUST_LOG`, when set, replaces
//! `logs.stdout.level` and nothing else; the CLI's `--debug` sets it to `debug`. A
//! filter that does not parse is a startup error naming its key.
//!
//! With `telemetry-otlp` and a span context, `pretty` and `compact` lines carry the
//! first 8 hex digits of the trace id after the timestamp, and `json` objects carry
//! `trace_id` and `span_id` in full, so a line leads to its trace.
//!
//! Sampling is `ParentBased(TraceIdRatioBased(ratio))`: the ratio decides for new
//! traces, and a span with a parent (a sampled `traceparent` among them) follows it.
//!
//! With `telemetry-otlp`, [`TelemetryConfig::init`] also installs [`W3cTraceContext`]
//! as [`jenny_core::trace`]'s propagation hook, so a `traceparent` on a request continues
//! its trace through the request span, the events it raises, the outbox relay and every
//! consumer (ADR-026).
//!
//! With `telemetry-prometheus` the Prometheus exporter is always on. Where the scrape is
//! served, on which listener and behind which credentials, is the business of the
//! `server.endpoints.metrics` group ([`EndpointsConfig`](crate::EndpointsConfig)).

mod logging;
#[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
mod metrics;
#[cfg(feature = "telemetry-otlp")]
mod propagation;
#[cfg(any(feature = "telemetry-otlp", feature = "telemetry-prometheus"))]
mod use_cases;

use serde::Deserialize;

#[cfg(feature = "telemetry-otlp")]
pub use propagation::W3cTraceContext;

/// Stdout log format (`telemetry.logs.stdout.format`).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable and coloured, with the target, file, line and span fields of each
    /// event, and span open and close events. Recommended for local development.
    #[default]
    Pretty,
    /// Human-readable, one line per event.
    Compact,
    /// One JSON object per event, with `trace_id` and `span_id` in full when there is a
    /// span context. Recommended for production stdout that a log shipper reads.
    Json,
}

/// Top-level telemetry configuration: the `telemetry` section.
///
/// Can be deserialised from the application config file, or built programmatically
/// using the provided builder methods. Unknown keys are ignored, like everywhere in the
/// runtime's configuration, so the removed `log_format`, `debug`, `otlp_endpoint` and
/// `loki_url` keys no longer mean anything.
///
/// See the [module documentation](self) for examples.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TelemetryConfig {
    /// Name identifying this service in traces, metrics labels, and structured log fields.
    /// Becomes the `service.name` OTel resource attribute.
    ///
    /// Under the runtime it defaults to the top-level `service_name`; set here, it
    /// renames the service in telemetry only.
    pub service_name: Option<String>,

    /// Version of the service in telemetry. Under the runtime it defaults to the
    /// top-level `service_version`; set here, it applies to telemetry only.
    pub service_version: Option<String>,

    /// What each log sink receives, and in which format (`telemetry.logs`).
    pub logs: LogsConfig,

    /// The OTLP collector (`telemetry.otlp`). Unset, nothing is exported over OTLP.
    ///
    /// Set, it enables trace export, log record export, and metrics push (when
    /// `telemetry-prometheus` is **not** enabled). The collector routes the signals
    /// downstream: Loki for logs (through Alloy), Tempo or Jaeger for traces, Mimir or
    /// Thanos for metrics.
    ///
    /// Requires the `telemetry-otlp` feature.
    pub otlp: Option<OtlpConfig>,

    /// Head sampling of traces (`telemetry.sampling`).
    pub sampling: SamplingConfig,
}

/// The log sinks (`telemetry.logs`), each with its own filter.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LogsConfig {
    /// The stdout sink (`telemetry.logs.stdout`).
    pub stdout: StdoutLogs,
    /// What goes over OTLP (`telemetry.logs.otlp`).
    pub otlp: OtlpLogs,
}

/// The stdout sink (`telemetry.logs.stdout`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct StdoutLogs {
    /// The format of each line. Defaults to [`LogFormat::Pretty`].
    pub format: LogFormat,
    /// The filter, in `RUST_LOG` syntax (`info`, `info,jenny_server=debug`). Defaults to
    /// `info`. `RUST_LOG`, when set, replaces it.
    ///
    /// **WARNING**: `debug` and below may expose sensitive values.
    pub level: String,
}

impl Default for StdoutLogs {
    fn default() -> Self {
        Self {
            format: LogFormat::default(),
            level: DEFAULT_LEVEL.to_string(),
        }
    }
}

/// What goes over OTLP (`telemetry.logs.otlp`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OtlpLogs {
    /// The filter for both log records and spans exported over OTLP, in `RUST_LOG`
    /// syntax. Defaults to `info`. The framework's request, relay and delivery spans are
    /// `debug`, so a trace links across services only at `debug`.
    pub level: String,
}

impl Default for OtlpLogs {
    fn default() -> Self {
        Self {
            level: DEFAULT_LEVEL.to_string(),
        }
    }
}

/// The OTLP collector (`telemetry.otlp`).
#[derive(Debug, Clone, Deserialize)]
pub struct OtlpConfig {
    /// The collector's base URL: `http://otel-collector:4317` for gRPC,
    /// `http://otel-collector:4318` for HTTP, where `/v1/traces`, `/v1/logs` and
    /// `/v1/metrics` are appended. Over HTTP, `https://` uses rustls with the
    /// platform's roots.
    pub endpoint: String,
    /// The transport. Defaults to [`OtlpProtocol::Grpc`].
    #[serde(default)]
    pub protocol: OtlpProtocol,
}

impl OtlpConfig {
    /// A collector at `endpoint`, over gRPC.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            protocol: OtlpProtocol::default(),
        }
    }

    /// Set the transport.
    pub fn with_protocol(mut self, protocol: OtlpProtocol) -> Self {
        self.protocol = protocol;
        self
    }
}

/// The OTLP transport (`telemetry.otlp.protocol`).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OtlpProtocol {
    /// gRPC, conventionally on port 4317.
    #[default]
    Grpc,
    /// HTTP with protobuf bodies (`http/protobuf`), conventionally on port 4318. For
    /// proxies and agents that only pass HTTP.
    Http,
}

/// Head sampling of traces (`telemetry.sampling`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SamplingConfig {
    /// The share of new traces recorded, `0.0..=1.0`. Defaults to `1.0`, every trace.
    ///
    /// Parent-based: a span with a parent (local, or remote through `traceparent`)
    /// follows the parent's decision, so only root spans are sampled by the ratio.
    /// Tail sampling is the collector's business.
    pub ratio: f64,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self { ratio: 1.0 }
    }
}

const DEFAULT_LEVEL: &str = "info";

impl TelemetryConfig {
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: Some(service_name.into()),
            ..Default::default()
        }
    }

    /// Set the service version reported in status and telemetry.
    pub fn with_service_version(mut self, version: impl Into<String>) -> Self {
        self.service_version = Some(version.into());
        self
    }

    /// Set the stdout format (`logs.stdout.format`).
    pub fn with_stdout_format(mut self, format: LogFormat) -> Self {
        self.logs.stdout.format = format;
        self
    }

    /// Set the stdout filter (`logs.stdout.level`), in `RUST_LOG` syntax. `RUST_LOG`,
    /// when set, still replaces it.
    pub fn with_stdout_level(mut self, level: impl Into<String>) -> Self {
        self.logs.stdout.level = level.into();
        self
    }

    /// Set the filter of what goes over OTLP (`logs.otlp.level`), in `RUST_LOG` syntax.
    pub fn with_otlp_level(mut self, level: impl Into<String>) -> Self {
        self.logs.otlp.level = level.into();
        self
    }

    /// Export traces, logs and metrics to an OTLP collector (`otlp`).
    ///
    /// Has no effect unless the `telemetry-otlp` feature is enabled.
    pub fn with_otlp(mut self, otlp: OtlpConfig) -> Self {
        self.otlp = Some(otlp);
        self
    }

    /// Set the share of new traces recorded (`sampling.ratio`), `0.0..=1.0`.
    pub fn with_sampling_ratio(mut self, ratio: f64) -> Self {
        self.sampling.ratio = ratio;
        self
    }

    /// Check the filters and the sampling ratio, naming the key that is wrong.
    ///
    /// [`init`](Self::init) calls it, and the runtime calls it when it loads the
    /// configuration. `RUST_LOG` is checked by `init`.
    pub fn validate(&self) -> anyhow::Result<()> {
        for (key, level) in [
            ("telemetry.logs.stdout.level", &self.logs.stdout.level),
            ("telemetry.logs.otlp.level", &self.logs.otlp.level),
        ] {
            if level.trim().is_empty() {
                anyhow::bail!("`{key}` is empty: name a level such as `info`, or `off`");
            }
        }
        logging::parse_filter("telemetry.logs.stdout.level", &self.logs.stdout.level)?;
        logging::parse_filter("telemetry.logs.otlp.level", &self.logs.otlp.level)?;
        let ratio = self.sampling.ratio;
        if !(0.0..=1.0).contains(&ratio) {
            anyhow::bail!("invalid `telemetry.sampling.ratio` {ratio}: must be within 0.0..=1.0");
        }
        Ok(())
    }

    /// Initialise the global telemetry stack from this configuration.
    ///
    /// Sets up the `tracing` subscriber with the configured backends and installs global
    /// OpenTelemetry providers. Should be called **once** at application startup before any
    /// `tracing` instrumentation fires.
    ///
    /// Returns a [`TelemetryHandle`] that must be held for the lifetime of the process.
    /// Dropping it flushes pending OTel exports.
    ///
    /// # Errors
    ///
    /// Returns an error naming the key when a filter (or `RUST_LOG`) does not parse or the
    /// sampling ratio is out of range, and an error when an enabled exporter fails to
    /// initialise or a global subscriber is already installed.
    pub fn init(self) -> anyhow::Result<TelemetryHandle> {
        logging::init_logging(self)
    }
}

/// Holds live handles to the telemetry stack. Must be kept alive for the lifetime of the process.
///
/// Dropping this value triggers a graceful shutdown of all OTel exporters, flushing any pending
/// spans, log records, and metric data points before they are discarded.
pub struct TelemetryHandle {
    pub(crate) tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    pub(crate) logger_provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
    #[cfg(feature = "telemetry-prometheus")]
    pub(crate) prometheus_registry: Option<prometheus::Registry>,
}

impl TelemetryHandle {
    /// Returns the Prometheus metric registry, which [`TelemetryConfig::init`] always
    /// builds with the `telemetry-prometheus` feature.
    ///
    /// The `jenny-server` runtime serves it as the `metrics` endpoint group; use this to
    /// mount [`jenny_server::metrics_handler`](crate::metrics_handler) in a hand-rolled axum app.
    #[cfg(feature = "telemetry-prometheus")]
    pub fn prometheus_registry(&self) -> Option<&prometheus::Registry> {
        self.prometheus_registry.as_ref()
    }

    /// Flush and shut down all OTel exporters. Equivalent to dropping the handle.
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for TelemetryHandle {
    fn drop(&mut self) {
        if let Some(provider) = self.tracer_provider.take()
            && let Err(e) = provider.shutdown()
        {
            eprintln!("warning: OTLP tracer provider shutdown error: {e}");
        }
        if let Some(provider) = self.logger_provider.take()
            && let Err(e) = provider.shutdown()
        {
            eprintln!("warning: OTLP logger provider shutdown error: {e}");
        }
        // Meter provider shutdown is handled globally; the tracer and logger providers
        // are already shut down above via their stored handles.
    }
}
