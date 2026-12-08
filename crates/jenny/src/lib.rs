//! jenny — a pragmatic hexagonal webservice framework for Rust.
//!
//! The dependency rule is the whole design: **dependencies point inward**. The domain
//! depends on nothing external, infrastructure depends on the domain, never the
//! reverse. jenny's job is to make the inward-pointing version the easy one to write.
//!
//! ### Where things live
//!
//! The facade mirrors the rings, so an import says which ring it belongs to:
//!
//! | Path | Ring | Contents |
//! |---|---|---|
//! | [`jenny::domain`](domain) | the hexagon | [`Aggregate`], [`DomainError`], [`DomainEvent`], [`Changes`], [`Validate`], [`Principal`], [`Profile`](domain::Profile), [`Scope`](domain::Scope) and [`Membership`](domain::Membership) with their events (merging: [`ScopesMerged`](domain::ScopesMerged)), [`PolicyLink`](domain::PolicyLink) with its events, [`Urn`] |
//! | [`jenny::port`](port) | the boundary | [`Store`], [`Blobs`](port::Blobs), [`Events`] with [`Headers`](port::Headers)/[`Enrich`](port::Enrich) ([`Caller`](port::Caller), [`Source`](port::Source), [`TraceContext`](port::TraceContext)), [`Context`] (with [`ContextSeed`](port::ContextSeed)) and its inbound extensions ([`InboundEvent`](port::InboundEvent), [`EventCaller`](port::EventCaller)), [`EventPublisher`], [`Authenticator`], [`Authorizer`], [`Lease`] with its [`TaskLease`], [`Profiles`](port::Profiles) with [`StoreProfiles`](port::StoreProfiles) over any store, [`Scopes`](port::Scopes) with [`StoreScopes`](port::StoreScopes) over any two, [`ScopePolicies`](port::ScopePolicies), [`PolicyLinks`](port::PolicyLinks) with [`StorePolicyLinks`](port::StorePolicyLinks) over any store, [`DelegableTemplates`](port::DelegableTemplates), the event feed streams follow ([`EventFeed`], [`FeedRequest`], [`FeedFilter`], [`Feed`], [`FeedItem`], with [`ScopeTree`], [`ExactScopes`], [`ScopesStale`]; ADR-022) and [`CredentialExpiry`] |
//! | [`jenny::scopes`](scopes) | use cases | [`ScopeAdmin`](scopes::ScopeAdmin): create, nest, merge, delete scopes and manage their members, each asking Cedar (ADR-025) |
//! | [`jenny::delegation`](delegation) | use cases | [`Delegation`](delegation::Delegation): link delegable Cedar templates within a scope, unlink and list them, each asking Cedar (ADR-025) |
//! | [`jenny::rest`](rest) | driving adapter | [`RestAdapter`](rest::RestAdapter) (plain or JSON Patch mode), [`Routes`](rest::Routes) (with `streams`, [`Routes::events`](rest::Routes::events) and [`Routes::changes`](rest::Routes::changes): Server-Sent Events; with `websocket`, [`Routes::socket`](rest::Routes::socket) and [`jenny::rest::socket`](rest::socket): WebSocket), [`Body`](rest::Body) (JSON, and `application/protobuf` with `protobuf`, by `Content-Type` and `Accept`), [`Problem`](rest::Problem), [`Versioned`](rest::Versioned)/[`IfMatch`](rest::IfMatch), auth layers (an `Authorization` header, else a forwarded or verified client certificate, [`security::ForwardedClientCertificates`](rest::security::ForwardedClientCertificates), lifted by [`jenny::credentials`](credentials)) — axum/tower |
//! | [`jenny::grpc`](grpc) | driving adapter | with `grpc`: [`GrpcRoutes`](grpc::GrpcRoutes) (unary and server-streaming methods over the same DTOs; every server stream ends at its credential's expiry, and with `streams` counts against `server.streams`' limits; with `streams`, [`GrpcRoutes::events`](grpc::GrpcRoutes::events) and [`GrpcRoutes::live`](grpc::GrpcRoutes::live) and their messages, [`jenny::grpc::streams`](grpc::streams)), [`GrpcAdapter`](grpc::GrpcAdapter) (services under the REST resource names), [`GrpcError`](grpc::GrpcError)/[`GrpcResult`](grpc::GrpcResult) ([`DomainError`] → `Status`), [`listing`](grpc::listing), `security::{Authentication, Authorization}` (the core credential lifting, Cedar on `/<service>/<method>`), health and reflection — tonic, no generated code (ADR-021) |
//! | [`jenny::messaging`](messaging) | both sides | [`EventBus`](messaging::EventBus) (driven), [`MessagingAdapter`](messaging::MessagingAdapter) with [`inbound`](messaging::inbound) handlers and [`consumer::JetStreamConsumer`](messaging::consumer::JetStreamConsumer) (driving), [`kv::Nats`](messaging::kv::Nats) connection (TLS, credentials) with its [`kv::NatsKv`](messaging::kv::NatsKv) store, [`lease::NatsLease`](messaging::lease::NatsLease) and [`NatsGateway`](messaging::nats::NatsGateway), [`StreamHub`] (the event feed on the in-process bus or, across replicas, on what the gateway forwards to NATS, ADR-022) |
//! | [`jenny::objects`](objects) | driven adapter | [`ObjectBlobs`](objects::ObjectBlobs) over S3 and compatibles, files or memory; [`ObjectsConfig`](objects::ObjectsConfig) |
//! | [`jenny::persistence`](persistence) | driven adapter | Postgres/sqlx: [`Postgres`](persistence::Postgres), [`PgDocuments`](persistence::PgDocuments), [`PgTable`](persistence::PgTable), [`PgLease`](persistence::PgLease), [`OutboxRelay`](persistence::OutboxRelay), criteria to SQL, [`QueryFormat`](persistence::QueryFormat), [`DatabaseCheck`](persistence::health::DatabaseCheck); with `graph`, Apache AGE's [`Graph`](persistence::Graph) |
//! | [`jenny::security`](security) | driven adapter | JWT, hashed and signed API-key and client-certificate authentication (users' certificates from listed CAs through [`security::CertificateUsers`]), the revocation list of signed keys over a [`Store`], the key-algorithm policy, Cedar authorization (with a credential's scopes enforced; policies, templates, schema and entities from a [`PolicySource`](security::PolicySource) such as [`PolicyFiles`](security::PolicyFiles), swapped atomically on reload; stored scopes and memberships as entity parents, [`with_scopes`](security::CedarAuthorizer::with_scopes), failing closed past `max_staleness`; `@delegable` templates linked within a scope, [`with_policy_links`](security::CedarAuthorizer::with_policy_links); adapter schema fragments, [`with_schema_fragment`](security::CedarAuthorizer::with_schema_fragment)), the identity attribute schema ([`security::identity`]: [`IdentitySchema`](security::IdentitySchema), [`IdentityAuthenticator`](security::IdentityAuthenticator), generated Cedar `User` and `Certificate` types), stored profiles ([`security::profiles`]: [`CachedProfiles`](security::CachedProfiles), the [`UserProfiles`](security::UserProfiles) use cases), `userinfo` and token introspection of opaque tokens ([`security::userinfo`], [`security::authentication::introspection`]) |
//! | [`jenny::task`](task) | driving adapter | the clock: [`Task`](task::Task), [`ScheduledTask`](task::ScheduledTask) ([`per_replica`](task::ScheduledTask::per_replica)), [`TaskScheduler`](task::TaskScheduler) ([`with_lease`](task::TaskScheduler::with_lease)) |
//! | [`jenny::memory`](memory) | driven adapter | [`Memory`](memory::Memory), an in-memory [`Store`]; [`MemoryBlobs`](memory::MemoryBlobs), in-memory [`Blobs`](port::Blobs); [`MemoryLease`](memory::MemoryLease), an in-memory [`Lease`]; [`MemoryFeed`], an in-memory [`EventFeed`]; and [`Queryable`](memory::Queryable), the criteria evaluator it shares with the NATS store |
//! | [`jenny::metrics`](metrics) | everywhere | counters, histograms, up-down counters and gauges, and the [`MetricsRecorder`](metrics::MetricsRecorder) hook |
//! | [`jenny::trace`](trace) | adapters, composition root | the W3C trace-context propagation hook: [`continue_from`](trace::continue_from), [`inject`](trace::inject), [`link`](trace::link), [`install_trace_propagation`](trace::install_trace_propagation) |
//! | [`jenny::proto`](proto) | inbound adapters, tests | with `protobuf`: [`ProtoMessage`](proto::ProtoMessage), [`ProtoEnum`](proto::ProtoEnum), the descriptors, and [`ProtoContract`](proto::ProtoContract), which renders a package's `.proto` and checks it against the committed one, and [`proto::json`], the serde helpers for bytes and 64-bit fields (ADR-021) |
//! | [`jenny::testing`](testing) | tests | [`RecordedEvents`](testing::RecordedEvents), a backend's round trips for scopes and policy links ([`testing::scopes`], [`testing::policy_links`]) and its lease contract ([`testing::lease`]), a recording metrics recorder ([`testing::metrics`]), and an event feed's contract (`testing::feed`) |
//! | [`jenny::streams`](streams) | driving adapters, composition root | what every stream shares (ADR-022): [`EventStream`](streams::EventStream) (the kinds, a resource, a scope or unscoped, and the feed), [`LiveResource`](streams::LiveResource) (one resource's patches from a version on), [`authorize_subscription`](streams::authorize_subscription) (Cedar's `subscribe`), [`StreamLimits`](streams::StreamLimits), [`until_expiry`](streams::until_expiry), [`StreamRuntime`](streams::StreamRuntime); served as SSE by [`jenny::rest`](rest)'s [`Routes::events`](rest::Routes::events) and [`Routes::changes`](rest::Routes::changes) with `streams`, over WebSocket by [`Routes::socket`](rest::Routes::socket) with `websocket`, and as gRPC server streams by [`jenny::grpc`](grpc)'s [`GrpcRoutes::events`](grpc::GrpcRoutes::events) and [`GrpcRoutes::live`](grpc::GrpcRoutes::live) with `streams` and `grpc` |
//! | [`jenny::credentials`](credentials) | driving adapters | lifting credentials from any protocol's headers: [`lift`](credentials::lift), [`Connection`](credentials::Connection), [`Refusal`](credentials::Refusal), [`ForwardedClientCertificates`](credentials::ForwardedClientCertificates) (ADR-021, ADR-023) |
//! | [`jenny::server`](server) | composition root | the [`JennyServer`](server::JennyServer) runtime (with `messaging`, [`JennyServer::feed`](server::JennyServer::feed): the stream hub on the source `server.streams` names ([`StreamsConfig`](server::StreamsConfig): the bus, or NATS across replicas; with `streams`, the heartbeat, the open-stream limits and each stream's queue), matching scopes through `security.policies`; with `streams` and `security`, [`JennyServer::stream_resource_kinds`](server::JennyServer::stream_resource_kinds) for the `subscribe` action it merges into the policies' schema), with `grpc` [`register_grpc`](server::JennyServer::register_grpc), `server.grpc` ([`GrpcConfig`](server::GrpcConfig)) and the `grpc_health`/`grpc_reflection` groups; and [`jenny::server::telemetry`](server::telemetry) (logs, traces, metrics); with `security`, [`jenny::server::keys`](server::keys) (`keys mint` and `keys revoke`, the JWKS, mint and revoke endpoints); [`jenny::server::tls`](server::tls) (`server.tls`: HTTPS, client certificates); `server.forwarded_client_cert` ([`ForwardedClientCertConfig`](server::ForwardedClientCertConfig): certificates forwarded by trusted proxies); with `security`, `security.certificates` ([`CertificatesConfig`](server::CertificatesConfig), [`JennyServer::certificates`](server::JennyServer::certificates): the CAs whose client certificates are users'); with `security`, `security.identity.attributes` ([`JennyServer::identity_schema`](server::JennyServer::identity_schema), [`identity_authenticator`](server::JennyServer::identity_authenticator)), `security.identity.userinfo`/`introspection` ([`JennyServer::introspection`](server::JennyServer::introspection)) stored profiles ([`with_profiles`](server::JennyServer::with_profiles), [`user_profiles`](server::JennyServer::user_profiles), [`jenny::server::profile`](server::profile): `GET`/`PATCH <framework_path>/me/profile`), Cedar policies from `security.policies` ([`JennyServer::policies`](server::JennyServer::policies)), loaded at startup and reloaded until shutdown, and stored scopes ([`with_scopes`](server::JennyServer::with_scopes) or `security.scopes`, [`scope_admin`](server::JennyServer::scope_admin), [`jenny::server::scopes`](server::scopes): the `scopes` endpoint group under `<framework_path>/scopes`, the `scopes` readiness check), and policy links beside them ([`with_policy_links`](server::JennyServer::with_policy_links), [`policy_delegation`](server::JennyServer::policy_delegation), `<framework_path>/scopes/{id}/links`) |
//!
//! The most-used items are also re-exported flat, so ordinary application code reads
//! `use jenny::{Context, DomainResult, Events, Store, StoreExt};`.
//!
//! ### An application layer in one screen
//!
//! ```ignore
//! #[derive(Clone)]
//! pub struct Notes {
//!     notes: Arc<dyn Store<Note>>,
//!     events: Events,
//! }
//!
//! #[jenny::use_cases]                     // a span and a measurement per method
//! impl Notes {
//!     pub async fn archive(&self, id: NoteId, cx: &Context) -> DomainResult<()> {
//!         self.notes
//!             .change(&id, Note::archive)       // load, change, save with a version check
//!             .raising(&self.events, cx)        // and publish what it raised, with the write
//!             .await?;
//!         Ok(())
//!     }
//! }
//! ```
//!
//! ### A service in one picture
//!
//! ```text
//!   HTTP ─┐
//!   gRPC ─┼─▶ adapter/inbound ──▶ use case ──▶ domain
//!   bus  ─┤     (DTO -> command)      │          (entities, rules, events)
//!   cron ─┘                           │
//!                                     ▼
//!                              outbound ports
//!                        store · event publisher · storage
//!                                     │
//!                            adapter/outbound
//!                     postgres · eventbus · object store
//! ```
//!
//! ### Feature flags
//!
//! | Feature | Enables |
//! |---|---|
//! | `rest` | the axum driving adapter |
//! | `server` | the runtime and composition root (implies `rest`) |
//! | `messaging` | the event bus, the NATS gateway, the NATS key-value store and the NATS lease; with `server`, one connection from `messaging.nats` (TLS, mTLS, `.creds`, NKey, password or token) |
//! | `streams` | event streams over the feed (ADR-022): with `rest`, [`Routes::events`](rest::Routes::events) serves Server-Sent Events, and [`Routes::changes`](rest::Routes::changes) a live resource; with `grpc`, [`GrpcRoutes::events`](grpc::GrpcRoutes::events) and [`GrpcRoutes::live`](grpc::GrpcRoutes::live) as server-streaming methods; with `server`, `server.streams` sets their limits (and every gRPC server stream's), and the listeners closing ends them (implies `messaging`) |
//! | `websocket` | WebSocket routes (ADR-022): with `rest`, [`Routes::socket`](rest::Routes::socket) hands each client message to a handler with the handshake's [`Context`] and can stream feed events, authorized at the handshake and limited with the event streams (implies `streams`) |
//! | `persistence` | Postgres: document and table stores, the outbox, the lease, criteria to SQL; with `server`, a pool from `persistence.postgres` |
//! | `graph` | Apache AGE graphs in that Postgres, queried in Cypher, created before serving (implies `persistence`) |
//! | `objects` | blob storage — S3 and compatibles, local files, memory — behind [`Blobs`](port::Blobs); with `server`, a store from `objects` |
//! | `security` | authentication (JWT, opaque tokens through introspection, hashed and signed API keys, client certificates) and Cedar authorization; with `server`, signing keys from `security.signed_keys`, their JWKS, the mint and revoke endpoints, the `keys mint` and `keys revoke` subcommands, a revocation list in memory, Postgres or NATS, the identity attribute schema from `security.identity.attributes`, `userinfo` and introspection from `security.identity`, stored profiles with their `/me/profile` endpoint, Cedar policy files from `security.policies`, reloaded without a restart, and stored scopes and policy links from `security.scopes` with their endpoints |
//! | `openapi` | OpenAPI schemas for the REST wire types |
//! | `protobuf` | `#[derive(Dto)]` also makes a protobuf message, [`jenny::proto`](proto) renders the `.proto` and checks it against a committed copy, and with `rest`, [`jenny::rest::Body`](rest::Body) also reads and writes binary protobuf (ADR-021) |
//! | `grpc` | the gRPC driving adapter, served by the runtime beside REST (by `content-type`) or on `server.grpc.address`, with `grpc.health.v1` and reflection as endpoint groups (implies `protobuf` and `server`; ADR-021) |
//! | `swagger-ui` | a browsable Swagger UI, assets compiled in (implies `openapi`); served once `server.endpoints.swagger.enabled` is set |
//! | `telemetry-otlp` / `telemetry-prometheus` | telemetry backends (imply `server`); logs reach Loki over OTLP |
//! | `full` | every adapter and the runtime |

