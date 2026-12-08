//! The OpenTelemetry backend of [`jenny::metrics`](jenny_core::metrics): every handle a service or the
//! framework builds becomes an instrument of the meter provider.

use std::sync::Arc;

use jenny_core::metrics::{Attribute, Descriptor, Instrument, Kind, MetricsRecorder, Scope, Value};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, UpDownCounter};

/// Makes instruments under the service's meter or the framework's (`jenny`).
pub(crate) struct OtelRecorder {
    service: Meter,
    framework: Meter,
}

impl OtelRecorder {
    /// Against the global meter provider, which must already be installed: an
    /// instrument made from the no-op provider stays a no-op.
    pub(crate) fn from_global(service_name: &str) -> Self {
        Self::new(
            opentelemetry::global::meter_with_scope(
                opentelemetry::InstrumentationScope::builder(service_name.to_string()).build(),
            ),
            opentelemetry::global::meter("jenny"),
        )
    }

    pub(crate) fn new(service: Meter, framework: Meter) -> Self {
        Self { service, framework }
    }
}

enum Otel {
    Counter(Counter<u64>),
    Histogram(Histogram<f64>),
    UpDownCounter(UpDownCounter<i64>),
    Gauge(Gauge<f64>),
}

impl MetricsRecorder for OtelRecorder {
    fn instrument(&self, descriptor: &Descriptor) -> Arc<dyn Instrument> {
        let meter = match descriptor.scope {
            Scope::Service => &self.service,
            Scope::Framework => &self.framework,
        };
        let name = descriptor.name.clone();
        let unit = descriptor.unit.clone();
        let description = descriptor.description.clone().unwrap_or_default();
        let instrument = match descriptor.kind {
            Kind::Counter => Otel::Counter(
                meter
                    .u64_counter(name)
                    .with_unit(unit)
                    .with_description(description)
                    .build(),
            ),
            Kind::UpDownCounter => Otel::UpDownCounter(
                meter
                    .i64_up_down_counter(name)
                    .with_unit(unit)
                    .with_description(description)
                    .build(),
            ),
            Kind::Gauge => Otel::Gauge(
                meter
                    .f64_gauge(name)
                    .with_unit(unit)
                    .with_description(description)
                    .build(),
            ),
            // `Kind` is non-exhaustive; anything new is a distribution until it has a
            // mapping of its own.
            _ => {
                let builder = meter
                    .f64_histogram(name)
                    .with_unit(unit)
                    .with_description(description);
                Otel::Histogram(match &descriptor.boundaries {
                    Some(boundaries) => builder.with_boundaries(boundaries.clone()).build(),
                    None => builder.build(),
                })
            }
        };
        Arc::new(instrument)
    }
}

impl Instrument for Otel {
    fn record(&self, value: Value, attributes: &[Attribute]) {
        let attributes: Vec<KeyValue> = attributes
            .iter()
            .map(|(key, value)| KeyValue::new(*key, value.clone()))
            .collect();
        match self {
            Otel::Counter(counter) => counter.add(as_u64(value), &attributes),
            Otel::Histogram(histogram) => histogram.record(as_f64(value), &attributes),
            Otel::UpDownCounter(counter) => counter.add(as_i64(value), &attributes),
            Otel::Gauge(gauge) => gauge.record(as_f64(value), &attributes),
        }
    }
}

// Each handle records its own kind's type; these only make a mismatch harmless.
fn as_u64(value: Value) -> u64 {
    match value {
        Value::U64(v) => v,
        Value::I64(v) => u64::try_from(v).unwrap_or(0),
        Value::F64(v) => v.max(0.0) as u64,
    }
}

fn as_i64(value: Value) -> i64 {
    match value {
        Value::U64(v) => i64::try_from(v).unwrap_or(i64::MAX),
        Value::I64(v) => v,
        Value::F64(v) => v as i64,
    }
}

fn as_f64(value: Value) -> f64 {
    match value {
        Value::U64(v) => v as f64,
        Value::I64(v) => v as f64,
        Value::F64(v) => v,
    }
}

#[cfg(all(test, feature = "telemetry-prometheus"))]
mod tests {
    use super::*;
    use jenny_core::metrics;
    use opentelemetry::metrics::MeterProvider as _;

    #[test]
    fn service_and_framework_metrics_land_in_the_prometheus_registry() {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .build()
            .unwrap();
        let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_reader(exporter)
            .build();
        let recorder = OtelRecorder::new(provider.meter("my-notes"), provider.meter("jenny"));

        let archived = metrics::counter("notes.archived", "{note}")
            .description("Notes archived")
            .build();
        recorder
            .instrument(archived.descriptor())
            .record(Value::U64(3), &[("trigger", "expiry".into())]);
        let active =
            metrics::framework::up_down_counter("http.server.active_requests", "{request}").build();
        recorder
            .instrument(active.descriptor())
            .record(Value::I64(1), &[("http.request.method", "GET".into())]);
        let lag = metrics::framework::gauge("jenny.outbox.lag", "s").build();
        recorder
            .instrument(lag.descriptor())
            .record(Value::F64(0.5), &[]);
        let build = metrics::framework::gauge("jenny.build.info", "{build}").build();
        recorder
            .instrument(build.descriptor())
            .record(Value::F64(1.0), &[("service.version", "1.2.3".into())]);
        let duration = metrics::framework::duration("jenny.task.duration", "How long");
        recorder
            .instrument(duration.descriptor())
            .record(Value::F64(0.02), &[("task", "expiry".into())]);

        let mut text = Vec::new();
        prometheus::Encoder::encode(
            &prometheus::TextEncoder::new(),
            &registry.gather(),
            &mut text,
        )
        .unwrap();
        let text = String::from_utf8(text).unwrap();
        // Label order is the exporter's business, so look for each line's parts.
        let line = |prefix: &str, parts: &[&str]| {
            text.lines().any(|line| {
                line.starts_with(prefix) && parts.iter().all(|part| line.contains(part))
            })
        };
        assert!(
            line(
                "notes_archived_total{",
                &[
                    r#"otel_scope_name="my-notes""#,
                    r#"trigger="expiry""#,
                    "} 3"
                ]
            ),
            "{text}"
        );
        assert!(
            line(
                "http_server_active_requests{",
                &[
                    r#"otel_scope_name="jenny""#,
                    r#"http_request_method="GET""#,
                    "} 1"
                ]
            ),
            "{text}"
        );
        assert!(line("jenny_outbox_lag_seconds{", &["} 0.5"]), "{text}");
        // An annotation unit adds no suffix: `jenny_build_info`, as dashboards expect,
        // where the unit `1` would have made it `jenny_build_info_ratio`.
        assert!(
            line("jenny_build_info{", &[r#"service_version="1.2.3""#, "} 1"]),
            "{text}"
        );
        assert!(
            line(
                "jenny_task_duration_seconds_bucket{",
                &[r#"task="expiry""#, r#"le="0.025""#, "} 1"]
            ),
            "{text}"
        );
    }
}
