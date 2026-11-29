# ADR-008: Observability

**Status:** Accepted — use-case and framework metrics, W3C trace-context propagation, per-sink log modes and sampling built (ADR-012, ADR-026); direct Loki push removed (ADR-026); where the scrape is served is ADR-020's
**Date:** 2026-08-24

## Context

jenny targets production services, so structured logging, distributed tracing and metrics
are requirements rather than extras. The constraint that shapes the design is that
service authors should instrument their code without learning, or depending on, whichever
backend is deployed.

## Decision

### `tracing` is the instrumentation API; the subscriber is a wiring decision

All framework code and all service code instruments with `tracing` — `info!`, `error!`,
`#[instrument]`. Nothing outside the telemetry module names an exporter.

Which backends receive that is decided once, at startup, from configuration. Service
authors never depend on OpenTelemetry directly. This is the same inversion as everywhere
else in the framework: instrumentation is a port, exporters are adapters.

### Each backend must work alone

Not a design decision so much as a scar. The subscriber composition was gated on
`all(telemetry-otlp, telemetry-loki)`, so a service enabling only OTLP built its exporter
layers and then dropped them — it compiled, tested green under `--all-features`, and
exported nothing. Enabling only `telemetry-loki` or only `telemetry-prometheus` did not
compile at all.

`--all-features` cannot catch this class of bug by construction. `just features` now
builds each backend and each pair on its own (ADR-002).

### Backends

| Signal | Backend | Feature |
|---|---|---|
| Logs | stdout, pretty, compact or JSON | always |
| Logs + traces | OTLP (gRPC or HTTP/protobuf) → Alloy or an OTel Collector → Loki, Tempo | `telemetry-otlp` |
| Metrics (pull) | Prometheus scrape, the `metrics` endpoint group (ADR-020) | `telemetry-prometheus` |
| Metrics (push) | OTLP → Collector | `telemetry-otlp` |

The **recommended production path is OTLP to an OpenTelemetry Collector** (or Grafana
Alloy, which is one), which fans out to whatever is downstream and provides buffering,
retry and tail sampling without the service knowing. Logs reach Loki that way: OTLP to
Alloy, and Alloy's Loki exporter (or Loki's own OTLP endpoint) from there. Direct Loki
push (`telemetry-loki`) was removed by ADR-026 as a second way of doing the same thing.
Prometheus scraping remains the simpler alternative for metrics when there is no
Collector. Which sink receives which level, the stdout format, the OTLP protocol and
head sampling are configured per sink (ADR-026).

A note, because the requirement is often phrased this way: **metrics do not go to Loki.**
Loki ingests log streams, not time series. Prometheus (or Mimir/Thanos for long-term
storage) is where metrics go; both are usually read through Grafana.

### Configuration and lifetime

The `telemetry` section of the config file deserialises directly into `TelemetryConfig`,
and the runtime initialises the stack during bootstrap — before anything else runs, so no
instrumentation is lost to a late subscriber.

`init()` returns a `TelemetryHandle` that must be held for the process lifetime. Dropping
it flushes pending spans, log records and metric points. The runtime holds it and drops
it after the server stops, so a graceful shutdown does not lose the last few seconds of
telemetry — which is exactly the window that matters when diagnosing a shutdown.

### Correlation

Every driving adapter builds a `Context` with a request id (ADR-003). The REST adapter
reuses an inbound `x-request-id` when there is one, so an id set by a gateway or an
upstream service survives the hop, and mints one otherwise.

That same id is the `instance` field of a `Problem` (ADR-005). A user quoting an error
message is quoting something greppable in the logs.

### Not implemented

Nothing is left here. W3C trace-context propagation, once listed, is built as ADR-026
decides: `traceparent` and `tracestate` are extracted on REST requests, carried in event
headers through the outbox, and restored by the relay and every consumer, through a
propagation hook in `jenny-core` that `jenny-server` backs with OpenTelemetry. Outbound
HTTP clients are the service's own.

Framework metrics, once listed here, are built: services and the framework record
through `jenny::metrics`, a recorder hook in `jenny-core` that `jenny-server` backs with
OpenTelemetry, and HTTP, store, outbox, event, security and task metrics are listed in
ADR-026.

## Consequences

- Services instrument with one API and choose backends in configuration.
- `jenny-server` carries the OTel SDK and `tracing-subscriber`; `jenny-core`, which the
  domain depends on, carries only `tracing`. The exporters are feature-gated, so a
  service that logs to stdout does not compile OTLP.
- Every request gets an id before anything else sees it (`RequestIdLayer`): kept from an
  inbound `x-request-id` UUID, echoed in the response, recorded on the request span,
  used as the `Context` request id and as the `instance` of every problem document.
- Telemetry is up before the first line of service code runs and flushed after the last.
- With `telemetry-otlp`, a trace spans service boundaries: the request, its events, the
  outbox relay and the consumers (ADR-026).
