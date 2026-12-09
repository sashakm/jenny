# ADR-026: Observability for Day 2 — Meters, Instrumentation, Log Modes

**Status:** Accepted — built, except exemplars: `jenny.feed.dropped` built by #109, the `jenny.streams.*` rows for SSE by #52, for WebSocket by #53 and for gRPC by #110; the gRPC rows built by #18 (ADR-021)
**Date:** 2026-11-20

## Context

What ADR-008 built:

- `tracing` as the one instrumentation API;
- logs to stdout (pretty or JSON), over OTLP to a collector, or pushed to Loki
  (removed below);
- traces over OTLP;
- metrics pulled by Prometheus or pushed over OTLP;
- use-case metrics, through the `observe_use_cases` hook that `jenny-server` installs
  after the meter provider.

What it did not:

- **Meters for services.** ADR-008 keeps OpenTelemetry out of service code, and jenny
  offered nothing in its place. A service that wanted a counter of its own had no
  supported way to make one.
- **Framework instrumentation** beyond use cases: HTTP metrics were designed but not
  built, and the stores, the outbox, the bus, authentication and tasks reported nothing.
- **Trace context across boundaries.** `traceparent` is neither extracted nor injected,
  so a trace stops at the service's edge, and at the outbox.
- **Log modes per sink.** One `log_format` and one `debug` flag apply to every sink at
  once. Human-readable logs on stdout and full-fidelity records to the collector cannot
  be had together.

## Decision

### Meters as a jenny primitive

`jenny::metrics` (`jenny_core::metrics`) makes counters, histograms, up-down counters
and gauges:

```rust
static ARCHIVED: LazyLock<metrics::Counter> = LazyLock::new(|| {
    metrics::counter("notes.archived", "{note}")
        .description("Notes archived, by who asked")
        .build()
});

ARCHIVED.add(1, &[("by", "user")]);
```

- `counter`, `histogram` (with optional `boundaries`), `up_down_counter` and `gauge`
  take a name and a unit; the unit is required by the signature. Each returns a
  builder with an optional `description`, and `build` makes a cloneable handle.
- Recording takes `&[(&'static str, V)]` with `V: Into<Cow<'static, str>>`, so a
  `&'static str` value costs no allocation and a `String` is accepted. The rustdoc
  warns that values must come from bounded sets.
- A service's instruments go under its own meter, named after `service_name`. The
  framework's go under the meter `jenny`, through the `#[doc(hidden)]`
  `metrics::framework` entry point.
- `jenny-core` defines the handles and a process-wide `MetricsRecorder` hook,
  `install_metrics_recorder`, where the first install wins, like `observe_use_cases`.
  `jenny-server` installs an OpenTelemetry-backed recorder (`telemetry/metrics.rs`)
  right after the meter provider exists. The core takes no OpenTelemetry dependency,
  and no adapter does either: they record through the core.
- A handle binds to the recorder lazily, on its first recording after the recorder is
  installed. So an instrument made in a `static`, or before telemetry starts, still
  records. One made from the OpenTelemetry global provider before then would stay a
  no-op for good. Without a recorder (no telemetry feature), a service's recording
  does nothing past building the attributes it passed, and the framework checks
  `metrics::framework::enabled()` and builds none of its own.
- `jenny_core::testing::metrics::recording` installs a recorder that keeps every
  measurement, which is what the cardinality tests below record into.

The `metrics` crate (metrics-rs) was considered and not chosen: services would have one
metric API and the framework another. Names follow OpenTelemetry's semantic conventions
where one exists. Every duration is a histogram in seconds with
`metrics::SECONDS_BOUNDARIES`, the buckets `jenny.usecase.duration` already had, which
keeps its name, labels and buckets.

### Instrument what the framework owns

Labels come from bounded sets only: route templates, policy ids, store names. Never
ids or raw paths: one label from user input is enough to make a metrics backend fall
over. Each area has a test that records into the test recorder and asserts that the
attribute keys are exactly the ones below, and that no id or value appears among
them. For REST, `GET /notes/123` yields `http.route="/notes/{id}"` and no value
containing `123`.

