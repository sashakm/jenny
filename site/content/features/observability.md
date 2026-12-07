+++
title = "Observability"
description = "Logs, traces and metrics from tracing, to stdout, OTLP or Prometheus, with one request id throughout."
weight = 100
+++

Everything in jenny instruments with `tracing`, and services never depend on
OpenTelemetry: which backends receive logs, traces and metrics is configuration, with
the `telemetry-otlp` and `telemetry-prometheus` features for OTLP and Prometheus. Each
sink has its own filter, so a terminal can show readable `info` lines while the
collector gets `debug` spans.

```yaml
telemetry:
  logs:
    stdout: { format: pretty, level: info }  # pretty | compact | json
    otlp:   { level: debug }
  otlp:
    endpoint: "http://otel-collector:4317"
    protocol: grpc                           # or http
```

A trace crosses service boundaries as W3C trace context: a request continues its
caller's trace, and the events it raises carry it through the outbox to every consumer.
The framework measures what it owns, with bounded labels only: use cases, REST and gRPC,
Postgres, the outbox, stores, events, streams, security and tasks. For a metric of your
own, `jenny::metrics` makes counters, histograms and gauges under your service's meter:

```rust
static ARCHIVED: LazyLock<metrics::Counter> = LazyLock::new(|| {
    metrics::counter("notes.archived", "{note}").description("Notes archived").build()
});
ARCHIVED.add(1, &[("by", "user")]);
```

One request id ties it together: the `x-request-id` header, the span, the log lines and
the `instance` of any problem document.

## Go deeper

- API docs: [`jenny::metrics`](https://docs.rs/jenny/latest/jenny/metrics/index.html),
  [`jenny::trace`](https://docs.rs/jenny/latest/jenny/trace/index.html)
- Decisions: [ADR-008 observability](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-008-observability.md),
  [ADR-026 observability for day two](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-026-observability-day-two.md)
  (every metric, its unit and its labels)
- Example: [`helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk)
  (a domain metric)
