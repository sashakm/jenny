+++
title = "Recipes"
description = "Configurations for local development, production on Postgres and NATS with TLS everywhere, a TLS-terminating proxy, Kubernetes with the scaffolded chart, and a hardening checklist."
weight = 30
+++

Each recipe starts from a project made by `cargo jenny new` and shows only what
changes. The keys are in the [reference](@/configuration/reference/_index.md).

## Local development

### Everything in memory

A new project runs with no backend at all: `cargo run` (or `just run`) reads
`config.yaml`, finds no `persistence.postgres.url`, `messaging.nats.url` or
`objects.url`, and the generated wiring keeps data in memory, events on the in-process
bus. The defaults suit a laptop: plain HTTP on port 8000, one listener for the API and
the framework's endpoints, `pretty` logs at `info`.

```yaml
service_name: notes
server:
  address: "[::]:8000"
telemetry:
  logs:
    stdout: { format: pretty, level: "info,notes=debug" }
```

Set a backend for one run from the environment rather than the file, as the generated
justfile's `run-postgres`, `run-nats` and `run-objects` recipes do:

```sh
JENNY__PERSISTENCE__POSTGRES__URL=postgres://notes:notes@localhost:5432/notes cargo run
```

### With `cargo jenny dev`

`cargo jenny dev` runs the project's `compose.yaml` with its `app` profile: the service
and every backend its features need, plus a development PKI. The service's settings are
in `compose.yaml`'s `app.environment`, not in `config.yaml`, so the file stays what
`cargo run` uses. With the dev PKI (the default; `--no-dev-tls` turns it off) they are:

```yaml
JENNY__SERVER__TLS__CERT: .dev/certs/server/tls.crt            # HTTPS on 8000
JENNY__SERVER__TLS__KEY: .dev/certs/server/tls.key
JENNY__SERVER__MANAGEMENT__ADDRESS: "[::]:8081"                # mTLS: .dev/certs/developer/
JENNY__SERVER__MANAGEMENT__TLS__CLIENT_CA: .dev/certs/server/ca.crt
JENNY__SERVER__MANAGEMENT__TLS__CLIENT_AUTH: required
JENNY__PERSISTENCE__POSTGRES__URL: postgres://notes:notes@postgres:5432/notes?sslmode=verify-full&sslrootcert=.dev/certs/app/ca.crt
JENNY__MESSAGING__NATS__URL: tls://nats:4222                   # the client certificate names the NATS user
JENNY__MESSAGING__NATS__TLS__CERT: .dev/certs/app/tls.crt
JENNY__OBJECTS__URL: s3://notes                                # with AWS_ENDPOINT and keys for RustFS
JENNY__TELEMETRY__OTLP__ENDPOINT: http://otel-collector:4317
```

The certificates are renewed in place while it runs, and the service reloads them
without a restart: development exercises the same rotation as production.

## Production: Postgres and NATS, TLS everywhere

Several replicas, one database, one NATS cluster, and TLS on every hop. The file holds
what is the same everywhere; the URL with its password and other secrets come from the
environment, the certificates from mounted files.

```yaml
service_name: notes
tasks:
  lease: { backend: postgres, ttl: 30 }      # each scheduled slot on one replica
server:
  address: "[::]:8443"
  shutdown_delay_seconds: 5
  tls:
    cert: /etc/tls/server/tls.crt
    key: /etc/tls/server/tls.key
  management:
    address: "[::]:8081"
    tls:
      cert: /etc/tls/server/tls.crt
      key: /etc/tls/server/tls.key
      client_ca: /etc/tls/server/ca.crt
      client_auth: optional                  # kubelet probes carry no certificate
  endpoints:
    metrics:
      auth: { username: prometheus }         # password: JENNY__SERVER__ENDPOINTS__METRICS__AUTH__PASSWORD
telemetry:
  logs:
    stdout: { format: json, level: info }
  otlp: { endpoint: "http://otel-collector:4317" }
  sampling: { ratio: 0.1 }
messaging:
  nats:
    url: tls://nats-1:4222,tls://nats-2:4222,tls://nats-3:4222
    tls:
      ca: /etc/tls/nats/ca.crt
      cert: /etc/tls/nats/tls.crt            # mTLS: the certificate names the NATS user
      key: /etc/tls/nats/tls.key
persistence:
  postgres:
    max_connections: 20
    outbox: true                             # events committed with their write
```

```sh
JENNY__PERSISTENCE__POSTGRES__URL='postgres://notes:…@db:5432/notes?sslmode=verify-full&sslrootcert=/etc/tls/trust/ca.crt'
JENNY__SERVER__ENDPOINTS__METRICS__AUTH__PASSWORD='…'
```

With the management listener, the API port answers `/j/…` with 404, so the probes and
the scrape go to port 8081. NATS must require authentication (here, its certificate
mapping does), or caller headers on inbound events are not trusted and
`server.streams.source: nats` is refused.

## Behind a TLS-terminating proxy

TLS ends at the ingress or a mesh sidecar, which verifies the client's certificate and
forwards it in a header. The service speaks plain HTTP to the proxy and trusts the
header from the proxy's own address only:

