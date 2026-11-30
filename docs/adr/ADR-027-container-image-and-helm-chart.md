# ADR-027: A Container Image and a Helm Chart from the Scaffold

**Status:** Accepted — implemented: the image (#31), the chart and its cert-manager integration (#35), the listeners' certificates (#36); the platform chart is deferred (*Later*)
**Date:** 2026-11-20 (accepted 2026-11-29)

## Context

`cargo jenny new` writes a `Dockerfile`: a build in `rust:1-slim`, then a distroless
runtime as a non-root user, exposing port 8000. It caches dependencies by building once
with stub sources. It also writes a `compose.yaml` with the local dependencies the
features need: Postgres, AGE, NATS, RustFS and an OpenTelemetry collector (ADR-009).
There is nothing for Kubernetes.

Implementors start from very different places. Some have a cluster with Postgres, an
observability stack and S3 already running, and only need the service deployed. Others
want to run everything themselves: Postgres, NATS, S3, and an observability stack of
Loki, Tempo, Prometheus, Grafana and Alloy.

Certificates are the other half of a deployment. The service presents a client
certificate to NATS (ADR-031) and can terminate TLS on its own listeners, with client
certificates checked against a `client_ca` (ADR-023). Both reload their files when they
change, which only pays off if something rotates them. In a cluster that is usually
cert-manager.

This ADR covers the image and the chart. The developer loop that runs the same image's
`dev` stage, its dev PKI and its dev identity providers are ADR-034.

## Decision

### The container image: a `Containerfile`

The scaffold writes a `Containerfile`, not a `Dockerfile` (implemented by #31). Podman and
Buildah read a `Containerfile` natively; with Docker, `docker build -f Containerfile` is
the spelling, which the generated `justfile` uses. Keeping `Dockerfile` would suit Docker
alone, and Docker is not the only engine ADR-034 supports.

- **Dependency caching with `cargo-chef`**, replacing today's stub-source build. That
  trick breaks as soon as a project is a workspace (ADR-028's `frontend/`) or has a
  `build.rs`; cargo-chef computes the dependency recipe from the manifests instead.
- **Distroless `cc`**, as today, as a non-root user, and compatible with a read-only
  root filesystem: nothing is written outside a mounted temp directory.
- **Configuration** from a mounted file and the environment. No secret is baked into
  the image.
- **Two ports**: the API (8000) and management (8081, ADR-020).
- **A `dev` stage** with the toolchain and `watchexec`, which compose's `app` service
  builds and runs with the sources bind-mounted (ADR-034). It is a stage of the same
  file rather than a second file, so the toolchain the image builds with and the one
  development runs on cannot drift apart.

Multi-arch builds (amd64, arm64) and an SBOM, from a CI template the scaffold would
write, stay open and are not part of this series.

### A chart for the service, and only the service

`deploy/helm/<name>/` (implemented by #35) contains:

- a Deployment with:
  - probes on the management port when the management listener (ADR-020) is enabled,
    else on the API port. `management.enabled` switches the second listener, and it is
    on by default (#35): in a cluster, probes and metrics belong on a port no route
    publishes, and the NetworkPolicy lets only `management.networkPolicyFrom` reach it;
  - a security context: non-root, a read-only root filesystem, all capabilities dropped,
    `RuntimeDefault` seccomp;
  - resource requests;
- a Service with both ports;
- an `HTTPRoute` (Gateway API) by default, or an `Ingress` behind a switch, for the API
  port only. At most one is rendered, never both: two routes to one service would be two
  places to configure hosts and TLS, and nobody runs both controllers for one service.
  Gateway API is the default because it is where Kubernetes routing is heading and it
  separates the route from the gateway an operator owns; `Ingress` stays for clusters
  that have only an ingress controller;
- a `ServiceMonitor` for `/j/metrics`, rendered only when enabled and the Prometheus
  Operator's CRDs exist. It is off by default, because the endpoint needs the
  `telemetry-prometheus` feature, which the scaffold does not turn on;
- a PodDisruptionBudget, an optional HorizontalPodAutoscaler, a NetworkPolicy and a
  ServiceAccount;
- a ConfigMap from `config.yaml`, with Secrets referenced by name (`existingSecret`)
  rather than created by the chart. A chart reads no file outside its directory, so the
  scaffold writes a copy, `files/config.yaml`; the ConfigMap is that copy, then what the
  values set (ports, URLs, certificate paths), then the values' `config:`, each merged
  over the one before. The copy does not follow later edits of `config.yaml`; a symlink
  (a warning on every Helm command, nothing on Windows checkouts) and `--set-file` at
  install time (silently missing when forgotten) were the alternatives;
- `Certificate` resources when cert-manager is used (below).

`values.yaml` maps onto jenny's configuration sections: the database URL from a secret,
the NATS URL, `objects.url` (with `AWS_*` from a secret), the OTLP endpoint. Values for a
feature the project lacks are not written.

### cert-manager integration

The chart integrates with cert-manager. Each
use of a certificate is either:

- **issued by cert-manager**: the chart renders a `cert-manager.io/v1` `Certificate`
  against a configurable `issuerRef` (`name`, `kind`, `group`). Any kind works: an
  `Issuer`, a `ClusterIssuer`, or an external issuer such as smallstep's
  `StepClusterIssuer` (`certmanager.step.sm`), so a cluster that runs `step-ca` issues
  from the same kind of CA the dev PKI uses (ADR-034); or
- **an existing Secret** (`existingSecret`), for certificates managed some other way.

Either way the Secret has the keys `tls.crt`, `tls.key` and `ca.crt`, cert-manager's
layout and the one the dev PKI writes under `.dev/certs/<name>/` (ADR-034), so the paths
in `config.yaml` are the same in dev and in the cluster. The Secret is mounted as a
directory, never with `subPath`, because a `subPath` mount does not see the update when
the Secret changes, and jenny's file watchers (ADR-023, ADR-031) follow the `..data`
symlink swap that a directory mount gets.

The uses are:

- **the NATS client certificate** (ADR-031), for `messaging.nats.tls` `cert`, `key`
  and `ca`, with the service's `service_name` as its common name and DNS name, as the
  dev PKI issues it, so NATS maps it to the same user;
- **the CA bundle Postgres's certificate is checked against**, from `tls.trust` (a
  Secret or a ConfigMap, which trust-manager can write) or else the NATS certificate's
  `ca.crt`, when `tls.postgres.enabled` asks for it (off by default: a NATS certificate
  says nothing about how Postgres is set up). It is handed to sqlx through `PGSSLROOTCERT` and `PGSSLMODE`
  (`verify-full`), which apply where the database URL, a Secret the chart does not
  read, sets no `sslrootcert` or `sslmode` of its own;
- **the server certificate** of `server.tls` and `server.management.tls`, and their
  `client_ca`, now that the server terminates TLS (ADR-023). `client_ca` comes from the
  issuer's `ca.crt` or from a named Secret or ConfigMap, with `client_auth` set per
  listener.

As built (#36), the listeners' certificate is `tls.listeners` (off by default, since a
gateway that sends plain HTTP would then fail): a `<fullname>-tls` Certificate for the
Service's names, `route.hostnames` and `tls.listeners.dnsNames`, mounted at
`/etc/tls/server`, for `server.tls` and, unless `tls.listeners.management.tls: false`,
`server.management.tls`. `tls.listeners.api` and `tls.listeners.management` each set
`clientAuth` and a `clientCa` Secret or ConfigMap (mounted at
`/etc/tls/client-ca-<listener>`), else the Secret's own `ca.crt`. The probes and the
ServiceMonitor switch to HTTPS on a listener that serves it, and the probed listener
cannot have `clientAuth: required`, which would refuse the kubelet: the rendering fails
instead. Public TLS ends at the gateway by default (plain to the pod, or re-encrypted
with a `BackendTLSPolicy` or an ingress annotation); passthrough with a `TLSRoute` is
documented in `templates/route.yaml` and not rendered, as `TLSRoute` is still in the
Gateway API's experimental channel.

cert-manager's `Certificate`s use ECDSA P-256 keys by default, encoded as PKCS#8, with
`rotationPolicy: Always`, so a renewal is a new key too.

Rejected: a chart that creates its own CA with Helm's `genCA`. It is regenerated on every
upgrade unless stored, nothing rotates it, and it duplicates what cert-manager does.

### RustFS for S3

Wherever the scaffold needs an S3 server (the `objects` feature's compose service, the
tests, and a platform chart when it comes), it is RustFS, which the tests already use
(ADR-018). MinIO's community images are gone, and Garage, the other candidate, would be a
second S3 implementation to keep working for no gain in dev.

### Upstream versions are Renovate's job

The scaffold writes a Renovate configuration (`renovate.json`, implemented by #31; it
covers the chart's `values.yaml` from #35 on without a change) covering cargo, the
container images in `Containerfile` and `compose.yaml`, and the image tags in
`values.yaml`. Its built-in managers cover all
of these: `config:recommended` enables the cargo, `dockerfile` (which reads a
`Containerfile` too), `docker-compose` and `helm-values` managers, and Renovate's
`customManagers:dockerfileVersions` preset reads the tool versions the `Containerfile`
pins in `ARG`s behind `# renovate:` comments. Dependabot was considered: it handles
cargo and Dockerfiles, but not image tags in compose files and Helm values, which are
where a generated project's versions go stale. Image tags thus stop being something the templates must keep current by hand.

### Templates that contain templates

The scaffold's renderer fails on any `{{…}}` it does not know (ADR-009), and every Helm
template is full of `{{ .Values… }}`. Chart templates are therefore copied verbatim, and
only `Chart.yaml` and `values.yaml` go through the renderer. A raw block in the renderer
was the alternative; it would grow the renderer ADR-009 keeps deliberately small, for
files that need no project-specific content.

### Tested in a gate of its own

`just test-chart` (implemented by #35) generates projects, runs `helm lint` and
`helm template` over the chart with several value sets, and checks the output against
Kubernetes and CRD schemas with `kubeconform`. The tools run as containers, so the only
thing the gate needs is docker, as for `just test-dev-env` (ADR-034). It is separate
from `just test-cli` so that gate keeps needing nothing but cargo. An install into a
`kind` cluster is out of scope: slow, and it tests the cluster more than the chart.

As built (#35), the gate pins its images (`alpine/helm`, `ghcr.io/yannh/kubeconform`,
`mikefarah/yq`) and validates against a current Kubernetes version with `-strict`. A
container may have no network (the development sandbox's do not), so the gate fetches
the schemas it needs on the host, from pinned commits of the Kubernetes schema set and
of the CRD catalogue, into `target/`, and mounts them; a kind without a schema there
fails rather than being skipped. Next to the schemas it asserts with `yq` what a schema
cannot: no Secret is rendered, the security context, one route of the kind asked for,
the probes' port, the `Certificate`'s `issuerRef`, and the ServiceMonitor only where
its CRD exists.

## Later: a platform chart

Postgres, NATS, S3 and the observability stack do not belong in each service's chart.
Many services share them, they have lifecycles of their own (upgrades, backups,
retention), and upstream projects maintain charts for them. `cargo jenny add platform`
would write an umbrella chart, `deploy/platform/`, whose dependencies are upstream
charts, each switched by `enabled:`:

- CloudNativePG for Postgres (with an AGE image when `graph` is on);
- the NATS chart, with JetStream;
- RustFS for S3;
- Grafana's charts for Loki, Tempo and Alloy;
- kube-prometheus-stack for Prometheus, Grafana and the operator.

The service chart's values would then point at the platform. With existing
infrastructure, nobody installs the platform chart, and the values hold the URLs.

It is deferred, and not part of this series. When it is built, it targets development
and staging clusters, not production: backups, retention and upgrades of stateful
services would make it a product of its own.

Bitnami's charts and images, the usual shortcut, stopped being a dependable free default
in 2025, so the platform chart will not name them.

## Consequences

- `cargo jenny new` produces something deployable to a cluster, not just to a laptop.
- A generated project's image is built from a `Containerfile`; Docker users need
  `-f Containerfile` outside the `justfile`.
- The scaffold's own tests need docker for `just test-chart`, which runs `helm` and
  `kubeconform` as containers.
- Certificate rotation in a cluster is cert-manager's job; jenny's reloading (ADR-023,
  ADR-031) is what makes it work without restarts. The dev PKI (ADR-034) exercises the
  same reload with the same file layout.
- Image tags and upstream versions become something a generated project maintains,
  through Renovate.
- A cluster without cert-manager uses `existingSecret` and rotates certificates itself.

## Not built yet

- Multi-arch images, an SBOM and a CI template for generated projects.
- The platform chart (*Later*).
