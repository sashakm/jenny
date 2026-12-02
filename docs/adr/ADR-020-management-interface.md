# ADR-020: A Dedicated Management Interface

**Status:** Accepted — implemented
**Date:** 2026-11-20 (accepted 2026-11-28)

## Context

Everything the framework serves lived under `server.framework_path` (`/j`), on the same
listener as the API (ADR-007): health, metrics, the OpenAPI document and Swagger UI.
Keeping that traffic apart was a matter of policy: an ingress rule that does not route
`/j`, Basic auth on the scrape, a Cedar policy. One ingress that forwards `/` exposes
probes and metrics to the internet, and metrics leak more than people expect (ADR-005).

The tooling around a service already assumes the split. Kubelet probes, a kube-prometheus
`ServiceMonitor` and a `NetworkPolicy` are all simpler when operational traffic has a
port of its own that no `Ingress` ever names. Then the separation holds because the API
port does not serve `/j`, not because every rule in front of it is right.

Other limitations were:

- `telemetry.prometheus_port` suggested a port of its own, but it only switched the
  exporter on; `/metrics` was mounted under `/j` on the main listener. A setting named
  after a port that binds none is a trap.
- The OpenAPI document was served whenever an adapter supplied one, and Swagger UI
  whenever the `swagger-ui` feature was on. Neither could be switched off by
  configuration.
- The request trace layer wrapped every route, so every probe and every scrape was a
  request span and an access-log line, at one per few seconds per replica.

## Decision

### A second listener, opt-in

`server.management.address` (`[::]:8081`; port `0` picks a free one). Unset, everything
is on one listener, which suits `cargo run` and tests. Set, `JennyServer::bind` builds two
routers and binds two sockets, and the framework's endpoints move to the management
listener unless configured otherwise. The API router then holds the REST adapters only,
and answers `/j/…` with the usual 404 problem document, whatever sits in front of it,
except for the signed-key groups `jwks` and `keys` (ADR-023) and the caller's own
profile, `profile` (ADR-024), and the scope management group, `scopes` (ADR-025), which
other services, callers and end users need.
`ServerParts::management_addr()` reports the resolved address, as `local_addr()` does for
the API; startup logs both.

The port in docs and examples is **8081**, not 9000: the scaffold's `just run-objects`
already uses `localhost:9000` for its S3-compatible store.

The paths stay the same on both: `/j/health/ready` on the management port, too. Serving
at the root of the management port (`/metrics`, `/healthz`), as some tools default to,
was considered and rejected. Two path layouts depending on one setting is how a probe
ends up broken in exactly one environment, and every tool takes a path.

### Each endpoint group is configured on its own

`server.endpoints.<group>` decides, per group, whether it is served (`enabled`), where
(`listener: api | management`, and `grpc` for the gRPC groups), at which path (`path`), and whether it is access-logged
(`log_requests`). A key left out keeps the group's default:

| Group | Routes (default path) | `enabled` | `log_requests` |
|---|---|---|---|
| `probes` | `<fp>/health/live`, `<fp>/health/ready` | true | false |
| `status` | `<fp>/health/status`: versions, every check, its timing and error | true | false |
| `metrics` | `<fp>/metrics`, the Prometheus scrape | true (with `telemetry-prometheus`) | false |
| `openapi` | `<fp>/openapi.json` | true (with `openapi`, when an adapter supplies a document) | true |
| `swagger` | `<fp>/swagger`, Swagger UI | **false**; follows `openapi` (with `swagger-ui`) | true |
| `public_status` | `<fp>/health/public`: `up`, `degraded` or `down` | **false** | false |
| `jwks` | `<fp>/jwks.json`: the public signing keys (ADR-023) | true (with `security`, when `security.signed_keys` is set) | false |
| `keys` | `POST <fp>/keys`: mint a signed API key; with a revocation store, `DELETE <fp>/keys/{jti}` revokes one (ADR-023) | true (the same, with an authenticator and an authorizer) | true |
| `profile` | `GET`, `PATCH <fp>/me/profile`: the caller's own `user_editable` attributes (ADR-024) | true (with `security`, `with_profiles`, an authenticator and an authorizer) | true |
| `scopes` | `<fp>/scopes`, a prefix: `POST`, `GET`/`DELETE /{id}`, `PUT /{id}/parents`, `PUT`/`DELETE /{id}/members/{principal}`, `POST /{id}/merge`, `GET`/`POST /{id}/links`, `DELETE /{id}/links/{link}` (ADR-025) | true (with `security`, stored scopes, an authenticator and an authorizer) | true |
| `grpc_health` | none: `grpc.health.v1.Health` (`Check`, `Watch`), from the readiness `probes` reports (ADR-021) | true (with `grpc`) | false |
| `grpc_reflection` | none: `grpc.reflection.v1` and `v1alpha`, from the registered contracts (ADR-021) | **false** (with `grpc`) | true |

