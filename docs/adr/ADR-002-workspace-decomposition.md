# ADR-002: Workspace Decomposition and Feature Gating

**Status:** Accepted
**Date:** 2026-08-24

## Context

ADR-001 says a jenny *service* is one crate. The *framework* is a different question: it
ships a domain core, several transport adapters, persistence helpers, security
mechanisms and a runtime. A service that exposes REST and nothing else should not
compile sqlx, `async-nats` and `jsonwebtoken` to get there.

So the framework is a workspace, and the split is drawn along the rings from ADR-001
rather than along topics.

## Decision

### The crates

| Crate | Ring | Contains |
|---|---|---|
| `jenny-core` | domain + ports | the credential lifting both driving adapters call (`credentials`) and the listing parser (`Criteria::from_query`, ADR-021), `Aggregate`, `DomainError`, `DomainEvent`, `Changes`, `Validate`, `Principal`, `CredentialDescriptor`, `Credentials` (with `ClientCertificate`), `Urn`, `Label`, `Criteria`; `Store`/`StoreExt`, `Events` with `Headers`/`Enrich` (`Caller`, `Source`), `Context` and its inbound extensions, `PrincipalKind`, `EventPublisher`, `Authenticator`, `Authorizer`, `Lease`/`HeldLease`/`TaskLease`, `Profile` and `Profiles` with `StoreProfiles` over any store, `Scope`, `Membership` and `Scopes` with `StoreScopes` over any two stores, the `ScopeAdmin` use cases (merging too, with `ScopePolicies`), `PolicyLink` and `PolicyLinks` with `StorePolicyLinks` over any store, `DelegableTemplates`, the `Delegation` use cases; `Memory`, `Queryable`, `Blobs`, `MemoryBlobs`, `MemoryLease`; the `EventFeed` port with `MemoryFeed`, and the stream pieces every streaming adapter shares (`streams`, ADR-022); tasks; `service!()` |
| `jenny-rest` | driving adapter | axum/tower: `RestAdapter` (plain or JSON Patch mode), `Routes` (with `streams`, `Routes::events` and `Routes::changes`, a live resource: Server-Sent Events; with `websocket`, `Routes::socket`: WebSocket), `Body` (JSON, and binary protobuf with `protobuf`; bound `Wire`), `Problem`, `Ctx`, `Versioned`/`IfMatch`, auth and CORS layers |
| `jenny-grpc` | driving adapter | tonic's server side and codec over the DTOs, no generated code: `GrpcRoutes` (with `streams`, `GrpcRoutes::events` and `GrpcRoutes::live`, ADR-022), `GrpcAdapter`, `GrpcRouter`, `GrpcError`, health and reflection (ADR-021) |
| `jenny-messaging` | both | `EventBus` and `StreamHub` (driven), `MessagingAdapter`, the `inbound` dispatch core and `consumer::JetStreamConsumer` (driving), NATS gateway, `NatsKv` store, `NatsLease` |
| `jenny-persistence` | driven adapter | Postgres: the pool, `PgDocuments` and `PgTable` stores, `PgLease`, the outbox and its relay, criteria to SQL, Apache AGE graphs (feature `graph`) |
| `jenny-objects` | driven adapter | `ObjectBlobs`: the `Blobs` port over `object_store` (S3 and compatibles, files, memory) |
| `jenny-security` | driven adapter | JWT/JWKS, hashed and signed API-key and client-certificate authentication, the revocation list of signed keys over a `Store`, the key-algorithm policy (ADR-023), Cedar authorization with a credential's scopes enforced (policies from a `PolicySource` such as `PolicyFiles`, swapped atomically on reload), the identity attribute schema (`IdentitySchema`, `IdentityAuthenticator`, generated Cedar `User` and `Certificate` types, ADR-024), stored profiles (`CachedProfiles`, the `UserProfiles` use cases), stored scopes as entity parents (`CedarAuthorizer::with_scopes`, `ScopesCheck`, ADR-025; `@delegable` templates linked within a scope, `with_policy_links`, `link_ids`), `userinfo` (`Userinfo`) and token introspection of opaque tokens (`Introspection`) over `remote` |
| `jenny-server` | composition root | runtime, the service identity, configuration, telemetry, the framework's endpoint groups (`server.endpoints`) on the API or a management listener (`server.management`), TLS and client certificates on either (`server.tls`, `server.management.tls`), client certificates forwarded by trusted proxies (`server.forwarded_client_cert`), hosting; the stream hub (`feed()`, `server.streams`) and, with `streams`, the streams' runtime and `stream_resource_kinds`; bus handlers, JetStream consumers, system principals for tasks and handlers, task leases (`tasks.lease`, `lease()`); with `security`, signing keys (`security.signed_keys`), their JWKS, the mint and revoke endpoints, `with_authenticator`, `keys mint` and `keys revoke`, and the revocation list's store, in memory or built from `persistence` or `messaging`, and handed to `jenny-security` as a `Store`; `security.identity.attributes` (`identity_schema`, `identity_authenticator`), `security.identity.userinfo` and `security.identity.introspection` (`introspection()`), stored profiles (`with_profiles`, `user_profiles`) and the `profile` endpoint group, Cedar policies from `security.policies` (`policies()`), reloaded until shutdown, and stored scopes (`with_scopes` or `security.scopes`, `scope_admin`) and policy links (`with_policy_links`, `policy_delegation`) with the `scopes` endpoint group |
| `jenny-macros` | — | `#[derive(Dto)]` (with `protobuf`, a protobuf message too, ADR-021), `#[derive(QueryFormat)]`, `#[derive(Aggregate)]`, `#[derive(DomainEvent)]`, `#[use_cases]` |
| `cargo-jenny` | — | `cargo jenny` — scaffolding (ADR-009) |
| `jenny` | — | facade of feature-gated re-exports |

