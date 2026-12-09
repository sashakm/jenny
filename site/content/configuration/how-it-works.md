+++
title = "How configuration works"
description = "Where a jenny service reads its configuration from, which layer wins, how environment variables name keys, where secrets go, and what stops the service at startup."
weight = 10
+++

A jenny service has one configuration tree. The runtime (`JennyServer`) reads the
sections it owns, and passes everything under `applications` through to your code
untouched.

## Where it is loaded from

Three layers, each overriding the one before:

1. **A YAML file.** `--config-path <file>` names it (`-c`). Without the flag, the runtime
   reads `config.yaml` in the working directory if there is one, and carries on with
   defaults if there is none. A file named with `--config-path` that is missing stops the
   service.
2. **Environment variables** that start with `JENNY__` (`--env-prefix` picks another
   prefix).
3. **Command-line flags**: `--address` (`-a`) replaces `server.address`, and `--debug`
   (`-d`) sets `telemetry.logs.stdout.level` to `debug`.

That is the deployment order: a file for defaults you commit, the environment for what
differs per environment, flags for what differs per run. `RUST_LOG`, when it is set,
replaces `telemetry.logs.stdout.level` too, and nothing else.

The file is read once, at startup. A changed configuration needs a restart; on
Kubernetes the generated chart rolls the pods when its ConfigMap changes. What *is*
reloaded while the service runs are the files some keys name: TLS certificates and CRLs,
NATS credentials, Cedar policies and API-key stores. Each key says so in the
[reference](@/configuration/reference/_index.md).

## Environment variables

A variable names a key by its path, with `__` between the steps and after the prefix:

| Variable | Key |
|---|---|
| `JENNY__SERVICE_NAME=notes` | `service_name` |
| `JENNY__SERVER__ADDRESS=[::]:9000` | `server.address` |
| `JENNY__SERVER__ENDPOINTS__PUBLIC_STATUS__ENABLED=true` | `server.endpoints.public_status.enabled` |
| `JENNY__PERSISTENCE__POSTGRES__URL=postgres://…` | `persistence.postgres.url` |
| `JENNY__MESSAGING__NATS__AUTH__PASSWORD=…` | `messaging.nats.auth.password` |
| `JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET=…` | `security.identity.introspection.client_secret` |

A single `_` is part of a key's name (`SERVICE_NAME`, `PUBLIC_STATUS`), which is why the
separator is doubled. The variable's name is lowercased into the key, and its value is
converted to the type the key has, so `true` and `8000` work where a boolean or a number
is expected. A section name with a dash (`applications.my-notes`) cannot be a shell variable's name;
set such a variable with `env 'JENNY__APPLICATIONS__MY-NOTES__GREETING=hi' …`, or in a
container's environment, which allows it. A variable sets one value: lists (`trusted_proxies`, `backoff`, `files`) and
maps of your own belong in the file. A variable may also add a key the file does not
have, a whole section's worth one key at a time: `JENNY__SERVER__MANAGEMENT__ADDRESS`
alone turns the management listener on.

## Your own settings: `applications.<name>`

The runtime never looks inside `applications`. Give your service a section of its own
and read it into a type of yours, when you wire the service:

```yaml
applications:
  notes:
    greeting: hello
    authentication:                 # an OidcConfig, as the scaffold reads it
      issuer: [https://idp.example.com/realms/notes]
      jwks_url: https://idp.example.com/realms/notes/protocol/openid-connect/certs
      valid_audience: [notes]
```

```rust
#[derive(serde::Deserialize, Default)]
struct Config {
    greeting: String,
}
let config: Config = server.context().app_section("notes").unwrap_or_default();
let oidc: OidcConfig = server.context().app_section("notes.authentication")?;
```

