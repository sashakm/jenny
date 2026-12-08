+++
title = "server"
description = "The API listener, TLS and client certificates, certificates forwarded by a proxy, the management listener, the framework's endpoint groups, gRPC, event streams and shutdown."
weight = 30
+++

The examples quote `reference.yaml` a region at a time; its `server` section is
whole on the [reference](@/configuration/reference/_index.md)'s page.

## The API listener

{{ <code path="site/content/configuration/reference.yaml" anchor="server_listener" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `server.address` | string | `"[::]:8000"` | — | The socket address to bind. Port `0` picks a free one. `--address` replaces it. |
| `server.body_limit` | integer, bytes | `262144` (256 KiB) | — | The largest request body a handler reads; larger is `413`. Enforced when a handler reads the body, so one that ignores it answers anyway. |
| `server.api_path` | string | `/api` | — | Where REST adapters mount, unless one chose a path in code with `.at(…)`. |
| `server.framework_path` | string | `/j` | — | The prefix of the default paths of the framework's endpoints (health, metrics, OpenAPI, …), apart from your API. A group's own `path` replaces its default outright. |
| `server.shutdown_delay_seconds` | integer, seconds | `0` | — | After `SIGTERM` or `SIGINT`, how long to keep serving while readiness already answers 503, so a load balancer stops routing here first. About `5` on Kubernetes. |
| `server.shutdown_timeout_seconds` | integer, seconds | `30` | — | Then, with the listener closed, how long in-flight requests and scheduled runs may take before the server stops waiting. Kubernetes' `terminationGracePeriodSeconds` must cover both. |

There are no request-timeout or CORS keys: both are layers you add in code
(`tower_http`'s `TimeoutLayer`, `jenny_rest::security::cors()` and `permissive_cors()`). A TLS
handshake is given 10 seconds.

## `server.tls`: HTTPS and client certificates

Unset, the API listener speaks plain HTTP. Set, HTTPS, and with `client_ca`, client
certificates (ADR-023). Unknown keys stop the service.

{{ <code path="site/content/configuration/reference.yaml" anchor="server_tls" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `cert` | path | required | — | The server's certificate chain, PEM: the leaf first, then intermediates. |
| `key` | path | required | — | Its private key, PEM. |
| `client_ca` | path | unset | — | The CAs a client certificate must chain to, PEM. Needed by `optional` and `required`. |
| `client_auth` | `none` \| `optional` \| `required` | `none` | — | Whether client certificates are asked for. `optional` serves connections without one anonymously; `required` refuses them, Kubernetes' probes among them. |
| `crls` | list of paths | `[]` | — | Revocation lists for client certificates, PEM or DER. Needs `client_ca`. |
| `refresh_interval` | integer, seconds | `10` | — | How often the files are looked at. Changed files are loaded for new connections; a change that does not load keeps the previous configuration and logs an error. At least `1`. |

A verified client certificate authenticates a request that has no `Authorization`
header, once the service enables certificates
(`AuthenticationConfig::with_certificates_enabled`, with `security`): see
[`security.certificates`](@/configuration/reference/security.md#security-certificates).
The same keys configure `server.management.tls` and `server.grpc.tls`.

## `server.forwarded_client_cert`: certificates a proxy verified

When TLS ends at an ingress or a mesh sidecar, the proxy verifies the client's
certificate and forwards it in a header. Off by default, and the header then fails every
request that authentication guards (401). Unknown keys stop the service.

{{ <code path="site/content/configuration/reference.yaml" anchor="server_forwarded" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `enabled` | boolean | `false` | — | Accept the header from `trusted_proxies`, and refuse it (401, with a warning naming the peer) from anyone else. |
| `format` | `xfcc` \| `nginx` | `xfcc` | — | `xfcc`: Envoy's and Istio's `x-forwarded-client-cert`, the last element's `Cert`. `nginx`: ingress-nginx's `ssl-client-cert`, a URL-encoded PEM. |
| `header` | string | the format's | — | Another header name. `authorization`, `cookie`, `host`, `x-forwarded-for` and `forwarded` are refused at startup. |
| `trusted_proxies` | list of strings | `[]` | — | The proxies' own addresses, as IPs or CIDRs. Required when enabled. The TCP peer is compared; `X-Forwarded-For` and `Forwarded` are never read. |

The certificate is not verified again: the proxy did that, so `trusted_proxies` is the
security boundary. List only the proxies themselves, never a range that callers reach
the service from (a cluster-wide `10.0.0.0/8` lets every pod forge the header), and make
the proxy replace any header a caller sent (Envoy's `SANITIZE_SET`). The API listener
and gRPC's own listener read it; the management listener never does. The
[proxy recipe](@/configuration/recipes.md#behind-a-tls-terminating-proxy) shows a
complete setup.

## `server.management`: a listener for the framework's endpoints

Unset, the framework's endpoints share the API listener. Set, they move to a listener of
their own (ADR-020), at the same paths, and the API listener answers
`<framework_path>/…` with 404, so no ingress can publish them by accident. `jwks`,
`keys`, `profile` and `scopes` stay on the API listener: other services and users call
them.

{{ <code path="site/content/configuration/reference.yaml" anchor="server_management" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `server.management.address` | string | required | — | The socket address to bind, e.g. `"[::]:8081"`. `JENNY__SERVER__MANAGEMENT__ADDRESS` alone turns the listener on. |
| `server.management.tls` | map | unset | — | Its own TLS, with the keys of `server.tls`: a management port may require client certificates the API does not. With `client_auth: required`, kubelet probes fail; use `optional` if they probe here. |

## `server.endpoints`: the framework's endpoint groups

Each group takes the same four keys, and a key left out keeps the group's default.

| Key | Type | Default | |
|---|---|---|---|
| `enabled` | boolean | per group, below | Whether the group is served at all. |
| `listener` | `api` \| `management` \| `grpc` | `management` when `server.management` is set, else `api` | Where it is served. `management` without `server.management`, and `grpc` without `server.grpc.address` or on a group that is not gRPC, stop the service. |
| `path` | string | per group, below | Replaces the default path: the route itself for single-route groups, a prefix for `probes` (`<path>/live`, `<path>/ready`), `swagger` and `scopes`. Must be a literal path; the gRPC groups take none. |
| `log_requests` | boolean | per group, below | Whether its requests get a request span and an access-log line. They carry a request id either way. |

{{ <code path="site/content/configuration/reference.yaml" anchor="server_endpoints" /> }}

| Group | Default path | On by default | `log_requests` | Feature |
|---|---|---|---|---|
| `probes` | `/j/health/live`, `/j/health/ready` | yes | no | — |
| `status` | `/j/health/status` | yes | no | — |
| `metrics` | `/j/metrics` | yes | no | `telemetry-prometheus` |
| `openapi` | `/j/openapi.json` | yes, when an adapter supplies a document | yes | `openapi` |
| `swagger` | `/j/swagger` | no; follows `openapi`, and must share its listener | yes | `swagger-ui` |
| `public_status` | `/j/health/public` | no | no | — |
| `jwks` | `/j/jwks.json` | yes, with `security.signed_keys`; API listener | no | `security` |
| `keys` | `/j/keys` | yes, with `security.signed_keys`, an authenticator and an authorizer; API listener | yes | `security` |
| `profile` | `/j/me/profile` | yes, with `with_profiles`, an authenticator and an authorizer; API listener | yes | `security` |
| `scopes` | `/j/scopes` | yes, with scopes configured, an authenticator and an authorizer; API listener | yes | `security` |
| `grpc_health` | none: `grpc.health.v1.Health` | yes; placed like `probes`, or on gRPC's own listener | no | `grpc` |
| `grpc_reflection` | none: `grpc.reflection.v1`, `v1alpha` | no: it hands out the whole contract without credentials | yes | `grpc` |

`public_status` answers `{"status": "up" | "degraded" | "down"}` and nothing else, fit for
the public; `status` names every check and its error.

`server.endpoints.metrics` takes one more key, `auth`, with `username` and `password`
(strings, both required): HTTP Basic credentials the scraper must present. Unset, the
scrape is open, which is fine only while it is reachable from inside the cluster alone.
Set the password with `JENNY__SERVER__ENDPOINTS__METRICS__AUTH__PASSWORD`.

## `server.grpc`

With jenny's `grpc` feature (ADR-021). Unset, gRPC shares the API listener, routed by
`content-type: application/grpc…` over HTTP/2 (h2c on a plain listener, ALPN `h2` with
`server.tls`). Unknown keys stop the service.

{{ <code path="site/content/configuration/reference.yaml" anchor="server_grpc" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `server.grpc.address` | string | unset | `grpc` | A listener of its own, for load balancers that need one. The API listener then answers the application's services `UNIMPLEMENTED`. |
| `server.grpc.tls` | map | unset | `grpc` | That listener's TLS, with the keys of `server.tls`. Only with `address`. |
| `server.grpc.max_message_size` | integer, bytes | `server.body_limit` | `grpc` | The largest request message; larger is `RESOURCE_EXHAUSTED`. |

## `server.streams`

With jenny's `messaging` feature (ADR-022): where the event feed gets its events, and,
with `streams`, the limits every SSE, WebSocket and gRPC event stream shares. Unknown
keys stop the service.

{{ <code path="site/content/configuration/reference.yaml" anchor="server_streams" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `heartbeat_seconds` | integer, seconds | `15` | `streams` | Between heartbeats on an idle stream: an SSE comment line, or a WebSocket ping. 1 to 3600. |
| `max_per_instance` | integer | `1000` | `streams` | Streams open at once on this instance; past it, `429`. At least 1. |
| `max_per_principal` | integer | `10` | `streams` | Streams one principal may have open on this instance; past it, `429`. At least 1. |
| `queue` | integer | `64` | `messaging` | Events held per stream. A stream that falls behind is ended, and its client reconnects. At least 1. |
| `source` | `bus` \| `{ nats: { stream: <name> } }` | `bus` | `messaging` | `bus`: this replica's events only, enough for one replica. `nats`: what the service's `NatsGateway` publishes to `<stream>.<namespace>.<event>`, on every replica; needs `messaging.nats.url` and a NATS server that requires authentication, or the service does not start. Delivery is at most once. |

Streams end when the listeners close, after `shutdown_delay_seconds`. See
[streams](@/features/streams.md).