#![forbid(unsafe_code)]

/// One set of field constraints on a DTO, struct or enum; a `Validate` impl, with the
/// `openapi` feature a `utoipa::ToSchema`, and with `protobuf` a `prost::Message` and
/// its descriptor (ADR-021) out of it.
///
/// Deliberately for adapter DTOs only. See the derive's own documentation for why the
/// domain keeps smart constructors instead.
pub use jenny_macros::Dto;

/// `impl Aggregate` from the identity field. See the [`Aggregate`] trait.
pub use jenny_macros::Aggregate;

/// `impl DomainEvent` with a name derived from the type. See the [`DomainEvent`]
/// trait.
pub use jenny_macros::DomainEvent;

/// A span and a `jenny.usecase.duration` measurement for every `pub async fn` in an
/// `impl` block. See [`jenny::port::use_case`](port::use_case).
pub use jenny_macros::use_cases;

#[doc(inline)]
pub use jenny_core::service_version;

/// Your crate's name and version, expanded where you write it.
///
/// ```
/// // A doc test is a crate of its own, built from this package: `jenny`, not `jenny-core`.
/// let service = jenny::service!();
/// assert_eq!(service.name, env!("CARGO_PKG_NAME"));
/// assert_eq!(service.name, "jenny");
/// ```
#[doc(inline)]
pub use jenny_core::{Service, service};