`app_section("notes")` reads `applications.notes`, with the same layering:
`JENNY__APPLICATIONS__NOTES__GREETING` overrides the file. Your section is checked only by
your type, so give it `#[serde(deny_unknown_fields)]` if a typo there should stop the
service. A project made by `cargo jenny new --idp …` reads its token settings this way; the
[security reference](@/configuration/reference/security.md#your-authenticator) lists
their keys.

## Secrets

Keep secrets out of the file you commit. Each secret in jenny's configuration can be
supplied one of two ways:

- **As a file the key names**, mounted from a secret store: TLS keys
  (`server.tls.key`), NATS credentials (`messaging.nats.auth.creds`), signing keys
  (`security.signed_keys.keys[].path`), the introspection client's secret
  (`security.identity.introspection.client_secret_path`). Files are read at startup, and
  TLS and NATS files again whenever they change, so a rotated secret needs no restart.
- **As an environment variable**, for values that are secrets themselves: the database
  URL with its password (`JENNY__PERSISTENCE__POSTGRES__URL`), a NATS password, token or
  NKey seed, the metrics scrape password, object-store keys (the standard `AWS_*`
  variables, or `JENNY__OBJECTS__OPTIONS__…`).

The types that hold these values print them as `<redacted>` (or leave them out) in
their `Debug` output: passwords, tokens, seeds, database URLs, the introspection secret
and object-store options, so a configuration dumped into a log does not leak them.

## Features decide which sections exist

A section belongs to the cargo feature of `jenny` that brings its code: `persistence`,
`objects` and `security` are only read with the feature of the same name,
`messaging.nats`, `messaging.inbound` and `server.streams` with `messaging`,
`server.grpc` and the gRPC endpoint groups with `grpc`, the `jwks`, `keys`, `profile`
and `scopes` endpoint groups with `security`. With the feature off, such a key
is not read at all: it is ignored like an unknown key, not refused. Other keys are read
whatever the features but do nothing without theirs: `messaging.buffer_size` without
the event bus (`messaging`), `telemetry.otlp` without `telemetry-otlp`, the `metrics`
endpoint group without `telemetry-prometheus`. The reference says what each key needs.

## What is checked at startup

A configuration the runtime cannot honour stops the service before it serves, with an
error naming the key. What it checks:

- **Types.** A value of the wrong type (`body_limit: lots`, an unknown `format`) fails,
  naming the key.
- **Unknown keys, where a section refuses them.** These sections stop the service on a
  key they do not know: `server.tls` and `server.management.tls`, `server.grpc`,
  `server.streams`, `server.forwarded_client_cert`, and under `security`:
  `certificates`, `signed_keys` (and its `keys` and `revocation`), `policies`, `scopes`,
  `identity` (and its attributes, sources, `profiles`, `userinfo` and `introspection`).
  Everywhere else an unknown key is **ignored**, so a misspelt `sever:` or
  `shutdown_delay_second:` silently keeps the default. Compare against the
  [reference](@/configuration/reference/_index.md) when a setting seems not to apply.
- **Values.** For example: `service_name` empty; a log filter that does not parse, or a
  sampling ratio outside `0.0..=1.0`; `server.streams` limits of 0 or a heartbeat
  outside 1 to 3600 seconds; `tasks.lease.ttl: 0`; `messaging.inbound` with
  `max_in_flight: 0`, `ack_wait` under 2 or an empty `backoff`; more than one kind of
  `messaging.nats.auth`; a `client_auth` without `client_ca`; `trusted_proxies` empty
  while forwarded certificates are enabled; `max_staleness` not longer than
  `refresh_interval`.
- **Combinations.** An endpoint group on `listener: management` without
  `server.management`, or on `grpc` without `server.grpc.address`; Swagger UI on another
  listener than the OpenAPI document; two groups at the same path; `streams.source:
  nats` without `messaging.nats.url`, or on a NATS that does not require
  authentication; a store (`tasks.lease`, `security.scopes`, revocation) on
  `postgres` or `nats` without that connection or feature; `inbound.principal:
  envelope` over an anonymous NATS connection; `security.identity.introspection`
  without `valid_audience` or `valid_authorizing_parties` (unless
  `skip_audience_validation: true`).
- **Files and backends.** TLS certificates and keys, CAs, signing keys,
  `user_issuers`, Cedar policies and the introspection secret are read and checked;
  the database is migrated, and every configured backend must be reachable before
  readiness reports the service ready.