```yaml
server:
  address: "[::]:8000"                       # no server.tls: the proxy ends TLS
  forwarded_client_cert:
    enabled: true
    format: xfcc                             # Envoy, Istio; nginx for ingress-nginx
    trusted_proxies: ["10.0.12.34/32"]       # the proxy itself, never the pod network
  management:
    address: "[::]:8081"                     # never forwarded: the header is refused here
security:
  certificates:
    principal_id: uri_san_or_common_name     # a SPIFFE id, else the CN
```

In code, the authenticator must accept certificates: hand what `server.certificates()`
returns to `AuthenticationConfig::with_certificates_enabled`.
The proxy must replace any header the caller sent and include the certificate itself:
Envoy's `forward_client_cert_details: SANITIZE_SET` with
`set_current_client_cert_details: { cert: true }`, Istio's `forwardClientCertDetails`,
or ingress-nginx's `auth-tls-verify-client: on` with
`auth-tls-pass-certificate-to-upstream: "true"`. With a sidecar in the same pod, the
trusted address is the sidecar's as the service sees it (with Istio, `127.0.0.6`).

## Kubernetes with the scaffolded chart

`cargo jenny new` writes a Helm chart to `deploy/helm/`. The service reads
`files/config.yaml` there (the project's `config.yaml` when the chart was generated),
then what the chart's values set, then the values' `config:` map on top, all mounted as
`/app/config.yaml` from a ConfigMap. A change rolls the pods. Where each setting goes:

| Setting | In `values.yaml` |
|---|---|
| Listener ports (`server.address`, `server.management.address`) | `ports.http`, `ports.management`, `management.enabled`: so the Service and the probes follow |
| Any key of the configuration, `applications.<name>` included | `config:`, merged over `config.yaml` |
| The database URL, with its password | `persistence.postgres.existingSecret` (key `url`), set as `JENNY__PERSISTENCE__POSTGRES__URL` |
| `messaging.nats.url` | `messaging.nats.url`; its client certificate, `tls.nats`, mounted at `/etc/tls/nats` |
| `objects.url` and its credentials | `objects.url`; `objects.existingSecret`, whose keys become `AWS_*` variables |
| `telemetry.otlp.endpoint` | `telemetry.otlp.endpoint` |
| `server.tls`, `server.management.tls` | `tls.mode` (`certManager` or `existingSecret`) and `tls.listeners`, mounted at `/etc/tls/server`; `clientAuth` per listener |
| Any other secret (`JENNY__…`) | `extraEnv`, from Secrets you name |
| `shutdown_delay_seconds` + `shutdown_timeout_seconds` | covered by `terminationGracePeriodSeconds` |

```yaml
# values-production.yaml
replicaCount: 3
config:
  service_name: notes
  tasks:
    lease: { backend: postgres }
  server:
    shutdown_delay_seconds: 5
  telemetry:
    logs:
      stdout: { format: json }
persistence:
  postgres:
    existingSecret: notes-db
tls:
  mode: certManager
  certManager:
    issuerRef: { name: internal-ca, kind: ClusterIssuer }
  listeners:
    enabled: true
extraEnv:
  - name: JENNY__SERVER__ENDPOINTS__METRICS__AUTH__PASSWORD
    valueFrom: { secretKeyRef: { name: notes-metrics, key: password } }
```

The chart creates no Secret: every credential comes from one you name. See
[tooling](@/features/tooling.md).

## Hardening checklist

- **A management listener.** Set `server.management.address` so health, metrics and
  OpenAPI are not on the API port, which then answers `/j/…` with 404. Give it TLS with
  `client_auth: optional` (or `required` where nothing probes it without a
  certificate), and keep `swagger` and `grpc_reflection` off where the public reaches
  them.
- **The metrics scrape.** Set `server.endpoints.metrics.auth`, or make sure only the
  scraper can reach the management port.
- **The key policy.** Keep `min_rsa_bits` at 2048 or raise it, in `security.signed_keys`
  and in your `OidcConfig`; set `valid_audience` or `valid_authorizing_parties`, never
  `skip_audience_validation` or `skip_issuer_validation`.
- **Signed keys.** Keep `max_ttl` short, mount signing keys from a secret store, and
  rotate with a `verify_only` key. With `revocation` on several replicas, use `postgres`
  or `nats`, not `memory`.
- **`max_staleness`.** Revocations (`security.signed_keys.revocation`) and scopes
  (`security.scopes`) refuse or answer 503 once older than `max_staleness`: keep it as
  short as the store's outages you would rather not serve through, and `on_stale:
  closed`.
- **Readiness.** Set `server.shutdown_delay_seconds` to about 5 on Kubernetes, and make
  `terminationGracePeriodSeconds` cover it plus `shutdown_timeout_seconds`. Readiness
  fails while a backend is down, a revocation list or the scopes are stale, or the
  service is stopping: point the readiness probe at `/j/health/ready`, liveness at
  `/j/health/live`.
- **Forwarded certificates.** Only with `trusted_proxies` listing the proxies
  themselves, and a proxy that sanitises the header.
- **NATS.** A server that requires authentication, TLS (`messaging.nats.tls`), and
  publish permissions restricted on the subjects whose caller headers you trust.
- **Secrets.** Database URLs, NATS secrets, the metrics password and the introspection
  secret through the environment or mounted files, never in the committed file.
- **Event headers.** Leave `messaging.events.headers.caller` off unless consumers need
  it: a principal id kept in a stream is personal data.
- **Unknown keys.** Most sections ignore a key they do not know: check a production
  configuration against the [reference](@/configuration/reference/_index.md).
