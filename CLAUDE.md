# jenny

A pragmatic hexagonal webservice framework for Rust: a cargo workspace of eleven crates
behind the `jenny` facade, plus the `cargo jenny` scaffolding CLI. Pre-1.0: breaking
changes are fine, and removing a low-value feature beats adapting it.

## Layout

| Crate | Ring | Holds |
|---|---|---|
| `crates/jenny` | facade | feature-gated re-exports; the only crate services depend on |
| `crates/jenny-core` | domain + ports | `Aggregate`, `DomainError`, `Changes`, `Criteria`, `Context`, `Principal` (attributes, and `claimed` values apart from them; `is_certificate`, by its kind) + `PrincipalKind` (users, `System[…]`, and machine certificates, made only by `PrincipalBuilder::build_certificate`) + `AuthenticationError` (`Unauthenticated`, 401; `Unavailable` with `retry_after`, 503) + `AuthorizationError` (`Denied`, 403; `Unavailable` with `retry_after`, 503 through `DomainError::Unavailable`) + `CredentialDescriptor` (what it authenticated with: kind, id, scopes, actions), `Credentials` (`Certificate(ClientCertificate)`: a verified chain as DER, never serde; `forwarded`/`forwarded_by` for one a trusted proxy forwarded), `Store`/`StoreExt`, `Blobs`, `Events` with `Headers`/`Enrich` (`Caller`, `Source`, `TraceContext`; the reserved `event-resource`/`event-scopes`, from `DomainEvent::resource`/`scopes` and `Aggregate::scopes` through `EventEnvelope`'s fields, which no enricher sets, ADR-022), the event feed (`EventFeed`, `FeedRequest`, `FeedFilter`: a resource, a scope and those below it, or unfiltered; `Feed` of `FeedItem`s, ending in `Lagged`/`ScopesStale`; it never authorizes) with `ScopeTree`/`ExactScopes`/`ScopesStale` and `MemoryFeed` (the fan-out `StreamHub` reuses: indexed by name, resource and scope, a bounded queue per subscriber) and its contract (`testing::feed`), `CredentialExpiry` (from `CredentialDescriptor::expires_at`, recorded by `Context::with_principal`), `ContextSeed` (`Context::seed`/`derive`: another context for the same call, without extensions), `streams` (what every stream shares, ADR-022: `authorize_subscription`, Cedar's `subscribe` on a loader's resource, `Scope::"<id>"` or `Adapter::"urn:<adapter>"`, no authorizer is `Forbidden`; `StreamLimits`/`StreamSlot` (`acquire_anonymous`: per instance only), `until_expiry`, `StreamRuntime` (limits, heartbeat, the stop signal), `EventStream` (declared kinds only, one target, the feed), `LiveResource` (one aggregate's `<kind>.updated` patches, opened by a read returning its version and Cedar resource) and `LiveVersions` (a patch only for the next version, `reset` on a gap; `LiveUpdate`: `Patch`/`Reset`), `subscribe_schema_fragment(_for)`, `StreamMetrics`: `jenny.streams.*`), `trace` (the W3C trace-context propagation hook), the inbound extensions `InboundEvent`/`EventCaller` (`user`/`certificate`/`system`: the id of a `User[…]`/`Certificate[…]`/`System[…]` subject)/`RestoredCaller`, outbound ports, `Lease`/`HeldLease`/`TaskLease`, `Profile` + `Profiles` + `StoreProfiles` (stored profiles over any `Store<Profile>`, ADR-024), `Scope` + `Membership` + `Scopes` + `StoreScopes` (stored scopes over any two stores, ADR-025) and the `scopes::ScopeAdmin` use cases (each asking Cedar on `Scope::"<id>"`, refusing cycles, deleting only empty scopes, `merge` refused while a link or policy names the scope or a `forbid` guards an ancestor the target is not under, safe to rerun; `ScopeListener`, `ScopePolicies`), `PolicyLink` + `PolicyLinks` + `StorePolicyLinks` + `DelegableTemplates` and the `delegation::Delegation` use cases (link, unlink, list a delegable template within a scope, ADR-025), `Store::remove_raising`, the scopes and policy links round trips (`testing::scopes`, `testing::policy_links`), `Memory` + `Queryable`, `MemoryBlobs`, `MemoryLease`, tasks (`ScheduledTask::per_replica`, `TaskScheduler::with_lease`, `task::instance`), the lease conformance suite (`testing::lease`), `metrics` (`jenny::metrics`: counters, histograms, up-down counters, gauges; the `MetricsRecorder` hook; the hidden `metrics::framework` the adapters record through), `testing::metrics` (a recording recorder), `service!()`, `credentials` (lifting credentials from any protocol's headers: `lift` over a name lookup and a `Connection` (peer, verified certificate, `ForwardedClientCertificates`); the `Authorization` header, else a certificate a trusted proxy forwarded, else the connection's; refusal reasons `malformed`/`untrusted_proxy`), the listing query parser (`Criteria::from_query`, `from_params`); with `protobuf`, `proto` (`ProtoMessage`, `ProtoEnum`, the descriptors, `ProtoContract`: render, `check_compatible`, `assert_committed`; the hidden `proto::__private` codec the derive calls, the only code touching prost's `#[doc(hidden)]` `encoding`, ADR-021) |
| `crates/jenny-rest` | driving adapter | axum/tower: `RestAdapter` (plain or JSON Patch mode), `Routes`, `Body` (JSON, and with `protobuf` `application/protobuf`, by `Content-Type` and `Accept`; bound `Wire`, ADR-021), `Problem`, `Ctx`, `Listing`, `Versioned`/`IfMatch`, auth/CORS layers (`refusal`: 401, or 503 with `Retry-After` for an unavailable source; `credentials_from_request`: the HTTP wrapper of `jenny_core::credentials::lift`), `HttpMetrics`; with `streams`, `Routes::events` (`events`: an `EventStream` as SSE: gate, `subscribe`, limits (429), feed; `reset` on `Last-Event-ID`, heartbeats, ended on `Lagged`/`ScopesStale`, expiry and the `StreamRuntime`'s stop, which it reads from the request's extensions; a stream declared wrong fails `mount`), and `Routes::changes` (`changes`: a `LiveResource` as SSE: `Last-Event-ID`, else `?since=`; read, `subscribe`, limits, feed, read again; `event: patch` with the version as `id`, `reset` with `{ "version" }`); with `websocket`, `Routes::socket` (`socket`: a `Socket` of an optional `EventStream` and an optional handler (`SocketHandler`, or a closure taking `Arc<Context>`); the handshake through the gate, subprotocol `jenny.json` (400 for others), then the SSE steps (`events::admit`); the handshake's `Context` kept, with the route's `PathParams`; messages one at a time, a failure answered `{ "error": <problem> }`, plus `"retry_after"` (seconds) for a 503; pings, closes 1001/1008/1013/1003, and 1011 when the feed ends before the runtime stops) |
| `crates/jenny-grpc` | driving adapter | tonic 0.14's server side and `tonic-prost`'s codec over the DTOs, no generated code (ADR-021): `GrpcRoutes` (`unary`, `server_streaming`; handlers `(State<S>, Context, Req)`, the request validated first), `GrpcAdapter` (`contract`, then `mount(resource, service)`, which adds the service to its package's `ProtoContract` and fails on a missing type; `authenticate`, `authorize`, `max_message_size`, `cedar_schema`), `GrpcRouter` (one per listener: `x-request-id`, the `debug` span `call`, `rpc.server.call.duration`, credentials through `jenny_core::credentials::lift` with `security::Peer`, Cedar on `/<service>/<method>` on `GrpcService` in the REST `Resource`/`Adapter` URNs), `GrpcError`/`GrpcResult` (`DomainError` → `Status`; `Unavailable` → `UNAVAILABLE` with `grpc-retry-pushback-ms`), `RESOURCE_EXHAUSTED` past the limit, `listing`, `GrpcHealth`, `GrpcReflection` (v1, v1alpha); every service server stream ended at the credential's expiry (`UNAUTHENTICATED`) and holding a slot of `GrpcAdapter::stream_limits` (`RESOURCE_EXHAUSTED` before the handler; anonymous calls per instance only), with `jenny.streams.*` (`grpc`, the method path), health's and reflection's not; with `streams`, `GrpcRoutes::events` and `GrpcRoutes::live` (`streams`: the target from the decoded request, then the SSE steps; jenny's messages `Subscribe`, `StreamEvent`, `Event`, `Reset`, `WatchRequest`, `Change`, `Patch`, registered into the service's own package by `streams::messages`) |
| `crates/jenny-messaging` | both | `EventBus` (driven, on topmesys), `NatsConnectionConfig` (`messaging.nats`: TLS, credentials), `Nats` (the one connection, its credential-file watcher) + `NatsKv` key-value store + `NatsLease` (bucket `<namespace>-leases`), `NatsGateway` (from `Nats::gateway` or a client of your own), `MessagingAdapter` (`.stream`, `.on`), `StreamHub` (the `EventFeed`: a subscription per event name on its first subscriber, on the bus through a registration closure (`on_bus`) or, across replicas, a core NATS subscription on the gateway's `<stream>.<namespace>.<name>` (`on_nats`: only on a NATS that requires authentication, a message without `event-id`/`event-name` dropped and counted, a reconnect logged at `warn`, `close` before the connection closes); the source a private seam, ADR-022), the inbound dispatch core (`inbound::Handler`, `Dispatcher`, `BusHandler`: an `Unavailable` event retried after its `retry_after`, up to `max_deliver` calls, as a task of the shared `BusRetries` (at most 1024 pending, never in the broker's delivery), given up at the drain deadline, then dropped and counted in `jenny.events.dropped`) and `consumer::JetStreamConsumer` (ack/nak/term, dead letters, `InboundConfig`; `Unavailable` nak'd after its `retry_after`, never termed) |
| `crates/jenny-persistence` | driven adapter | sqlx/Postgres: `Postgres` pool + `PostgresConfig`, `PgDocuments` and `PgTable` stores, `PgLease` (`jenny_leases`), the outbox (an event's resource and scopes in its `headers` column, under the reserved names) + `OutboxRelay`, `SqlCriteria` + `Columns` allowlist, `QueryFormat`, `DatabaseCheck`; Apache AGE `Graph` + `Cypher` (feature `graph`) |
| `crates/jenny-objects` | driven adapter | `object_store`: `ObjectBlobs` (the `Blobs` port over S3 and compatibles, files, memory), `ObjectsConfig`, `ObjectsCheck` |
| `crates/jenny-security` | driven adapter | JWT/JWKS + hashed API keys + client certificates (`certificate::CertificateAuthConfig`: a machine's principal id from a SAN or the CN, X.509 fields as attributes, `x509-cert`; a leaf that verifies (`rustls-webpki`) against a CA listed with `with_user_issuer` is the `User` the service's `CertificateUsers` resolver names (`with_users`): `None` or no resolver 401, a resolver error 503, never a machine fallback, ADR-023 Decisions 6) + signed API keys (`AuthenticationConfig`, `signed_key::SignedKeys`: minted, verified in memory, published as a JWKS; `revocation::RevocationList`: revoked `jti`s from a `Store<RevokedKey>`, refreshed on an interval, failing closed past `max_staleness`), the key-algorithm policy every JWKS, token and signing key passes (`KeyPolicy`, ADR-023), Cedar policies (`CedarAuthorizer`: one snapshot swapped atomically, loaded from a `PolicySource` such as `PolicyFiles` by `refresh` and `watch`, the last good set kept when one does not load, templates accepted and matching nothing unlinked; system principals are `System::"…"`, and machine certificates `Certificate::"…"` (by the principal's kind, never a `User`; generated beside `User` from an identity schema, without `claimed`); a restricted credential's scopes and actions enforced by a policy set of jenny's own; the authorizer as the feed's `ScopeTree`, from the same snapshot (`ScopesStale` past `max_staleness`); every authenticator records its credential's expiry on the `CredentialDescriptor`; stored scopes from `with_scopes`/`use_scopes` in the same snapshot: a request's `Scope`s and the principal's memberships completed with their stored ancestors, `refresh_scopes`/`keep_scopes_fresh`, answering everything unavailable (`retry_after` the `refresh_interval`) before the first load and past `max_staleness`, `ScopesCheck`; `@delegable` templates checked at load and stored links from `with_policy_links` linked into the snapshot, each checked on its own, `link_ids`, the authorizer as `DelegableTemplates`, and as `ScopePolicies` from Cedar's entity literals, never the text), adapter declarations merged into the schema (`with_schema_fragment`/`add_schema_fragment`, before it loads: gRPC's `GrpcService` and methods), the identity attribute schema (`identity`: `IdentitySchema` with claim, profile, userinfo and certificate sources and `on_api_key`, `IdentityAuthenticator`, the `User` type it generates for `CedarAuthorizer::with_identity_schema`, ADR-024), stored profiles (`profiles`: `CachedProfiles`, per principal, `cache_ttl`/`failure_ttl`; the `UserProfiles` use cases), `userinfo::Userinfo` and `authentication::introspection::Introspection` (opaque bearer tokens, RFC 7662; held to `valid_audience`/`valid_authorizing_parties` as `OidcConfig`'s JWTs are, `aud` and `azp` else `client_id`, refusing to load without either unless `skip_audience_validation`, `FailureReason::Audience`), both over `remote` (timeout, a per-token SHA-256 cache with one call per token at a time, `failure_ttl`, `jenny.identity.source.duration`) |
| `crates/jenny-server` | composition root | `JennyServer`: the service identity (`service_name`), config, telemetry (per-sink log filters and stdout formats, OTLP over gRPC or HTTP, parent-based sampling, and the OpenTelemetry recorder behind `jenny::metrics`), `events()` with the configured headers, `feed()` (a `StreamHub` on the source `server.streams.source` names: `bus`, sharing the broker behind a mutex that shutdown empties, or `{ nats: { stream } }`, which `bind` refuses on a NATS without authentication; scopes matched through `policies()`; queues of `server.streams.queue`), with `streams` the `StreamRuntime` from `server.streams` (`heartbeat_seconds`, `max_per_instance`, `max_per_principal`) in every API request's extensions, stopped when the listeners close, its `StreamLimits` handed to each gRPC adapter without its own, and `subscribe` merged into the policies' schema once `feed()` is used (`stream_resource_kinds`), the W3C propagator behind `jenny_core::trace` (`telemetry-otlp`), bus handlers (`handle`), JetStream consumers, tasks as `System[…/tasks]`, task leases (`tasks.lease`: memory, Postgres or NATS; `lease()`), `with_authorizer`, the framework's endpoint groups (health, public status, metrics, OpenAPI, Swagger: `server.endpoints`) on the API or a management listener (`server.management`), TLS on either (`server.tls`, `server.management.tls`: rustls, client certificates, CRLs, files reloaded; `jenny_server::tls`, always on), `ConnectInfo` on both, forwarded client certificates (`server.forwarded_client_cert`, API listener and gRPC's own), `security.certificates` (`CertificatesConfig`: `principal_id`, `user_issuers` PEM files read and parsed once in `from_config`, a file that does not load stopping it; `certificates()` for `with_certificates_enabled` after the service attaches its resolver), with `grpc`, `register_grpc` (gRPC routed by `content-type` ahead of REST, or on `server.grpc.address` with `server.grpc.tls`; `grpc_health` and `grpc_reflection` groups, which take a listener but no path; Cedar declarations merged with `add_schema_fragment`), request ids, the Postgres pool (`persistence`), the NATS connection and its `nats_options` hook (`messaging`), the object store (`objects`), signing keys from `security.signed_keys` with the `jwks` and `keys` endpoint groups (on the API listener; `keys` mints, and with `revocation` revokes), the revocation list's store (`memory`, `jenny_revoked_keys`, `<namespace>-revoked-keys`) and its refresh task and readiness check, `with_authenticator` and the `keys mint` and `keys revoke` subcommands (`security`), `security.identity.attributes` (`identity_schema`, `identity_authenticator`), `security.identity.userinfo` and `security.identity.introspection` (`introspection()`, for `AuthenticationConfig::with_introspection_enabled`), stored profiles (`with_profiles` before `identity_authenticator`, `user_profiles`, `security.identity.profiles`) and the `profile` endpoint group (`GET`/`PATCH <framework_path>/me/profile`, API listener), Cedar policies from `security.policies` (`policies()`, the server's authorizer unless `with_authorizer` replaces it: loaded in `bind`, reloaded until shutdown), stored scopes (`with_scopes` or `security.scopes.store`: `jenny_scopes`/`jenny_scope_memberships`, `<namespace>-scopes`/`<namespace>-scope-memberships`; attached to `policies()` before it loads, re-read until shutdown, the `scopes` readiness check, `scope_admin`), policy links beside them (`with_policy_links` after `with_scopes`, or `jenny_policy_links`/`<namespace>-policy-links`; `policy_delegation`, `max_links_per_scope`) and the `scopes` endpoint group (`<framework_path>/scopes`, with `{id}/links` and `{id}/merge`; API listener), hosting, graceful shutdown |
| `crates/jenny-macros` | — | `#[derive(Dto)]` (structs and enums: `Validate`; `utoipa` impls with `openapi`; with `protobuf`, `prost::Message` and a descriptor through `jenny_core::proto`, ADR-021), `#[derive(QueryFormat)]`, `#[derive(Aggregate)]` (`scopes = <field>`), `#[derive(DomainEvent)]` (`resource = <field>`, `scopes = <field>`, through the hidden `domain::scope::ScopeList`), `#[use_cases]` |
| `crates/cargo-jenny` | — | `cargo jenny new` / `add resource` / `add idp` / `add agents` (and `new --agents`: `AGENTS.md` and a `CLAUDE.md` importing it, opt-in, `scaffold.rs`'s `plan_agents`) / `proto` (`proto.rs`: runs `tests/contract_test.rs` with `UPDATE_PROTO=1`, `--check` without; the starter `.proto` a `grpc` project gets, sorted as `render` sorts); text templates in `templates/`, and the Helm chart's (`templates/project/deploy/helm/`: `Chart.yaml` and `values.yaml` rendered, `templates/**` copied verbatim, `Mode` in `scaffold.rs`'s `CHART_FILES`); dev identity providers (`idp.rs`: `--idp keycloak\|zitadel\|dex`, and `add idp`'s text edits of compose.yaml, config.yaml and the justfile); `cargo jenny dev` (`dev.rs`: compose's `app` profile, behind a `Runner` trait) |

`examples/basic` mirrors a generated project: it is what `cargo jenny new` writes with
default features. `examples/kitchen-sink` exercises every backend and is what the backend
recipes run. `benches/kitchen-sink` (package `jenny-bench`: `publish = false`, outside
the version group, no jenny dependency) load-tests that example over the wire, built per
feature set and run as a child process (`just bench`). `docs/adr/` records every
structural decision: read the ADR for a layer before changing it, and write a new one
(see the `write-adr` skill) for a new decision.

## Rules that are not negotiable

- **Dependencies point inward.** `jenny_core::domain` and `jenny_core::port` import no
  web, database or broker crate. No adapter crate depends on another adapter crate; only
  `jenny-server` depends on more than the core (ADR-001, ADR-002).
- **Aggregates are stored through `Store<A>`, and every save is versioned** (ADR-012).
  Queries in the domain's own language go on a port that extends it, never on `Store`
  itself. Files go through `Blobs` (ADR-018), graphs through a port of the domain's own
  (ADR-019).
- **Events that report a write go with the write**: `change(…).raising(&events, cx)` or
  `add(aggregate, raised).raising(…)`, never `change(…).await` then `events.publish(…)`.
  Only then can a Postgres store with an outbox commit them together (ADR-016). No
  error-code catalogue, no DI container: both were considered and rejected.
- **Serde is the only foreign derive in `domain/`.** Aggregates and events derive it;
  value objects deserialise through their constructors (`#[serde(try_from = …)]`), so a
  stored value that breaks an invariant fails to load. No `FromRow`, no `ToSchema` there.
- **Macros wrap or derive; they never generate ports, adapters or wiring** (ADR-001).
  `#[use_cases]` only wraps method bodies; keep it that way.
- **Filter paths are attacker-controlled.** Nothing turns a `Criteria` into SQL without a
  `Columns` allowlist; identifiers come from it, values are always bound parameters.
  Cypher gets the same treatment: queries are `&'static str`, values go through `bind`,
  and labels through `identifier` from the graph's allowlist (ADR-019).
- **Authorization never pattern-matches request paths.** The HTTP gate asks about the
  matched route template inside its resource and adapter URNs, and policies are Cedar
  (ADR-011). Nothing that cannot be evaluated is ever allowed: a request that cannot be
  evaluated is refused, as forbidden (403) when retrying cannot help (an unrepresentable
  id, a request the schema rejects, a `forbid` that errors), and as unavailable (503
  with `Retry-After`, gRPC `UNAVAILABLE`, a retry for an event) only when the inability
  is transient: stored scopes or policies that are stale or not loaded yet.
- **The website stays current.** `site/` describes what `main` does. A change to public
  behaviour or configuration updates the page in `site/content/` that describes it in the
  same pull request (a features page), and something built moves off
  `site/content/coming.md`. A configuration key added, renamed, removed or given another
  default updates both the configuration guide's page for its section
  (`site/content/configuration/reference/<section>.md`) and
  `site/content/configuration/reference.yaml`, the complete configuration the guide
  quotes, which `jenny-server`'s `tests/configuration_reference.rs` loads with every
  feature on, refusing a key the runtime does not read. Apart from that guide, the site
  is a showcase, not a reference: `site/README.md` says what belongs on it. The tutorials quote
  `examples/basic`, `examples/helpdesk` and `examples/multi-protocol` (`// ANCHOR: <name>` regions, and unique
  lines in `basic`, which carries no markers), so an edit there can break `just site`:
  keep the anchors, and run `just site-check`.
- **One version for every crate** (`[workspace.package] version`). Never bump a single
  crate's version, and never edit `CHANGELOG.md` by hand: release-plz writes both.

## Commands

```sh
just check              # fmt, clippy -D warnings, rustdoc -D warnings, every feature combination
just test-all           # every test, all features
just test               # what CI runs: doc tests + all tests under llvm-cov
just test-cli           # scaffold a default project; it must build, test and lint clean
just test-cli-features  # the same once per optional feature and once per --idp (slow; shared target dir)
just test-image         # build the generated Containerfile (default, all features) and probe it (docker)
just test-chart         # helm lint/template the generated chart with several value sets, kubeconform -strict, yq asserts (docker)
just test-dev-env       # `cargo jenny dev` on an all-features project, --no-dev-tls then the dev PKI: ready, TLS enforced (HTTPS, mTLS on the management port), rotation of both app certificates, restart on an edit, --down; per --idp (keycloak dex; `zitadel` on request) tokens accepted and refused (docker, slow)
just test-postgres      # database tests + the example against a disposable Postgres 18 (docker)
just test-nats          # key-value, TLS, inbound, lease and stream-hub tests + the example against two disposable NATS (docker)
just test-objects       # object-storage tests + the example against a disposable S3 (RustFS, docker)
just test-age           # graph tests + the example against Postgres with Apache AGE, preloaded and not (docker)
just test-helpdesk      # the helpdesk example against disposable Postgres 18, NATS with JetStream and S3 (RustFS) at once (docker)
just test-identity      # the identity example against a disposable Keycloak with the example's realm (docker; JENNY_TEST_KEYCLOAK_IMAGE for another registry's copy)
just bench              # load-test the kitchen sink per store, outbox, security and protocol (REST, gRPC), single-key contention per store, the event streams' fan-out (SSE, WebSocket; bus and NATS sources), attachments on memory, `file://` and S3, and links in memory and AGE; target/bench/<ts>/report.{json,md} (docker; on demand, not CI)
just msrv               # cargo +1.94 check, the declared rust-version
just fuzz <target> [s]  # one libFuzzer target for s seconds (60) with its seeds and dictionary (nightly, cargo-fuzz)
just fuzz-all [s]       # every libFuzzer target in turn, s seconds each (30), stopping at the first crash
just fuzz-seeds         # rewrite the seed corpora in fuzz/corpus (fuzz/examples/seeds.rs)
just package            # package + verify every crate as crates.io will see it
just deny               # cargo-deny against deny.toml (advisories, licences, bans, sources) + no path crate outside the workspace (needs cargo-deny)
just site               # build the website in site/ (zola; `site-serve` serves it locally)
just site-check         # build it and check its internal and external links (zola)
```

Which ones a change needs is in the `verify` skill. Run `cargo fmt --all` before
`just check`; a hook already formats `.rs` files as they are edited.

## Things that cost time to rediscover

- **`--all-features` hides feature-combination bugs.** A `#[cfg]` that only holds with two
  features on compiles under `--all-features` and breaks for anyone enabling one. `just
  features` builds each set on its own; add a new feature to its lists.
- **Templates are only checked by generating from them.** `templates/**/*.tmpl` are plain
  text to cargo. A template change needs `just test-cli`, and `just test-cli-features`
  when it sits inside an `{{#if feature}}` block. The chart's `templates/**` are Helm's
  and copied verbatim, so the renderer never sees them: `just test-chart` is their only
  check. In them, `dig` needs `.Values.AsMap`, not `.Values`.
- **`examples/basic` is pinned to the templates byte for byte.** `cargo-jenny`'s
  `tests/basic_example.rs` generates a default project and compares its `domain/`,
  `application/`, `adapter/` and `config.yaml` with the example, allowing only the
  substitutions in its `ALLOWED`. The example is under `cargo fmt --check`, so a default
  project (`item`) must come out rustfmt-clean: write template lines as rustfmt would
  lay them out for `item`, and never put a placeholder right after a literal `{` (the
  renderer refuses `{{{`; use one `use` line per name instead). Longer names may still
  need `cargo fmt`. A template change that touches a default project means regenerating
  those files into the example.
- **Issues filed before #56 call the kitchen sink `examples/basic`.** Until #56 the
  example that exercised every backend was named `basic`; in those issues' acceptance
  criteria, `examples/basic`, `--example basic` and `basic-example` mean
  `examples/kitchen-sink`, `--example kitchen-sink` and `kitchen-sink`.
- **Template dependency majors must match the workspace.** A generated project on a
  different major of axum/utoipa/sqlx links a second copy and jenny's trait impls stop
  matching. `template_dependencies_track_the_workspace_majors` enforces it, so bump both
  files together.
- **`#[derive(Dto)]` emits `::utoipa::…`** under `openapi`, so the using crate needs a
  direct `utoipa` dependency on jenny's major. It reads serde's `rename`, `rename_all`,
  `default` and `skip` for property names and `required`; other serde options are ignored
  there, except enum representations (`tag`, `content`, `untagged`), which are refused. `DateTime`, `Uuid`, `Vec`s and maps get their schemas from the derive by name
  (utoipa only has impls for them in its own derive).
- **`#[derive(Dto)]` under `protobuf`** (ADR-021) emits through `jenny::proto`, so a
  service needs no direct `prost` or `prost-types` dependency (`jenny::proto::Message` is
  prost's trait). Every field needs `#[dto(tag = n)]`; a message needs `Default`. Serde's
  `flatten`, `with`, `untagged`, `tag`/`content`, `transparent`, `from`/`into`,
  one-directional `rename`, `skip_serializing`/`skip_deserializing`, `default = "path"`,
  any `with` but jenny's (`Vec<u8>`/`Bytes` fields need `with = "jenny::proto::json::bytes"`,
  `i64`/`u64` ones `"…::int64"`, an `Option` one `default` too) and any other option the `.proto` cannot describe are
  compile errors there (allowlists in `serde_attrs.rs`), not ignored. Since `--all-features`
  turns `protobuf` on for every `Dto` in the workspace, test DTOs need tags and supported
  types too. prost's `encoding` module and `DecodeError::new` (deprecated since 0.14.2)
  are `#[doc(hidden)]`; only `jenny_core::proto::codec` touches them, and the
  prost-build reference tests in `crates/jenny/tests/protobuf_*` say whether a prost
  upgrade broke it. The example's `proto/*.proto` are rewritten with `UPDATE_PROTO=1`.
- **`Router::nest` rewrites the URI.** A layer inside a nested adapter sees `/orders`, not
  `/api/orders`; the authorization layer reads `OriginalUri` (there is a regression test).
- **axum layers only wrap routes declared before them.** `Routes::layer` and
  `RestAdapter::layer` apply to what was mounted so far. Mount first, then layer.
- **`service!()` and `service_version!()` must stay macros**: `env!` expands where it is
  written. `from_args(jenny::service!())` is what names topics, buckets, consumers and
  system principals.
- **A system principal is a kind, never an id.** Only `Principal::system` makes one;
  serde and every authenticator make users (or, the certificate authenticator, machine
  certificates through `PrincipalBuilder::build_certificate`), so a `sub` of `System[…]`
  stays a user, and inbound `envelope` never restores one. Keep it that way (ADR-033). `caller-subject`
  is always `<Kind>[<id>]` (`User[…]`, `System[…]`, `Certificate[…]`, the id verbatim),
  read by its tag alone (`EventCaller::user`/`certificate`/`system`); `envelope`
  refuses any other subject as `Forbidden`, so no id can name another kind (#127).
- **A signed key is told apart by its JWS header's `typ` (`jenny-key+jwt`) alone**, read
  without parsing `alg`, and once it looks signed it is never retried as a hashed key.
  A credential's scopes are enforced in `CedarAuthorizer` by its own policy set,
  evaluated without the service's schema over the request's entities; a resource is in
  a scope only through its parents, so a static entity that adds `Scope` must repeat
  the parents the request would have given it (it replaces that entity). Minting
  refuses signed-key and machine-certificate callers before Cedar is asked
  (a certificate's key would be a `User` of its id, ADR-023 Decisions 4). `keys mint` runs in
  `from_parsed_args` and exits: keep it before telemetry and every backend. `keys
  revoke` runs there too, on a thread and current-thread runtime of its own (`main` is
  already inside one), and connects to the revocation store only. Revoking a key
  presented in full uses `verify_ignoring_revocation` on the body's key, so it works
  while the list is stale for a caller authenticated otherwise than with a signed key
  (authentication itself checks the list); nothing is recorded at minting, so revoking
  by `jti` alone needs its `exp`.
- **Stored scopes are attached before the policies' schema loads** (`use_scopes` refuses
  afterwards): with scopes the schema must declare `Scope in [Scope]` and the principals
  `in [Role, Scope]`, and the generated `User` and `Certificate` types get `Scope` as a parent. A
  membership's key carries the principal's kind (`user.…`/`system.…`/`certificate.…`, or `…=<hex>`), so a user can
  never claim a system principal's scopes, nor a certificate the same-id user's.
  A machine certificate (`Principal::is_certificate`: `PrincipalKind::Certificate`,
  never the credential's kind, since a user's certificate from a listed CA is a `User`,
  ADR-023 Decisions 6) is never the user of its id anywhere: `Member::of`, its policy links' creator, no
  stored profile (`/me/profile` 403, no `profile` sources), and `caller-subject`
  `Certificate[<id>]`, restored as a machine certificate by inbound `envelope` (ADR-023
  Decisions 5). A new place that keys on a principal's id must key on the kind too. The snapshot's scopes and the policy set are
  swapped under one lock (`swap`), so neither refresh loses the other's change. Policy
  links are read in the same refresh as the scopes, and the evaluated set (`policies`)
  is rebuilt from `base` (static policies and templates) by `relink` after either
  changes; a link Cedar or the schema refuses is left out alone, logged once.
- **Inbound caller headers are trusted only when the NATS server required
  authentication** (`Nats::is_authenticated`). A closure handler takes `Context` by
  value: stable Rust cannot prove a borrowing closure future `Send`.
- **Generated projects are lib + bin**, because `#[path = "../src/main.rs"]` would re-root
  every `crate::` path in the included file.
- **`#[use_cases]` wraps only `pub async fn`s** and finds the request id through a
  parameter typed `&Context`. A wrapped method must return `Result<_, E: UseCaseError>`.
  Metrics reach OTel through `observe_use_cases`, a process-wide hook installed by
  jenny-server's telemetry *after* the meter provider: an instrument made from the no-op
  provider stays a no-op.
- **`jenny::metrics` is the only way to record a metric**, in services and adapters
  alike; no crate but `jenny-server` names OpenTelemetry. Its handles bind lazily to the
  process-wide `MetricsRecorder`, so a `static` made before telemetry still records.
  Every label value comes from a bounded set (a template, a name in code, a fixed
  enum), and a new metric needs a test that asserts its attribute keys and a row in
  ADR-026's table. Tests record into `testing::metrics::recording()`, one per test
  binary and shared by its tests, so filter on a value only your test uses; a test that
  needs no recorder installed yet (`tests/metrics_test.rs` in core) lives alone in its
  binary. A binary that also initialises telemetry cannot use the recording.
- **Trace context goes through `jenny_core::trace`**, a process-wide hook that
  jenny-server's telemetry installs with `telemetry-otlp`; adapters call
  `trace::continue_from` on a span *right after creating it* (a started span cannot
  change parent) and never name OpenTelemetry. The spans it hangs on (request, relay
  `publish`, delivery `process`) are `debug`, so under an `info` `telemetry.logs.otlp.level`
  they are not exported and the trace does not link. The stdout trace ids read the
  OpenTelemetry context activated on span entry; never read one through a span's
  `context()` while formatting, which starts the span before its parent is set. Tests that export spans live in
  `jenny-server/tests/trace_context.rs`, with the global subscriber.
- **`Memory<A>` stores JSON documents, not aggregates**, so a value object that cannot
  round-trip fails in unit tests. Nothing is queryable until `.queryable([...])`.
- **A derived `PATCH` calls the GET/PUT `MethodRouter`s, never the `Router`.** Routing a
  cloned request again appends to `MatchedPath` and duplicates the private `UrlParams`.
  `Routes` keeps layered copies of each GET and PUT for this; a new way of adding or
  layering routes must keep them in step (ADR-014).
- **Backend tests read `JENNY_TEST_POSTGRES_URL` / `JENNY_TEST_NATS_URL` (and
  `JENNY_TEST_NATS_TLS_*`) /
  `JENNY_TEST_S3_URL` / `JENNY_TEST_AGE_URL`** (S3 with the standard `AWS_*` variables):
  unset, they print "skipping" and pass; unset under `CI`, they fail. So `just test-all`
  passing says nothing about them — run `just test-postgres` / `just test-nats` /
  `just test-objects` / `just test-age` for any change in a store or its runtime wiring.
  Each test uses a table, bucket, key prefix or graph of its own and removes it.
- **The TLS tests need a second NATS.** `JENNY_TEST_NATS_TLS_URL` (`tls://127.0.0.1:<port>`)
  and `JENNY_TEST_NATS_TLS_DIR` (the certificates) follow the same skip/fail-under-`CI`
  rule. `just test-nats` writes the certificates with `scripts/nats-test-certs.sh` into
  `target/`, because the sandbox's docker can only mount from under `/workspace`, and
  starts `nats:2-alpine -js -c /certs/nats.conf` (mTLS, `verify_and_map`, no anonymous
  access). CI puts them under `$RUNNER_TEMP`, since the Rust cache restores `target/`
  after they are written. The watcher's unit tests run the same script into a temporary
  directory, so they need `openssl`. A refused client fails with a TLS alert
  (`CertificateRequired`, `UnknownCA`), not an `-ERR`.
- **A TLS listener is axum's `serve` over `tls::TlsListener`**, whose task accepts TCP
  and runs every handshake on its own task (10 s timeout), and `WithClientCertificates`,
  which puts the connection's verified chain into each request as a `ClientCertificate`.
  So graceful shutdown stays `serve`'s, and the drain order is the same for TLS. The
  rustls config sits in an `ArcSwap` that a file watcher replaces; a change that does
  not load keeps the old one; reloads apply to new connections only. At most 1024
  connections are in a handshake at once. rustls is built without default features: the
  provider is the process default, else aws-lc-rs (post-quantum key exchange preferred). `TlsConfig` denies unknown keys. The
  tests (`jenny-server/tests/tls.rs`) make CAs, certificates and CRLs with `rcgen`.
- **A forwarded client-certificate header is refused unless a trusted proxy sent it.**
  `jenny_core::credentials::lift` (behind REST's `credentials_from_request`) checks it before the `Authorization` header, against the
  TCP peer (`ConnectInfo`, which `Bound::serve` and `ConnectionRouter` put in), and with
  no `ForwardedClientCertificates` extension (disabled, the management listener, a
  router in a unit test) both default names are refused. From a trusted proxy the
  connection's own `ClientCertificate` is never used: it is the proxy's. Unit tests that
  send `x-forwarded-client-cert` or `ssl-client-cert` must insert both extensions.
- **AGE needs `ag_catalog` on the search path** for edges and even `create_graph`
  ("operator does not exist: graphid = graphid"). `Graph` prepends it per transaction
  with `set_config(…, true)`, so `fetch_all_in` takes a `Transaction`: outside one the
  setting silently does nothing. Result columns report the type as bare `agtype`, so
  `Agtype::compatible` accepts both names.
- **S3 conditional writes are off until a service turns them on.** `object_store` 0.14
  sends `If-None-Match`/`If-Match` by default, and a server that ignores them overwrites
  silently, so `ObjectBlobs::from_url` sets `conditional_put: disabled` unless
  `objects.options.conditional_put` or `AWS_CONDITIONAL_PUT` names a value;
  `put_if_absent`/`put_if_match` are then refused. `etag` turns them on. `MemoryBlobs`
  does them unasked. `put_if_match` on a missing key is `Stale` in every implementation,
  as S3's 404 arrives as a failed precondition.
  Readiness lists the bucket rather than `HEAD`ing a key, because S3 answers both a
  missing key and a missing bucket with 404. `object_store`'s local files refuse any
  attribute, so `file://` writes drop the content type (`keeps_content_type`) and `get`
  returns none there; only a conditional write's `NotImplemented` (by the mode `write`
  sent, never the error's wording) is phrased as the conditional writes.
- **Listing rules live in two places.** `Memory` and `NatsKv` evaluate criteria through
  `jenny_core::memory::Queryable`; the Postgres stores translate them in
  `jenny-persistence/src/criteria.rs`. A listing change needs both, and the known
  differences (text equality, ADR-015) are documented, not accidental.
- **`/tmp` has a per-user quota** that a few scaffolded target dirs fill. Run the slow
  gates with `TMPDIR=$PWD/target/tmp` when they fail with "Disk quota exceeded".
- **The outbox delivers at least once**, in order per relay, a moment after the request.
  The relay starts in `bind`, stops after the API's HTTP drain (and after the
  `security.policies` reload, which stops first) and before the broker, the stream
  hub's NATS subscriptions are dropped after the broker, the
  NATS connection (and its credential watcher) closes after them, then the pool
  closes, and the management listener (`server.management`) closes last, so readiness
  answers `stopping` throughout; keep that order. Outbox tests each use their own schema
  (`search_path`), because every outbox table is `jenny_outbox`.
- **Event streams authorize twice and never trust the client's kinds** (ADR-022): the
  gate on the `GET`, then `subscribe` (`jenny_core::streams::authorize_subscription`),
  which no route grant covers. Only the kinds an `EventStream` declares reach
  `EventFeed::subscribe`: with the NATS source each name is a subscription for the life
  of the process. Cedar declares an action once, so `subscribe` is merged by
  `jenny-server` (with `stream_resource_kinds`), never declared by the service. An SSE
  route reads its `StreamRuntime` from the request's extensions (`jenny-server` puts it
  on the API router and stops it when the listeners close, beside gRPC's `grpc_stop`);
  without one it uses the process-wide `StreamRuntime::shared_default`. A WebSocket
  route goes through the same steps (`events::admit`) and runtime; after the handshake
  no gate sees a message, so a socket handler's use case must authorize each one. A
  `Routes::changes` route reads twice: before `subscribe`, for the resource, and after
  the feed is subscribed, for its starting version; keep that order, or patches are lost.
  gRPC's gate runs before the request is decoded, so `GrpcRoutes::events`/`live` read the
  target from the message and run `subscribe` in the method; `GrpcRoutes::live` keeps
  the same two reads. `Context` is not `Clone`: the gRPC router hands a method the
  gate's `Context::seed()` (request id, principal, authorizer, labels; no extensions) to
  make another; a field added to `Context` must be decided on in `seed`.
- **JSON Patch needs two conventions from a resource**: its PUT accepts the GET
  representation (no `deny_unknown_fields`), and reads it through `jenny_rest::Body`,
  which refuses ignored fields a patch changed. `accept_json_patch()` must precede
  `mount()`. A patch is JSON only: its GET is read as JSON whatever the client accepts.
- **`Body` negotiates its response through a task-local** (`body::ACCEPTED`) that the
  middleware every `Routes` group installs fills from `Accept`; a `Body` returned
  outside a group is always JSON, and a `Problem` is always JSON. With `protobuf`, a
  body must be a message (`Wire`), so lists and ids are wrapper DTOs; test bodies in
  `jenny-rest` derive prost's `Message` (a dev-dependency) to work in both states.

- **gRPC is routed by `content-type` ahead of every REST layer** (`jenny-server`'s
  `grpc::steer`), so a call gets the gRPC adapter's span, request id and metrics, never
  the HTTP ones too; the extensions both read (`ConnectInfo`, `ClientCertificate`,
  `ForwardedClientCertificates`) are added outside the steer. A new layer that must
  see gRPC goes outside it as well. tonic answers an oversized message `OUT_OF_RANGE`;
  jenny checks each length prefix in a body wrapper first (`RESOURCE_EXHAUSTED`), since
  tonic turns a body error that is a `Status` into that status.
- **A gRPC service's messages are registered in its `ProtoContract` by hand**; mounting
  adds only the service, and fails on a type the contract does not hold. The example's
  and a scaffolded project's committed `.proto` hold the services, so their contract
  test runs with `grpc`; the example checks its REST messages one by one without it. A
  scaffolded project's starter `.proto` comes from `cargo-jenny`'s `proto::starter`,
  which mirrors the templates' DTO doc comments: change both together.

- **Fuzz targets are functions in a crate's hidden `fuzzing` module** (`#[cfg(any(test,
  fuzzing))]`, ADR-036): one per parser of client bytes, asserting its invariants by
  panicking, called by `proptest` tests beside it and by `cargo-fuzz` (`--cfg fuzzing`).
  A new target gets a row in ADR-036's table. Integration tests cannot see the module,
  nor can another crate's tests. Default case counts keep `just test-all` within about
  30 s more; `PROPTEST_CASES=10000 cargo test -p <crate> --all-features fuzzing` goes
  deep. Shrunk failures are committed under `proptest-regressions/`, except a finding:
  stop, report it to the maintainer privately, never push its input, and fix it in a
  pull request of its own (ADR-036, "Handling a finding"). The libFuzzer targets live in
  `fuzz/`, a `cargo-fuzz` crate outside the workspace (its own `[workspace]`): one
  `fuzz_targets/<crate>_<module>_<function>.rs` per table row's function, calling it and
  nothing else, its input built through `arbitrary` in `fuzz/src/` inside the function's
  documented domain (a crash outside it is a harness bug, not a finding). `jenny-core`'s
  `tests/fuzz_targets.rs` keeps the table, the functions and the targets in step. A seed
  is `seed:` plus a test vector where the input type has a raw form; `just fuzz-seeds`
  writes them. The modules' dev-dependencies are repeated under
  `[target.'cfg(fuzzing)'.dependencies]` for `cargo-fuzz`. The nightly workflow is
  `.github/workflows/fuzz.yml`; its crash artifacts are private, and a crash follows the
  same finding procedure.

- **The dependency tree has a policy: `deny.toml`** (`just deny`, the CI `deny` job, and
  the daily `advisories` workflow on `main`). Every exception in it (an advisory
  `ignore`, a licence `exceptions` entry, a duplicate `skip`) carries its reason;
  revisit an ignore when its crate is updated. A new dependency's licence must be on
  the `allow` list, or the pull request says why it is added. Dev-dependencies are
  licence-checked too (`include-dev`). A committed `[patch]` fails: a git one in
  cargo-deny's sources check, a path one in `scripts/check-registry-sources.sh`, which
  `just deny` runs after it, because cargo-deny skips crates without a source.

## topmesys

`../topmesys` is the sibling repo providing the in-process broker; jenny uses the
published crate. To develop both at once, add `[patch.crates-io] topmesys = { path =
"../topmesys" }` to the root `Cargo.toml` temporarily. Never commit it: CI has no sibling
checkout, and generated projects (`just test-cli*`) depend on jenny by path and do not
see the patch, so they still resolve the published topmesys. A topmesys release must
happen before jenny can depend on it.

## Releasing and commits

Conventional commits, one change per commit, and a breaking change needs `!` in the
header or a `BREAKING CHANGE:` footer: release-plz reads only the first line. Pushing to
`main` updates the release PR; merging it publishes, once a reviewer approves the
`release` environment. Never run `cargo publish`,
`cargo yank` or `cargo owner` (the project settings deny them); use `just package` to
check publishability. Details: `RELEASING.md`. Every workspace crate needs a `README.md`
and a `readme` key in its manifest (crates.io's page for it); `crates/jenny`'s
`tests/crate_readmes.rs` enforces it for each member of the root `Cargo.toml`.

## Known gaps (not yet built, recorded in ADRs)

Planned features are ADR stubs with status `Proposed` (ADR-028 to
030, and ADR-035: QUIC, HTTP/3 and WebTransport); ADR-022 is Accepted, its event feed built by #51, its NATS source by #109 and SSE with the shared runtime by #52, WebSocket by #53, the live resource over SSE by #54, and gRPC by #110 (implemented); ADR-021 is Accepted and implemented (#16–#18: the derive and contract, `Body<T>`, `jenny-grpc` with `cargo jenny proto`); ADR-027 and ADR-034 are Accepted and built by #31–#36 (ADR-027's platform chart is deferred);
ADR-024 is Accepted and implemented (#38–#42); ADR-025 is Accepted, its policy reload built by #44, scopes and memberships by #45, delegation through templates by #46, merging by #47 (implemented; free-form delegated policies deferred); all are indexed in the README's Roadmap with the order agreed. Gaps in what is built:

JSON Merge Patch and PATCH in
the OpenAPI document (ADR-014), a `StoreExt` builder for removals with events and `LISTEN/NOTIFY` for relays (ADR-016), a `migrations/`
directory in the scaffold (ADR-015), MongoDB (deferred, ADR-013), graph writes committed with the outbox (ADR-019), Azure/GCS, streaming and multipart blobs, signed URLs with conditions, conditional blob writes jenny provides itself whatever the backend (ADR-018), watching a NATS bucket and per-key time-to-live (ADR-017), rotating NATS secrets set as values and files a `nats_options` hook reads (ADR-031), `cargo jenny new --manifest`,
cursor pagination, metric exemplars (the OTel SDK has none yet), a pool's pending-connection count (sqlx 0.9 has none), push-based invalidation of the signed-key
revocation list, re-verifying a forwarded client certificate's chain, OCSP stapling and
ACME, machine certificates minting keys, and reloading `security.certificates.user_issuers` (ADR-023).