`<fp>` is `server.framework_path`. Without `management` every group defaults to the API
listener; with it, to the management listener. `swagger` is one exception: unset, it goes
wherever `openapi` is. `jwks`, `keys`, `profile` and `scopes` are the others: unset, they stay on
the API listener.

The gRPC groups (#18) choose a listener but no path, since gRPC fixes each method's: a
`path` on them is a startup error, and so are `listener: grpc` without
`server.grpc.address` and `listener: grpc` on an HTTP group. Unset, `grpc_health` goes
where `probes` would, except that without a management listener it goes to gRPC's own
when `server.grpc.address` is set; `grpc_reflection` goes where the services are (gRPC's
own listener, else the API's), which is where `grpcurl` looks. A listener that serves a
gRPC group routes `application/grpc…` requests to it. Neither gRPC group takes credentials, as
`probes` does not: reflection hands out the whole contract, so place it where only
trusted callers reach.

```yaml
server:
  management:
    address: "[::]:8081"
  endpoints:
    openapi: { listener: api, path: /docs/openapi.json }
    swagger: { enabled: true }   # beside the document, on the API listener
    public_status: { enabled: true, listener: api, path: /status }
    metrics:
      auth: { username: prometheus, password: change-me }
```

`path` replaces the default path outright, `framework_path` included. For `status`,
`metrics`, `openapi`, `public_status`, `jwks`, `keys` and `profile` it is the full path of the one route; for
`probes`, `swagger` and `scopes` it is a prefix (`<path>/live` and `<path>/ready`; the UI
under `<path>`; the scope routes under `<path>`). A group can thus be served on the API listener at a path of its own, so an
API's documentation, or a status page for its users, can be public while probes and
metrics stay internal.

Each group is a `Router` of its own, wrapped in `TraceLayer` only when it logs requests,
and merged into the router of its listener (`crates/jenny-server/src/endpoints.rs`
decides where; `server.rs` assembles). Both routers get `RequestIdLayer` outermost, the
`not_found` / `method_not_allowed` problem fallbacks and `DefaultBodyLimit`.

What cannot work stops the service in `bind`, before anything connects or binds, with an
error naming the key at fault:

- a group on `listener: management` while `server.management` is unset;
- two routes clashing on one listener: two groups, or a group inside a REST adapter's
  mount (an adapter mounted at the root claims only its own routes);
- `swagger` placed explicitly on another listener than `openapi`;
- a `path` with `{…}`, `*`, a `:` segment or `//`, which axum reads as a parameter or
  refuses, and `swagger` at `/`, which would claim every path.

### `metrics.auth` moves under `endpoints`

The scrape's Basic credentials are `server.endpoints.metrics.auth`, beside the rest of
the group's settings, rather than staying at `server.metrics.auth` with the group
configured elsewhere. Probes stay unauthenticated, as kubelet presents no credentials.

### Swagger UI depends on the `openapi` group

Swagger UI is configured with the `openapi` group's URL only and no longer serves a copy
of the document. Keeping its own copy would have meant that switching `openapi` off
leaves the document online at a second path.

So `swagger` follows `openapi`. It is off by default, even with the `swagger-ui` feature:
a browsable UI is something a service asks for, not something it ships by accident.
Enabled, it is served only while `openapi` is (with a warning at startup when it is not),
and on `openapi`'s listener unless given one. An explicit listener that differs is a
startup error, because the UI would load nothing there. Stopping the service whenever
`openapi` is off and `swagger` is not was considered: it made switching the document off
take two settings for no gain.

### No access log for probes and scrapes, by default

`probes`, `status`, `public_status`, `metrics` and `jwks` produce no request span and no
access-log line; `log_requests: true` restores both. They still pass through
`RequestIdLayer`, so the response carries an `x-request-id`, and the framework's own
handlers that log (the scrape, when encoding fails) put that id in the line themselves.
A `HealthCheck` a service registers runs inside a probe without a span, so its own log
lines carry no request id unless `probes` (or `status`) logs requests; making the log
formatter read the request id without a span is left to ADR-026. The REST adapters, the
documentation groups and the 404 fallback are traced as before.

### `public_status` reports readiness, coarsened

`status` is not fit for the public: it names every check and reports its error, which
describes the infrastructure behind the service. `public_status` says how the service is,
and nothing about why. It answers `{"status": …}` and nothing else:

- `up`, HTTP 200: ready (started, not stopping, every check up);
- `degraded`, HTTP 200: started and not stopping, at least one check failing;
- `down`, HTTP 503: not started yet, or stopping.

A liveness-only variant, so a public page never shows a dependency's outage, was
rejected: a page that says "up" while every request fails is worse than one that says
"degraded".

### Lifecycle

Both sockets are bound before `health.mark_started()`; if either bind fails (a port in
use), `bind` returns an error naming `server.address` or `server.management.address`, and
no listener serves. On shutdown:

1. readiness turns false;
2. `shutdown_delay`;
3. the API listener closes and drains;
4. the outbox relay, the broker, the NATS connection and the Postgres pool stop, in
   ADR-016's order;
5. the management listener closes last, before telemetry is dropped.

TLS and client certificates on the management listener are `server.management.tls`,
set apart from the API's `server.tls` (ADR-023): a management port may require client
certificates the API does not. A TLS listener goes through the same steps: axum's graceful shutdown drains
its connections like plain ones, and closing it aborts the handshakes in progress.

During steps 2–4 the management listener keeps answering, so a load balancer or kubelet
sees `/health/ready` report `stopping` with a 503 rather than a refused connection. The
deadline that bounded the drain (`shutdown_delay + shutdown_timeout`) also bounds the
management listener's own drain.

### What else changed

Removed outright, with no compatibility shim or special error, because nothing has been
released: `server.health`, `server.metrics` (`MetricsConfig`),
`TelemetryConfig::prometheus_port` and `with_prometheus_port`. The Prometheus exporter is
on whenever `telemetry-prometheus` is; where it is served is the `metrics` group's
business. An old key is now an unknown key, ignored like any other.

### Left to other decisions

- Whether the management listener is on by default in the Helm chart was ADR-027's
  call: it is (`management.enabled: true`). The generated `config.yaml` still leaves it
  commented out, so `cargo run` keeps one port.
- gRPC health and reflection became groups like these with ADR-021 (#18): see above.

### Alternatives considered

- Two path layouts (root-level `/metrics`, `/healthz` on the management port): see above.
- Keeping `server.metrics.auth` where it was, and a compatibility error for removed keys:
  both keep a second place to look for one group's settings, for users who do not exist.
- Swagger UI keeping its own document copy: the document would outlive `openapi: false`.
- Swagger UI on by default with `swagger-ui`, and a startup error when `openapi` is off
  but `swagger` is not: see above.
- Splitting the listener and the per-group configuration into two changes: the second
  listener's defaults only make sense with the groups.

## Consequences

- An ingress cannot publish what is not on the port it routes to.
- Two ports to expose in the container image, the chart and the docs; the generated
  `Containerfile` exposes both, 8000 and 8081, and says when the second is used.
- A probe or scrape no longer floods the access log, at the cost of having to turn
  `log_requests` on to see them.
- Breaking: `server.health`, `server.metrics` and `telemetry.prometheus_port` give way to
  `server.endpoints`; Swagger UI no longer serves its own copy of the document, and is
  off until `server.endpoints.swagger.enabled` turns it on.