### The dependency graph

```
jenny (facade)
├── jenny-core                      (always)
├── jenny-macros                    (always; proc-macro only)
├── jenny-rest        → jenny-core
├── jenny-grpc        → jenny-core (with `protobuf`)
├── jenny-messaging   → jenny-core
├── jenny-persistence → jenny-core, jenny-macros
├── jenny-objects     → jenny-core
├── jenny-security    → jenny-core
└── jenny-server      → jenny-core, jenny-rest
                       → jenny-messaging   (feature `messaging`)
                       → jenny-persistence (feature `persistence`)
                       → jenny-objects     (feature `objects`)
                       → jenny-security    (feature `security`)
                       → jenny-grpc        (feature `grpc`)

cargo-jenny                         (standalone binary; depends on none of the above)
```

Every arrow points at `jenny-core` or at `jenny-server`. Two properties fall out of
that, and both are load-bearing:

- **No adapter depends on another adapter.** `jenny-rest` does not depend on
  `jenny-persistence` or `jenny-security`. It converts `DomainError` into HTTP
  statuses; `jenny-persistence` converts its own failures into `DomainError`. The two
  meet in the core and never see each other. An inbound adapter that knew about an
  outbound one would be an arrow pointing outward.
- **Only `jenny-server` depends on more than the core.** It is the composition root, and
  ADR-001 grants it exactly that privilege.

`jenny-core` keeps a deliberately small dependency set — `tokio`, `tokio-util`,
`futures`, `async-trait`, `serde`, `serde_json`, `json-patch`, `uuid`, `chrono`,
`thiserror`, `anyhow`, `tracing`, `cron` and `bytes`; `form_urlencoded`, `base64`,
`ipnet` and `percent-encoding` for the listing parser and the credential lifting, which
are protocol-neutral parsing (ADR-021); plus `prost` and `prost-types`
behind its `protobuf` feature (ADR-021). No web framework, no
database driver, no broker client, and no exporter: telemetry setup (the OTel SDK,
`tracing-subscriber`, the backends) lives in `jenny-server`, the only crate that starts it.

