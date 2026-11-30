# ADR-034: A Container-Based Dev Environment

**Status:** Accepted — dev mode, `cargo jenny dev`, the dev container and `just test-dev-env` are implemented (#32), the dev PKI too (#33), the dev identity providers Keycloak, Zitadel and Dex too (#34), and TLS on the service's own listeners (#36)
**Date:** 2026-11-29

## Context

A generated project develops on the host today (ADR-009). `compose.yaml` holds
"development dependencies only": Postgres, AGE, NATS, RustFS, an OpenTelemetry collector.
The service itself runs from `just run`, or `just run-postgres` / `just run-objects` with
the environment pointing at those containers. That keeps a code change from meaning an
image rebuild, but it has costs:

- The service runs on a toolchain, OS and set of system libraries that are not the
  image's (ADR-027), so "works on my machine" is still a category.
- Every dependency is reached through `localhost` and published ports, unlike in a
  cluster, where they are other hosts on a network.
- Nothing in development uses TLS. ADR-031 kept the scaffold's NATS plain because
  generating and trusting a CA was more than a first `just up` should ask for. So the
  certificate handling jenny does have (NATS mTLS with rotation, ADR-031; TLS listeners
  with reloading, ADR-023) is exercised only by jenny's own tests, never by a project.
- A service with `security` needs an identity provider to get a token from, and the
  scaffold offers none.

Frameworks in other ecosystems have moved to container-based development: Quarkus dev
mode with Dev Services, Spring Boot's Docker Compose support, the Dev Containers spec that
VS Code and JetBrains read. This ADR decides how much of that jenny takes, and how it fits
ADR-009's rule that the CLI only emits text.

The image and the chart, including cert-manager, are ADR-027. This ADR is the developer
loop, the dev PKI and the dev identity providers.

## Decision

### Dev mode: the service runs in compose, under a profile

`compose.yaml` gains an `app` service under the `app` profile (implemented by #32). It:

- builds the `Containerfile`'s `dev` stage (ADR-027), the image's own toolchain;
- bind-mounts the project at `/src`, and keeps `target/` and the cargo registry in named
  volumes, so a build survives `down`/`up` and the host's `target/` is not shared with a
  container of another OS;
- reruns `cargo run` through `watchexec` when a source changes, stopping the old process
  with SIGTERM so that jenny's graceful shutdown (ADR-007) runs, as it would in a
  rollout;
- depends on each enabled dependency with `condition: service_healthy`, and reaches them
  by their compose names.

Without the profile, `docker compose up` still starts only the dependencies, so host
`cargo run` and `just run-*` keep working against published ports. Plain `cargo run`
with no dependencies, everything in memory, stays supported: it is the fastest loop and
the one the scaffold's own tests use.

### The files are the truth; `cargo jenny dev` is a thin wrapper

`cargo jenny dev` (implemented by #32):

- finds the engine: `docker compose`, then `podman compose`; `--engine` overrides;
- runs `compose --profile app up --build`, follows the app's logs, and stops the
  containers on Ctrl-C;
- with `--down`, removes the containers and their volumes.

It never generates or edits compose content at run time. Everything it starts is in the
project's `compose.yaml`, which the scaffold wrote once and the project owns. So ADR-009's
"the CLI emits text" holds for every generated file, and `cargo-jenny` still depends on
no framework crate. Running `docker compose --profile app up` by hand does exactly the
same thing.

Rejected: real "Dev Services", which would start containers from the project's
features with no compose file, as Quarkus does. What runs would not be reviewable in the
project, it would be a second source of truth next to `compose.yaml`, and the CLI would
have to read the project's features and configuration, coupling it to the framework.

### Dev Containers

`.devcontainer/devcontainer.json` (implemented by #32) points at `compose.yaml` and reuses
its `app` service, so VS Code and JetBrains open the project inside the same container
`cargo jenny dev` runs. There is one definition of the dev container, not two.

The spec has no setting for compose profiles, and none is needed: the tools read the
file with every profile (`--profile '*'`) and start `runServices` and `service` by name,
and compose starts a profiled service it is asked for by name. So `runServices` lists the
dependencies and `app`, and nothing sets `COMPOSE_PROFILES`.

### The dev PKI: `step-ca` in compose

Throwaway CAs and certificates come from smallstep's `step-ca` (implemented by #33),
replacing openssl scripts in the scaffold:

- A self-initialising `step-ca` service in compose.
- One-shot issue jobs write `tls.crt`, `tls.key` and `ca.crt` per consumer into a
  git-ignored `.dev/certs/<name>/` bind mount. That is cert-manager's Secret layout
  (ADR-027), so `config.yaml` paths look the same in dev and in a cluster, and host-run
  processes (`just run-*`) can use the same files.
- **Dependencies' server certificates** (NATS, Postgres) are re-issued on every `up`.
  Neither server reloads certificate files on its own, and signalling them from a
  sidecar would need the engine's socket in a container, which was rejected.
- **The app's certificates** are short-lived (1 hour) and renewed by a
  `step ca renew --daemon` sidecar under the `app` profile. jenny reloads them, the NATS
  client certificate (ADR-031) and its listeners' certificates (ADR-023), so rotation is exercised in every development session rather
  than first in production.
- TLS is on by default: the service's listeners serve HTTPS, NATS with mTLS, Postgres
  with `sslmode=verify-full`. `cargo jenny new --no-dev-tls` turns it off for a project.
  Object storage (RustFS) and the identity providers stay plain HTTP in dev.

As built (#33), with `messaging` or `persistence`: a root-run `pki-init` job creates
`.dev/` (the engine would create a missing bind-mount directory as root) with the CA's
provisioner password, `.dev/step-ca/password`, and hands it to the developer's `UID`/`GID`.
`step-ca` (`https://step-ca:9443`, published on `127.0.0.1:9443`, since RustFS has 9000)
initialises from `DOCKER_STEPCA_INIT_*` with a JWK provisioner `dev`; its auto-init cannot
set claims, so a `jq` step in its command raises the provisioner's maximum to 30 days
before the CA starts. `certs` (`deploy/dev/certs.sh`) writes `nats/`, `postgres/` and
`app/` under `.dev/certs/`. It leaves a still-valid app certificate alone and renews a
due or expired one with the same key (the provisioner allows renewal after expiry), and
only issues a new key when there is none, it does not match, or another CA issued it; so
the key a running `certs-renew` holds is the one on disk. NATS (`deploy/dev/nats.conf`) maps the
certificate's SAN, the service's name, to the one user, with publish rights to its own
events, JetStream, key-value buckets and inboxes, and, deliberately for dev, subscribe
rights to everything (any service's events). Postgres (`deploy/dev/postgres-tls.sh`)
copies its key to a private directory first, because Postgres refuses a key it does not
own, and accepts only `hostssl` from other hosts. The service's paths are relative
(`.dev/certs/app/…`), so they hold in `/src` and on the host alike.

As built (#36), the dev PKI comes with every project, since the service's own listeners
always have a use for it. `certs` also keeps `server/` (SANs `app`, `localhost`,
`127.0.0.1`, 1 hour) and `developer/` (a 30-day client certificate for the developer)
the way it keeps `app/`, and `certs-renew` runs one renewal daemon for `app/` and one
for `server/`, exiting, to be restarted, when either stops. compose's `app` sets
`server.tls` and a management listener on 8081 (`server.management.tls` with the dev
CA as `client_ca` and `client_auth: required`) through the environment, so `config.yaml`
is untouched and `just run` on the host stays plain HTTP on one port. `just ready` asks
the management port for readiness with the developer's certificate. `just test-dev-env`
checks that HTTPS verifies against the dev CA, that plain HTTP and a caller without a
certificate are refused, and that a force-renewed server certificate is served without
the container or the process restarting and without a failed request meanwhile.

The production counterpart is cert-manager (ADR-027), optionally with smallstep's
step-issuer, so the same kind of CA can issue in a cluster.

Rejected: a one-shot `step` CLI that creates a CA and certificates with no CA running
(nothing could renew, so nothing rotates), and openssl scripts (more code to keep correct
than a CA that already does this). jenny's own test certificates
(`scripts/nats-test-certs.sh`, openssl) are unchanged: unit tests run that script, and
they must not need docker.

### Dev identity providers

`cargo jenny new --idp keycloak|janssen|zitadel|dex` and `cargo jenny add idp <name>`
(implemented by #34 for Keycloak, Zitadel and Dex; see "As built" below) add one identity provider to compose, one per project. Each is
pre-seeded with a client and test users, so a token can be fetched on the first `up`.
`--idp` implies `security`.

`config.yaml` uses jenny's separate `issuer` and `jwks_url` (`OidcConfig`): the issuer is
the browser-facing `http://localhost:<port>/…` that tokens name, and the JWKS is fetched
from the provider's in-network address. Without that split, either the tokens or the key
fetch would name a host that does not resolve where it is used.

Keycloak, Janssen, Zitadel and Dex cover the common self-hosted choices, from a full
identity server to a small federating one. Authentik and Ory Hydra are possible later
additions.

As built (#34), for Keycloak, Zitadel and Dex. Each is a compose service (Zitadel with a
Postgres of its own and two one-shot jobs), with pinned images, a healthcheck, and its
port published on `127.0.0.1`: Keycloak on 8180, Zitadel on 8280, Dex on 5556, the
ports its issuer names. `new --idp` renders the services into `compose.yaml` and `add
idp` appends the same text under `services:` (ADR-009). The seed files are under
`deploy/dev/<idp>/`. Every provider has the clients of the service (`<project>`), of a
browser frontend (`<project>-web`, authorization code with PKCE) and of another service
(`other-service`, whose tokens the service refuses), and the users `alice` and `bob`
(Zitadel has projects of those names instead, each with an API and a browser
application); the dev container's `runServices` gains the provider (for Zitadel,
`zitadel-setup`);
Keycloak's realm also gives each a realm role, in a `roles` claim. `config.yaml`'s
`applications.<project>.authentication` is the provider's `OidcConfig`, with
`valid_audience: [<project>]` (Keycloak's clients add that audience with a mapper, and
its tokens are also checked for `azp`); the run recipes of the `justfile` point a
service on the host at the localhost key set, through
`JENNY__APPLICATIONS__<PROJECT>__AUTHENTICATION__JWKS_URL`. With a provider, `build`
reads that section and hands an authenticator to `build_with`, which puts jenny-rest's
`Authentication::required` over the starter resource's routes; the generated tests call
`build_with` with an API-key authenticator, and check that `build` answers 401 without a
token, so `cargo test` needs no provider. `just token [user] [password] [client]`
prints an access token.

Two providers needed more than configuration. Zitadel picks its instance by the host
it is asked under, so the service's key fetch from `http://zitadel:8080` needs
`zitadel` as an instance domain, which only a system API user may add: `zitadel-init`
makes that user's key and the configuration that declares it, and `zitadel-setup` signs
its own token with it for that one call, then seeds the projects, the applications and
the users, with ids it chooses, as the instance's admin machine user (whose token
Zitadel writes to `.dev/zitadel/admin.pat`), so `config.yaml` can name the project in the audience. Zitadel has no password
grant, so `just token` runs `deploy/dev/zitadel/token.sh`, which signs in through the
session API as a login UI would. And Zitadel's issuer is a bare origin
(`http://localhost:8280`), which jenny-security now matches with or without the slash
a parsed URL gains.

Janssen is not built: its monolith image installs itself on its first start, downloading
the installer and Janssen's packages from the internet, so its setup cannot run headless
and offline, and a failed download still reports the setup complete.

### Engines

Docker Compose is the tested engine: `just test-dev-env` (implemented by #32) runs on it. Podman
(`podman compose`) is best-effort: the files avoid Docker-only features, but no gate
runs it.

## Consequences

- A project develops in the image's own toolchain, against dependencies reached as in a
  cluster, over TLS, with certificates that rotate.
- ADR-009's dev loop changes: `compose.yaml` no longer holds dependencies only, and the
  service no longer runs only from `just run`. Its rule that the CLI emits text holds.
- ADR-031's "the scaffold's development NATS stays plain" is reversed: TLS is the default,
  and `--no-dev-tls` the opt-out.
- The scaffold's test gates need docker for the dev environment (`just test-dev-env`,
  #32–#34, #36) and for charts (`just test-chart`, ADR-027).
- Image tags in `compose.yaml` and the `Containerfile` become something Renovate
  maintains (ADR-027).
- jenny's own test certificates stay openssl, so its unit tests need no docker.
- A first `cargo jenny dev` builds the dev image and the project inside it, which is
  slower than a first host `cargo run`; later runs reuse the named volumes.

## Not built yet

- Janssen as a dev identity provider (see above), and Authentik and Ory Hydra.
- A Podman gate.