// The rings, as modules.
pub use jenny_core::credentials;
pub use jenny_core::delegation;
pub use jenny_core::domain;
pub use jenny_core::memory;
pub use jenny_core::metrics;
pub use jenny_core::port;
#[cfg(feature = "protobuf")]
pub use jenny_core::proto;
pub use jenny_core::scopes;
pub use jenny_core::streams;
pub use jenny_core::task;
pub use jenny_core::testing;
pub use jenny_core::trace;

// The everyday vocabulary, flattened.
#[doc(no_inline)]
pub use jenny_core::domain::{
    Aggregate, AuthenticationError, AuthorizationError, Changes, ClientCertificate,
    CredentialDescriptor, CredentialKind, Credentials, Criteria, DomainError, DomainEvent,
    DomainResult, Label, Principal, PrincipalBuilder, PrincipalKind, Urn, Validate,
    ValidationErrors, ValidationIssue,
};
#[doc(no_inline)]
pub use jenny_core::memory::MemoryFeed;
#[doc(no_inline)]
pub use jenny_core::port::{
    AccessRequest, Authenticator, Authorizer, Changed, Context, CredentialExpiry, EventEnvelope,
    EventFeed, EventPublisher, Events, ExactScopes, Feed, FeedFilter, FeedItem, FeedRequest, Lease,
    Loaded, PublishError, Resource, ScopeTree, ScopesStale, Store, StoreExt, TaskLease, Version,
};
#[cfg(feature = "messaging")]
#[doc(no_inline)]
pub use jenny_messaging::StreamHub;

// Adapters and the runtime, behind their features. Inlined, so docs.rs shows them as
// modules of the facade rather than links out of it.
#[cfg(feature = "grpc")]
#[doc(inline)]
pub use jenny_grpc as grpc;
#[cfg(feature = "messaging")]
#[doc(inline)]
pub use jenny_messaging as messaging;
#[cfg(feature = "objects")]
#[doc(inline)]
pub use jenny_objects as objects;
#[cfg(feature = "persistence")]
#[doc(inline)]
pub use jenny_persistence as persistence;
#[cfg(feature = "rest")]
#[doc(inline)]
pub use jenny_rest as rest;
#[cfg(feature = "security")]
#[doc(inline)]
pub use jenny_security as security;
#[cfg(feature = "server")]
#[doc(inline)]
pub use jenny_server as server;