### Features

```toml
default = []
rest         = ["dep:jenny-rest"]
server       = ["dep:jenny-server", "rest"]     # the runtime hosts REST adapters
messaging    = ["dep:jenny-messaging", "jenny-server?/messaging"]
persistence  = ["dep:jenny-persistence", "jenny-server?/persistence"]
graph        = ["persistence", "jenny-persistence/graph"]
objects      = ["dep:jenny-objects", "jenny-server?/objects"]
security     = ["dep:jenny-security", "jenny-server?/security"]
openapi      = ["jenny-macros/openapi", "jenny-rest?/openapi", "jenny-server?/openapi"]
protobuf     = ["jenny-macros/protobuf", "jenny-core/protobuf", "jenny-rest?/protobuf"]   # ADR-021
grpc         = ["dep:jenny-grpc", "protobuf", "server", "jenny-server/grpc"]   # ADR-021
swagger-ui   = ["openapi", "jenny-server?/swagger-ui"]
telemetry-otlp / telemetry-prometheus   # each implies `server` (telemetry-loki went with ADR-026)
full         = ["rest", "server", "messaging", "persistence", "graph", "objects", "security", "openapi", "protobuf", "grpc"]
```

Nothing is on by default. Compile time and binary size stay proportional to what a
service actually uses. `openapi` is opt-in because `utoipa` is a real dependency;
`swagger-ui` is separate again because its vendored assets cost roughly two megabytes of
binary, which is a different order of decision.

### Every combination is compiled, not just `--all-features`

`just features` builds each feature set on its own. This is not ceremony: `--all-features`
cannot catch a `#[cfg]` that only holds when two features are enabled together, and the
telemetry backends were broken in exactly that way — with only `telemetry-otlp` on, the
subscriber composition was gated on `all(otlp, loki)`, so the OTLP layers were built and
then dropped. It compiled and tested green under `--all-features` while exporting
nothing for anyone who enabled one backend. Two neighbouring bugs (`telemetry-loki`
alone, and `telemetry-prometheus` alone) did not even compile.

### The facade mirrors the rings

`jenny` re-exports `domain`, `port` and `task` as modules, plus the
everyday items flat so ordinary code reads `use jenny::{Context, DomainError};`.
Adapters appear as `jenny::rest`, `jenny::messaging`, … behind their features.

Both paths exist on purpose: `jenny::domain::DomainError` when the ring matters to the
reader, `jenny::DomainError` when it does not.

`jenny-rest` additionally re-exports `axum` and `tower_http`, so a service that wants
`axum::extract::Path` or a `tower_http` layer does not have to add and version-match
those crates itself.

### Every crate is published, on one version

crates.io only accepts dependencies it can resolve, so the facade can ship only if the
crates behind it do. All of them are published, and all on the same version:
`[workspace.package] version` is the one number, and release-plz bumps it as a single
`version_group`. Services depend on `jenny` alone; the other crates are on crates.io
because the facade needs them there, not as separate entry points, and their API is
whatever the facade re-exports. One version also means `cargo-jenny` can scaffold
against its own version number and be right.

## Consequences

- A REST-only service depends on `jenny` with `features = ["server"]` and never
  compiles a database driver.
- The rule "no adapter depends on another adapter" is a reviewable property of the
  manifests, not just of the source.
- `jenny-macros` stays internal; `#[derive(Dto)]` reaches users through the facade and
  `#[derive(QueryFormat)]` through `jenny-persistence`.
- `cargo-jenny` depends on none of the framework crates. It emits text, and coupling the
  generator to the thing it generates would mean a breaking change in the framework
  breaks the tool that is supposed to help you adopt it.
- Adding a transport means adding a crate that depends on `jenny-core` and a feature on
  the facade. Nothing existing changes.