| Metric | Unit | Kind | Labels | Where each label's values come from |
|---|---|---|---|---|
| `jenny.usecase.duration` | `s` | histogram | `use_case`, `outcome` | the `#[use_cases]` method name; `ok` or a `DomainError::kind` |
| `http.server.request.duration` | `s` | histogram | `http.request.method`, `http.route`, `http.response.status_code` | the nine RFC 9110/5789 methods or `_OTHER`; axum's `MatchedPath` template, or `unmatched`; the status |
| `rpc.server.call.duration` | `s` | histogram | `rpc.system`, `rpc.service`, `rpc.method`, `rpc.grpc.status_code` | `grpc`; the registered service and method names, or `other` for one no service declares; the numeric gRPC status, `1` (`CANCELLED`) when the client went away first (ADR-021) |
| `http.server.active_requests` | `{request}` | up-down counter | `http.request.method`, `http.route` | as above |
| `http.server.request.body.size` | `By` | histogram | as the duration | as above; recorded when `Content-Length` is declared |
| `http.server.response.body.size` | `By` | histogram | as the duration | as above; recorded when the size is known before streaming |
| `db.client.operation.duration` | `s` | histogram | `db.operation.name`, `db.collection.name`, `outcome` | a fixed statement name in code (`documents.load`, `table.save`, `outbox.insert`, `outbox.lock`, `graph.cypher`, …); the table or graph, named in code; `ok` or a `DomainError::kind` |
| `db.client.connection.count` | `{connection}` | gauge (sampled; the conventions' up-down counter needs every change) | `db.client.connection.state` | `idle` or `used`, sampled every 10 s by the runtime |
| `jenny.outbox.lag` | `s` | gauge | — | age of the oldest undelivered row, sampled each relay pass |
| `jenny.outbox.delivered` | `{event}` | counter | — | counted when published, so a row published again after a failed delete counts twice, as delivery is at least once |
| `jenny.outbox.failed` | `{event}` | counter | — | |
| `jenny.store.operation.duration` | `s` | histogram | `jenny.store`, `jenny.operation`, `outcome` | the Postgres table, NATS bucket, AGE graph or S3 bucket (another blob backend: its configured description), all named in code or configuration; `load`, `insert`, `save`, `remove`, `list`, `put`, `get`, `head`, `delete`, `query`; `ok` or a `DomainError::kind` |
| `jenny.events.published` | `{event}` | counter | `jenny.event.name`, `jenny.events.source` | the event's name, a constant of the code that raised it; `bus`, or `jetstream` for what the gateway forwards |
| `jenny.events.delivered` | `{event}` | counter | as published | on the bus, the event's name (written by this process); on JetStream, the subject the handler was bound to, because the publisher wrote the name header |
| `jenny.events.handler_failures` | `{event}` | counter | as delivered | as delivered; a failed or undecodable delivery |
| `jenny.events.dropped` | `{event}` | counter | as delivered, `reason` | since #122: a bus event given up on while its handler was `Unavailable`; `reason` is `retries_exhausted` (`max_deliver` calls), `retries_full` (1024 retries already pending) or `shutdown` (the drain deadline passed) |
| `jenny.feed.dropped` | `{message}` | counter | `jenny.event.name`, `reason` | the name the stream hub subscribed under (ADR-022), from the code that asked for the feed, never the message; `no_event_id` (absent or not a UUID) or `no_event_name`, for a NATS message the hub cannot make a feed item of |
| `jenny.streams.open` | `{stream}` | up-down counter | `jenny.stream.protocol`, `jenny.stream.route` | `sse` (built by #52), `websocket` (built by #53), `grpc` (built by #110: every server-streaming method of a service, not health's or reflection's); the route template the stream was declared on, mount path included (axum's `MatchedPath`), or for gRPC the method's path, `/<service>/<method>` |
| `jenny.streams.opened` | `{stream}` | counter | as open | as open; counted once the subscribe check, the limits and the feed let it open (a plain gRPC server stream: once the limits let it open and its handler returned a stream) |
| `jenny.streams.refused` | `{stream}` | counter | as open, `reason` | as open; `limit` (`server.streams.max_per_instance` or `max_per_principal`, answered 429 or `RESOURCE_EXHAUSTED`) or `forbidden` (the `subscribe` check, 403 or `PERMISSION_DENIED`) |
| `jenny.streams.events` | `{event}` | counter | as open | as open; one per event sent to a client (over gRPC, one per message a server stream sends) |
| `jenny.streams.messages` | `{message}` | counter | as open | as open; one per message received from a client (a WebSocket text frame, built by #53) |
| `jenny.streams.dropped` | `{stream}` | counter | as open, `reason` | as open; `lagged` (its feed's queue filled), `scopes_stale` (the scope ancestry went stale) or `expired` (the credential expired); not counted when the client leaves or at shutdown |
| `jenny.auth.failures` | `{request}` | counter | `reason` | `missing`, `malformed`, `untrusted_proxy`, `expired`, `bad_signature`, `unknown_key`, `revoked`, `revocation_stale`, `inactive` (an opaque token introspection refused), `audience` (an introspected token issued to another client), `unavailable` (introspection, or a `required` `userinfo`, could not be asked), `other` |
| `jenny.identity.source.duration` | `s` | histogram | `jenny.source`, `outcome` | `introspection` or `userinfo` (ADR-024); `ok`, `timeout` or `error`; one point per call to the identity provider, none for a cache hit |
| `jenny.authz.denials` | `{request}` | counter | `policy`, `action` | the determining Cedar policy id, or `default` (which since #99 also counts the requests answered unavailable before a policy source's first load), or `jenny::scopes-stale` when stored scopes are stale or not loaded yet (ADR-025; answered unavailable, 503, since #99, and counted here since nothing was allowed); an action a policy names by id, else `other`, which is every action under a policy with `action` unconstrained or constrained to an action group |
| `jenny.task.duration` | `s` | histogram | `task`, `outcome` | the task's name in code; `ok`, a `DomainError::kind`, or `error` |
| `jenny.task.last_success` | `s` | gauge | `task` | Unix seconds of the last run that succeeded |
| `jenny.task.skipped` | `{run}` | counter | `task`, `reason` | `overlap`, the previous run is still going; `lease_held`, another replica holds the slot's lease (ADR-029) |
| `jenny.build.info` | `{build}` | gauge | `service.version`, `jenny.version` | the service identity and the framework's version |
| `helpdesk.tickets.opened` (`examples/helpdesk`) | `{ticket}` | counter | `priority` | a service's own metric, as an example: `low`, `normal`, `high` or `urgent`, the example's `Priority` enum; recorded by the use case once the ticket and its event are committed |

Where they come from:

- **REST.** `jenny_rest::HttpMetrics` is a tower layer. The runtime applies it to the
  REST adapters and the API listener's 404s, and not to the framework's endpoint
  groups. The request span is named `<METHOD> <route template>` (`otel.name`), or just
  the method when nothing matched, and records `http.route`.
- **Postgres.** Every statement of the document and table stores, the outbox and the
  graph is a span named by its statement name, with no statement text and no bound
  value. sqlx 0.9 exposes the pool's size and idle count but no count of tasks waiting
  for a connection, so there is no pending-requests metric. It is left out rather than
  emulated. `Postgres::record_pool_metrics` samples a pool of your own.
- **Stores** record `jenny.store.operation.duration` and a span per operation through
  `metrics::framework::store_operation`. `Memory` and `MemoryBlobs` are test doubles
  and record nothing.
- **Authentication.** `AuthenticationConfig` reads the reason off the JWT, JWKS and
  API-key errors (`FailureReason`) without changing their types. The REST
  authentication layer and the gRPC adapter count the `missing`, `malformed` and
  `untrusted_proxy` (a forwarded client certificate from a peer outside
  `trusted_proxies`, ADR-023) they refuse before any authenticator runs; the reasons
  come from `jenny_core::credentials`, which both call. An `Authenticator` of your own counts its refusals with
  `jenny_security::authentication::count_failure` and a `FailureReason`.
  Calls to the identity provider's introspection and `userinfo` endpoints (ADR-024) are
  timed as `jenny.identity.source.duration`; answers served from their per-token cache
  are not calls.
- **Authorization.** Only the action ids the loaded policies name are labels.
  Anything else, such as a method a client made up, is `other`, so a request cannot
  add series.
- **Spans** per store operation, statement, delivery (`process <event>`), relay pass
  (`outbox.relay`) and relayed event (`publish <event>`) are at `debug` level, like the request span, so a default `info` filter neither
  prints nor exports them. Task runs are `info`, as use cases are. Which sink gets
  which level is the log-modes part below.

gRPC calls are measured by `jenny_grpc::GrpcRouter` for the application's services (not
health or reflection), when the response body ends, and traced in a `debug` span `call`
per call, named `<service>/<method>`, with `rpc.system`, `rpc.service`, `rpc.method`,
`rpc.grpc.status_code` and `request_id` (ADR-021, as built by #18). On the shared
listener a gRPC call gets that span instead of the HTTP request span, not both. Streams
(ADR-022) are measured by `jenny_core::streams::StreamMetrics`, which every stream
adapter records through: SSE as built by #52, WebSocket (`websocket`) by #53, and gRPC
by #110 (every server stream of a service, not health's or reflection's).

### Trace context across boundaries

W3C `traceparent` and `tracestate` carry a trace from a caller through the request, the
commit, the outbox relay and every consumer, in this service and in another that runs
jenny:

- **A hook in the core.** `jenny_core::trace` holds a process-wide `TracePropagation`
  (`inject` a span's context into `Headers`, `extract` a `RemoteParent` from them,
  `set_parent`, `link`), installed with `install_trace_propagation`, first install
  wins. Adapters call `trace::continue_from(&span, |name| …)` right after creating a
  span, which reads only the two headers. A `RemoteParent` is opaque, so the core names
  no OpenTelemetry type. Without a hook, every function returns at once.
- **The propagator in the server.** With `telemetry-otlp`, telemetry init installs
  `jenny_server::telemetry::W3cTraceContext`: OpenTelemetry's `TraceContextPropagator`
  over the `tracing-opentelemetry` spans. Without the feature nothing is installed, and
  nothing is read or written.
- **REST.** `request_span`, in the runtime, gives the request span the parent its
  headers carry, so `jenny-rest` stays free of OpenTelemetry. A missing or malformed
  `traceparent` (one the propagator rejects) leaves the span a root: a new trace.
  Inbound `traceparent` is trusted from any caller; sampling abuse is the collector's,
  and the sampling setting's below.
- **Events.** The `TraceContext` enricher (`jenny_core::port`, ADR-032) writes
  `TRACEPARENT` and, when there is one, `TRACESTATE` from the current span, normally the
  use case's. `messaging.events.headers.trace` turns it on in `JennyServer::events()`,
  and is on by default: a trace context identifies no one. The bus and the gateway
  carry both headers as the envelope set them and write none of their own.
- **The outbox relay** opens a `publish <event>` span per row. Its parent is the context
  stored in the row's headers, restored rather than kept in a span held open, because a
  row may be relayed minutes later by another replica. **The `publish` span links to the
  relay pass** (`outbox.relay`), and not the other way round: a pass handles rows from
  many traces, and a link on each `publish` span keeps the pass a short trace of its own
  while every event's trace shows which pass delivered it. A row with no trace context
  (stored with `trace: false`, or before this) is published in a child span of the
  pass, with no link. The envelope is replayed unchanged, never enriched again.
- **Consumers.** The `process <event>` span of a bus handler and of a JetStream consumer
  takes the message's context as its parent, so the handler, its use case and what it
  raises join the trace.
- **Tasks.** Each run's span is created with no parent at all (`parent: None`): a
  firing has no caller, so runs never chain onto the scheduler's trace or each other's.
- **The request id** (ADR-008) is unchanged and still recorded on the request, use-case
  and task spans; it correlates logs, the trace id correlates traces.

Restoring a parent works on a span only before it is first entered, which is why every
adapter does it right after creating the span. The spans the context hangs on (request,
`publish`, `process`) are at `debug`, as above: under an `info` filter they do not
exist, the use case becomes a root, and the trace does not link across hops. With
per-sink levels (below), `telemetry.logs.otlp.level: debug` exports them while stdout
stays at `info`.

On NATS, header names are matched exactly, so a publisher that is not jenny must send
`traceparent` and `tracestate` in lower case, as W3C Trace Context recommends; HTTP
headers are case-insensitive as always.

A gRPC call's span continues the `traceparent`/`tracestate` of its metadata through
`continue_from`, as the REST request span does (ADR-021). Stream extraction comes with
ADR-022, and outbound HTTP clients are left to the service.

### Log modes per sink

```yaml
telemetry:
  logs:
    stdout: { format: pretty, level: info }  # pretty | compact | json; RUST_LOG syntax
    otlp:   { level: info }                  # log records and spans exported over OTLP
  otlp:
    endpoint: "http://otel-collector:4317"
    protocol: grpc                           # grpc | http (http/protobuf)
  sampling:
    ratio: 1.0                               # parent-based; 0.0..=1.0
```

- **A filter per sink.** The stdout layer and the two OTLP layers (spans through
  `tracing-opentelemetry`, log records through `opentelemetry-appender-tracing`) each
  sit behind their own filter (`Layer::with_filter`), not one global `EnvFilter`. Spans
  and log records share `logs.otlp.level`, so one knob decides what the collector gets.
  The OTLP filter always turns off `hyper`, `h2`, `tonic`, `reqwest` and
  `opentelemetry`, even over a directive of the user's for the same target, so that an
  export does not report on itself. Targets match by prefix, so a crate whose name
  starts with one of these (`hyperion`) is not exported either.
- **`RUST_LOG`**, when set, replaces `logs.stdout.level` and nothing else: it is the
  developer's knob for the terminal, not the operator's for the collector. The CLI's
  `--debug` sets `logs.stdout.level` to `debug`.
- **Errors at startup.** A level that does not parse, or a ratio outside `0.0..=1.0`,
  is an error naming the key, when the configuration loads and again in
  `TelemetryConfig::init`; a `RUST_LOG` that does not parse is one naming `RUST_LOG`,
  in `init`.
- **Stdout formats.** `pretty` is the format stdout always had (target, file, line, span
  fields, span open and close events); `compact` is one line per event; `json` one
  object per event. With `telemetry-otlp` and a span context, `pretty` and `compact`
  lines carry the trace id's first 8 hex digits after the timestamp, and `json` objects
  carry `trace_id` and `span_id` in full, so a line on a terminal or in a log store
  leads to its trace. Under a ratio below 1.0 the id may be of a trace that was not
  sampled; it still correlates the line with the OTLP log records. The ids are those of the OpenTelemetry context the OTel layer
  activates when a span is entered; reading it starts no span, so it does not get in the
  way of `trace::continue_from`.
- **OTLP over HTTP.** `otlp.protocol: http` sends traces, logs and metrics as
  http/protobuf (conventionally port 4318), for proxies and agents that only pass HTTP;
  `grpc` stays the default. The endpoint is the collector's base URL, and jenny appends
  `/v1/traces`, `/v1/logs` and `/v1/metrics` for HTTP, as the OTLP specification does
  for `OTEL_EXPORTER_OTLP_ENDPOINT`. The HTTP client is `opentelemetry-otlp`'s default,
  blocking reqwest, which the batch processors run on their own threads; its
  `reqwest-rustls` feature gives it the same rustls (aws-lc-rs) as the rest of the
  workspace, so an `https://` collector works. gRPC to the collector has no TLS (no
  `tls-*` feature on tonic), as before.
- **Sampling** is `ParentBased(TraceIdRatioBased(ratio))`: the ratio decides for new
  traces, and a span with a parent, a remote one from `traceparent` included, follows
  the parent's decision. Tail sampling is the collector's.
- **The old keys** (`log_format`, `debug`, `otlp_endpoint`, `loki_url`) and their builder
  methods are removed without a compatibility shim, as nothing had been released. Like
  every unknown key in the runtime's configuration, they are now ignored rather than
  refused. The builder mirrors the new shape: `with_stdout_format`, `with_stdout_level`,
  `with_otlp_level`, `with_otlp(OtlpConfig)`, `with_sampling_ratio`.
- **`telemetry-loki` is removed**, from `jenny-server` and the facade, with the
  `tracing-loki` dependency. OTLP through Alloy to Loki is the documented path (ADR-008);
  direct push was a second way to do the same thing.

### Deferred

- **Exemplars.** `opentelemetry_sdk` 0.33 records none (histograms always carry
  `exemplars: vec![]`), and `opentelemetry-prometheus` 0.33 cannot export them. They
  come once the SDK supports them.

## Consequences

- A service measures what it likes with one API, with no OpenTelemetry dependency, and
  without caring whether telemetry is up yet.
- Every metric needs a cardinality review when it is added, not after the bill: a test
  that its labels come from bounded sets, and a row in the table above.
- The framework's metrics cost a little on every request and store operation: a few
  short strings per measurement, once a recorder is installed. Without one, a check of
  `enabled()`.
- `telemetry.prometheus_port` went with ADR-020, and the `telemetry` section changed
  shape again with log modes (`log_format`, `debug`, `otlp_endpoint` and `loki_url`
  removed), as did the features (`telemetry-loki` removed): breaking.
- A level that is wrong stops the service rather than falling back to `info` silently,
  as an unparsable `RUST_LOG` used to.

## Not built yet

- Trace context on streams (ADR-022) and outbound HTTP clients.
- TLS to an OTLP collector over gRPC.
- Exemplars.
