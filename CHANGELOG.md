# Changelog

All notable changes to this project will be documented in this file.

## [0.3.2](https://github.com/sashakm/jenny/compare/v0.3.1...v0.3.2) - 2026-12-23

### 🧪 Testing

- *(fuzz)* Read `since` from the URI the resumption target sends ([#262](https://github.com/sashakm/jenny/pull/262))

### ⚙️ Miscellaneous Tasks

- Update Cargo.lock dependencies
- Update Cargo.toml dependencies

## [0.3.1](https://github.com/sashakm/jenny/compare/v0.3.0...v0.3.1) - 2026-12-17

### ⚙️ Miscellaneous Tasks

- Update Cargo.lock dependencies
- *(deny)* Check the dependency tree with cargo-deny ([#258](https://github.com/sashakm/jenny/pull/258))

## [0.3.0](https://github.com/sashakm/jenny/compare/v0.2.0...v0.3.0) - 2026-12-14

### 🚀 Features

- *(persistence)* Declare graph labels, so concurrent first writes to a new AGE graph do not fail ([#248](https://github.com/sashakm/jenny/pull/248))

### 🐛 Bug Fixes

- *(messaging)* List a NatsKv bucket in one pass with a consumer it deletes ([#231](https://github.com/sashakm/jenny/pull/231))
- *(messaging)* A bus-backed StreamHub delivers one event name's events in publish order ([#246](https://github.com/sashakm/jenny/pull/246))
- *(rest)* Apply a JSON Patch to its copy without json-patch's rollback ([#251](https://github.com/sashakm/jenny/pull/251))
- *(rest)* Read JSON once Body has classified the Content-Type ([#253](https://github.com/sashakm/jenny/pull/253))
- *(rest)* Refuse a derived PATCH that removes an ignored field or reshapes the root ([#255](https://github.com/sashakm/jenny/pull/255))
- *(objects)* A blob with a content type can be stored in a file:// directory ([#247](https://github.com/sashakm/jenny/pull/247))

### ⚡ Performance

- *(server)* Set TCP_NODELAY on accepted connections ([#235](https://github.com/sashakm/jenny/pull/235))
- *(rest)* Write a WebSocket's ready feed events, then flush once ([#239](https://github.com/sashakm/jenny/pull/239))
- *(rest)* Keep a 4 KiB WebSocket read buffer, so an idle poll no longer zero-fills 128 KiB per event ([#249](https://github.com/sashakm/jenny/pull/249))
- *(core)* [**breaking**] List Memory over shared documents, under a read lock ([#232](https://github.com/sashakm/jenny/pull/232))
- *(messaging)* Single-key contention measured, 409 kept for unconditional changes, NatsKv saves without a second read ([#241](https://github.com/sashakm/jenny/pull/241))

### 🧪 Testing

- *(cli)* Compare only dependency tables in the template-majors check ([#225](https://github.com/sashakm/jenny/pull/225))
- Property-based fuzzing of authentication and authorization invariants ([#256](https://github.com/sashakm/jenny/pull/256))
- Property-based fuzzing of the request-path parsers, and the harness (security testing 1/3) ([#254](https://github.com/sashakm/jenny/pull/254))
- Coverage-guided cargo-fuzz targets, run nightly in CI (security testing 3/3) ([#257](https://github.com/sashakm/jenny/pull/257))

## [0.2.0](https://github.com/sashakm/jenny/compare/v0.1.0...v0.2.0) - 2026-12-09

### 🚀 Features

- *(core)* [**breaking**] A 422 DomainError, and query/path rejections as problem JSON ([#220](https://github.com/sashakm/jenny/pull/220))

### 🐛 Bug Fixes

- *(security)* [**breaking**] Hold introspected tokens to an audience, as JWTs are ([#221](https://github.com/sashakm/jenny/pull/221))

### 📚 Documentation

- Roadmap for milestones 2 and 3, crate READMEs, a release badge and traversable facade docs ([#169](https://github.com/sashakm/jenny/pull/169))
- Remove completed entries from the readme's roadmap ([#212](https://github.com/sashakm/jenny/pull/212))
- *(adr)* ADR-035, QUIC, HTTP/3 and WebTransport (proposed) ([#214](https://github.com/sashakm/jenny/pull/214))

## [0.1.0](https://github.com/sashakm/jenny/releases/tag/v0.1.0) - 2026-12-08

### 🚀 Features

- Agent files and cli
- [**breaking**] Replace RBAC with Cedar and fix the review findings
- [**breaking**] Versioned stores, serde aggregates and observed use cases
- [**breaking**] JSON Patch mode and conditional requests
- [**breaking**] Postgres document store and a runtime-managed pool
- Postgres table store over a table of your own
- [**breaking**] Raise events with the write, and a Postgres outbox
- NATS JetStream key-value store
- Object storage behind a Blobs port, over S3 and compatibles
- Apache AGE graphs in the same Postgres, behind a `graph` feature
- *(messaging)* [**breaking**] Authenticate to NATS with mTLS, .creds, NKeys, passwords and tokens
- *(server)* [**breaking**] Take the service identity from jenny::service!() and top-level config
- *(core)* Add PrincipalKind and system principals
- *(server)* [**breaking**] Return enriched Events from JennyServer::events()
- *(server)* [**breaking**] A dedicated management listener and per-group framework endpoints (ADR-020) ([#37](https://github.com/sashakm/jenny/pull/37))
- *(core)* Leases, so a scheduled task runs once per slot across replicas ([#48](https://github.com/sashakm/jenny/pull/48))
- Jenny::metrics and framework instrumentation (ADR-026, 1/3) ([#49](https://github.com/sashakm/jenny/pull/49))
- W3C trace context across REST, the outbox and consumers (ADR-026, 2/3) ([#55](https://github.com/sashakm/jenny/pull/55))
- *(server)* [**breaking**] Log modes per sink, OTLP over HTTP, sampling; telemetry-loki removed (ADR-026, 3/3) ([#60](https://github.com/sashakm/jenny/pull/60))
- *(security)* [**breaking**] A key-algorithm policy for JWKS and tokens (ADR-023, 1/5) ([#65](https://github.com/sashakm/jenny/pull/65))
- *(security)* [**breaking**] Signed API keys, minted by an endpoint and a keys mint subcommand (ADR-023, 2/5) ([#66](https://github.com/sashakm/jenny/pull/66))
- *(security)* [**breaking**] Signed-key revocation by jti, backed by a store (ADR-023, 3/5) ([#67](https://github.com/sashakm/jenny/pull/67))
- *(server)* [**breaking**] Terminate TLS and authenticate client certificates (ADR-023, 4/5) ([#68](https://github.com/sashakm/jenny/pull/68))
- *(rest)* [**breaking**] Accept forwarded client certificates from trusted proxies (ADR-023, 5/5) ([#70](https://github.com/sashakm/jenny/pull/70))
- *(cli)* A Containerfile with cargo-chef, a hardened runtime and a dev stage (ADR-027, 1/6) ([#72](https://github.com/sashakm/jenny/pull/72))
- *(cli)* Run the service in containers with cargo jenny dev (ADR-034, 2/6) ([#73](https://github.com/sashakm/jenny/pull/73))
- *(cli)* A step-ca dev PKI with TLS to NATS and Postgres (ADR-034, 3/6) ([#74](https://github.com/sashakm/jenny/pull/74))
- *(cli)* Dev identity providers: Keycloak, Zitadel, Dex (ADR-034, 4/6) ([#76](https://github.com/sashakm/jenny/pull/76))
- *(cli)* A Helm chart for the service with cert-manager integration (ADR-027, 5/6) ([#77](https://github.com/sashakm/jenny/pull/77))
- *(cli)* TLS on the service listeners in dev and in the chart (ADR-027/034, 6/6) ([#78](https://github.com/sashakm/jenny/pull/78))
- *(security)* [**breaking**] An identity attribute schema over token claims, a claimed namespace and a generated Cedar User type (ADR-024, 1/4) ([#80](https://github.com/sashakm/jenny/pull/80))
- *(core)* [**breaking**] Stored profiles through a Profiles port, with a self-service endpoint (ADR-024, 2/4) ([#81](https://github.com/sashakm/jenny/pull/81))
- *(security)* [**breaking**] Enrich from userinfo and introspect opaque tokens, with timeouts and failure caching (ADR-024, 3/4) ([#82](https://github.com/sashakm/jenny/pull/82))
- *(security)* [**breaking**] Certificate sources and per-attribute re-reading for API keys (ADR-024, 4/4) ([#84](https://github.com/sashakm/jenny/pull/84))
- *(security)* [**breaking**] Reload Cedar policies without a restart, from a policy source, swapped atomically (ADR-025, 1/4) ([#88](https://github.com/sashakm/jenny/pull/88))
- *(core)* [**breaking**] Scopes and memberships on a Store, seen by Cedar as entity parents (ADR-025, 2/4) ([#98](https://github.com/sashakm/jenny/pull/98))
- *(security)* Delegation through Cedar templates, linked within a scope (ADR-025, 3/4) ([#101](https://github.com/sashakm/jenny/pull/101))
- *(core)* Merge one scope into another, refused while policies name it (ADR-025, 4/4) ([#102](https://github.com/sashakm/jenny/pull/102))
- *(macros)* Protobuf contracts from #[derive(Dto)], a rendered .proto and a breaking-change check (ADR-021, 1/3) ([#105](https://github.com/sashakm/jenny/pull/105))
- *(rest)* [**breaking**] One body extractor and responder for JSON and binary protobuf ([#107](https://github.com/sashakm/jenny/pull/107))
- *(grpc)* [**breaking**] A jenny-grpc driving adapter, cargo jenny proto and a grpc scaffold option (ADR-021, 3/3) ([#108](https://github.com/sashakm/jenny/pull/108))
- An EventFeed port, event resources and scopes, scope ancestry and credential expiry (ADR-022, 1/6) ([#112](https://github.com/sashakm/jenny/pull/112))
- *(server)* [**breaking**] A per-replica NATS source for the stream hub, server.streams.source (ADR-022, 2/6) ([#113](https://github.com/sashakm/jenny/pull/113))
- *(rest)* Server-sent event streams with a subscribe check and the shared stream runtime (ADR-022, 3/6) ([#115](https://github.com/sashakm/jenny/pull/115))
- *(rest)* WebSocket routes authorized at the handshake (ADR-022, 4/6) ([#116](https://github.com/sashakm/jenny/pull/116))
- *(rest)* Live resources, patches from a version on, over SSE (ADR-022, 5/6) ([#117](https://github.com/sashakm/jenny/pull/117))
- *(grpc)* Stream runtime, event streams and live resources over gRPC (ADR-022, 6/6) ([#118](https://github.com/sashakm/jenny/pull/118))
- *(core)* [**breaking**] An authorizer can answer "unavailable", and stale scopes become 503 with Retry-After ([#121](https://github.com/sashakm/jenny/pull/121))
- *(core)* [**breaking**] Finish the unavailable answer: bus retries, WebSocket retry_after, authentication 503 ([#123](https://github.com/sashakm/jenny/pull/123))
- *(security)* [**breaking**] Certificate principals are their own Cedar entity type, and cannot mint keys ([#124](https://github.com/sashakm/jenny/pull/124))
- *(security)* [**breaking**] Certificate callers are told apart from same-id users outside Cedar ([#126](https://github.com/sashakm/jenny/pull/126))
- *(security)* [**breaking**] Client certificates from listed CAs authenticate as users ([#129](https://github.com/sashakm/jenny/pull/129))
- *(cli)* An agents guide on the site, llms.txt, and an opt-in AGENTS.md (site 4/4) ([#142](https://github.com/sashakm/jenny/pull/142))

### 🐛 Bug Fixes

- *(objects)* Say that S3 conditional writes are on by default, and make a missing key stale everywhere
- *(objects)* Conditional writes over S3 are off until a service turns them on

### 📚 Documentation

- Bring README, ADRs and rustdoc in line with stores and JSON Patch
- Bring README, ADRs and rustdoc in line with the Postgres stores and outbox
- Bring README, ADRs and examples in line with the NATS key-value store
- Bring the docs in line with object storage and AGE graphs
- *(adr)* Propose the day-2 roadmap as ADR-020 to ADR-030
- *(adr)* Propose NATS authentication and event envelope enrichment
- *(adr)* Accept ADR-032, add ADR-033, describe inbound dispatch in ADR-006
- Bring the ADRs, README and crate docs in line with inbound dispatch
- *(adr)* Accept ADR-027 and add ADR-034, a container-based dev environment ([#71](https://github.com/sashakm/jenny/pull/71))
- *(adr)* Accept ADR-024, identity attributes, with its decisions ([#79](https://github.com/sashakm/jenny/pull/79))
- *(adr)* Accept ADR-025, scopes and delegated policies, with its decisions ([#86](https://github.com/sashakm/jenny/pull/86))
- *(adr)* Accept ADR-021, protobuf contracts and gRPC, with its decisions ([#104](https://github.com/sashakm/jenny/pull/104))
- *(adr)* Accept ADR-022, streaming with SSE, WebSocket and gRPC, with its decisions ([#111](https://github.com/sashakm/jenny/pull/111))
- *(examples)* Rename basic to kitchen-sink, and make basic what cargo jenny new generates ([#130](https://github.com/sashakm/jenny/pull/130))
- *(examples)* A just-use-Postgres example, a small shop ([#131](https://github.com/sashakm/jenny/pull/131))
- *(examples)* Feature-flags on NATS KV and file-drop on object storage (examples 3/4) ([#132](https://github.com/sashakm/jenny/pull/132))
- *(examples)* Follows, a social graph on Apache AGE (examples 4/4) ([#133](https://github.com/sashakm/jenny/pull/133))
- *(examples)* Scoped-policies, tenants, scopes and delegated Cedar policies ([#135](https://github.com/sashakm/jenny/pull/135))
- *(examples)* Identity, OIDC with Keycloak, profiles and signed API keys ([#136](https://github.com/sashakm/jenny/pull/136))
- *(examples)* Streaming, a live board over SSE, WebSocket and gRPC on NATS ([#138](https://github.com/sashakm/jenny/pull/138))
- *(examples)* Helpdesk, a multi-tenant service on Postgres, NATS and object storage (examples 9/9) ([#139](https://github.com/sashakm/jenny/pull/139))
- *(site)* A Zola website for GitHub Pages, its brand theme, landing page and features ([#140](https://github.com/sashakm/jenny/pull/140))
- *(site)* A comprehensive configuration guide, its reference file checked by a test (site 3/4) ([#147](https://github.com/sashakm/jenny/pull/147))

### ⚙️ Miscellaneous Tasks

- Initial commit
