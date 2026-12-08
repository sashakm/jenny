//! The runtime a jenny service boots through — and the only place that knows every
//! layer.
//!
//! [`JennyServer`] is the composition root. It is deliberately the one crate allowed
//! to depend on everything: it reads configuration, brings telemetry up, constructs
//! concrete driven adapters, hands them to use cases, hands those to driving adapters,
//! and hosts the lot on one axum server (up to three listeners: `server.management`, and with `grpc`, `server.grpc.address`). Every other crate points inward; this
//! one closes the circle.
//!
//! ### What the runtime brings
//!
//! - **Configuration** — YAML, then environment, then CLI ([`ServerConfig`], [`ConfigSource`]).
//! - **Telemetry** — logs, traces and metrics initialised before anything else runs
//!   ([`telemetry`]). It lives here rather than in `jenny-core`, because only the
//!   composition root starts exporters, and the domain should not compile OpenTelemetry.
//! - **Health** — `<framework_path>/health/live`, `…/ready`, `…/status`, and an opt-in
//!   public `…/public` ([`HealthCheck`]); `framework_path` defaults to `/j`.
//! - **Metrics** — `<framework_path>/metrics`, with the `telemetry-prometheus` feature.
//! - **TLS** — with `server.tls` and `server.management.tls`, HTTPS on either listener,
//!   client certificates (none, optional, required; CRLs) put into each request's
//!   extensions, and the files reloaded when they change ([`tls`]).
//! - **A management listener** — with `server.management.address`, the framework's
//!   endpoints move to a port of their own at the same paths, and the API's port
//!   answers them with 404, all but the groups end users and other services call: `jwks`,
//!   `keys`, `profile` and `scopes`. Each group (probes, status, metrics, OpenAPI, Swagger, public
//!   status, and with `security` the JWKS, minting, the caller's profile and scope management) is switched on or off, placed and given a path under
//!   `server.endpoints` ([`EndpointsConfig`]); probes and scrapes are not access-logged by
//!   default (ADR-020).
//! - **Signed API keys** — with `security`, signing keys from `security.signed_keys`,
//!   checked at startup (`JennyServer::signed_keys`), their JWKS, minting over HTTP behind
//!   `JennyServer::with_authenticator`, the `keys mint` subcommand, and with
//!   `security.signed_keys.revocation` a revocation list in memory, Postgres or NATS,
//!   refreshed on an interval, `DELETE …/keys/{jti}` and `keys revoke` (`keys`, ADR-023).
//! - **Identity attributes** — with `security`, the attribute schema from
//!   `security.identity.attributes`, checked at startup (`JennyServer::identity_schema`),
//!   and `JennyServer::identity_authenticator`, which resolves principals through it
//!   (ADR-024); stored profiles from `JennyServer::with_profiles`, cached per principal
//!   (`security.identity.profiles`), read and set by their users at
//!   `<framework_path>/me/profile` (`profile`) and by admins through
//!   `JennyServer::user_profiles`; the identity provider's `userinfo` for `userinfo`
//!   sources (`security.identity.userinfo`) and its token introspection for opaque
//!   tokens (`security.identity.introspection`, `JennyServer::introspection`), each with
//!   a timeout and a per-token cache.
//!   Client certificates from `security.certificates` (`JennyServer::certificates`):
//!   the field that names a machine certificate, and `user_issuers`, the CAs whose
//!   certificates are users' (ADR-023 Decisions 6), read at startup.
//! - **Stored scopes** — with `security`, scopes and memberships (ADR-025) from
//!   `JennyServer::with_scopes` or `security.scopes.store` (memory, the Postgres tables
//!   `jenny_scopes`/`jenny_scope_memberships`, the NATS buckets
//!   `<namespace>-scopes`/`<namespace>-scope-memberships`), attached to
//!   `JennyServer::policies`, loaded in `bind` and re-read every `refresh_interval`, with
//!   the `scopes` readiness check, `JennyServer::scope_admin`, and the `scopes` endpoint
//!   group ([`scopes`]). Policy links of delegable Cedar templates live beside them
//!   (`jenny_policy_links`, `<namespace>-policy-links`, or `JennyServer::with_policy_links`
//!   after `with_scopes`), with `JennyServer::policy_delegation` and the link routes under
//!   `<framework_path>/scopes/{id}/links`. `<framework_path>/scopes/{id}/merge` merges a
//!   scope into another (`ScopeAdmin::merge`).
//! - **Scheduling** — [`ScheduledTask`](jenny_core::task::ScheduledTask)s driven in the
//!   background, each run as `System[<service_name>/tasks]` with the
//!   [authorizer](JennyServer::with_authorizer) (ADR-033); with `tasks.lease`, each slot
//!   on one replica only (a memory, Postgres or NATS lease), and
//!   [`JennyServer::lease`] for leader election of your own (ADR-029).
//! - **Inbound events** — with `messaging`, typed handlers on the bus
//!   ([`JennyServer::handle`]) and on JetStream (a `MessagingAdapter` with `.on(…)`, given
//!   to [`JennyServer::register_messaging`]: one durable consumer per adapter, ack, nak
//!   with backoff, term and dead letters from `messaging.inbound`), run as
//!   `System[<service_name>/events]` unless configured to run as the event's caller.
//! - **Postgres** — with the `persistence` feature, a pool from `persistence.postgres`
//!   ([`JennyServer::postgres`]), migrated, its document tables (and, with jenny's
//!   `graph` feature, its AGE graphs) created and its readiness checked before the
//!   socket is bound; with `outbox: true`, the relay that
//!   forwards committed events to the bus, until shutdown.
//! - **NATS** — with `messaging`, one connection from `messaging.nats`
//!   ([`JennyServer::nats`]): plain, TLS or mTLS, with `.creds`, an NKey, a user and
//!   password or a token, adjusted by [`JennyServer::nats_options`]. Whenever a URL is
//!   configured it connects before the socket is bound, opens the key-value buckets and
//!   checks its readiness; a rotated certificate or `.creds` file reconnects it.
//! - **Event streams** — with `streams`, the stream hub ([`JennyServer::feed`]) on the
//!   source `server.streams.source` names, and `server.streams`' heartbeat, limits and
//!   queue for every [`jenny_rest::Routes::events`], [`Routes::changes`](jenny_rest::Routes::changes) and [`Routes::socket`](jenny_rest::Routes::socket) route; streams end when the listeners
//!   close, and Cedar's `subscribe` is merged into the policies' schema
//!   ([`JennyServer::stream_resource_kinds`], ADR-022). With `source: bus` (the default),
//!   a stream sees only its own replica's events.
//! - **An object store** — with `objects`, blobs from `objects.url`
//!   ([`JennyServer::objects`]), its bucket's readiness checked.
//! - **Hosting** — every registered adapter merged into one router, with graceful
//!   shutdown: the API drains first, and the management listener closes last.
//!
//! ### No injection container
//!
//! [`ServerContext`] hands applications their configuration section and any shared
//! resources during wiring, and then gets out of the way. After `main` returns, use
//! cases own their `Arc`s outright — there is no registry to look things up in at
//! runtime, because a dependency graph you can read top-to-bottom in one function is
//! worth more than one you have to trace through a container.
//!
//! ```no_run
//! use jenny_server::JennyServer;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     JennyServer::from_args(jenny_core::service!())?.run().await
//! }
//! ```

// The unit tests set environment variables, which is `unsafe` since edition 2024;
// `forbid` cannot be lifted for them, so it holds for every build but the tests'.
#![cfg_attr(not(test), forbid(unsafe_code))]

mod config;
mod context;
mod endpoints;
#[cfg(feature = "grpc")]
mod grpc;
mod health;
#[cfg(feature = "security")]
pub mod keys;
#[cfg(feature = "telemetry-prometheus")]
mod metrics;
#[cfg(feature = "openapi")]
mod openapi;
#[cfg(feature = "security")]
pub mod profile;
#[cfg(feature = "security")]
pub mod scopes;
mod server;
pub mod telemetry;
pub mod tls;

#[cfg(feature = "grpc")]
#[doc(inline)]
pub use config::GrpcConfig;
#[cfg(feature = "persistence")]
#[doc(inline)]
pub use config::PersistenceConfig;
pub use config::{
    BasicAuthConfig, ConfigSource, DEFAULT_BODY_LIMIT, DEFAULT_CONFIG_PATH, DEFAULT_ENV_PREFIX,
    DEFAULT_EVENT_BUFFER, DEFAULT_FRAMEWORK_PATH, DEFAULT_LEASE_TTL_SECONDS,
    DEFAULT_SHUTDOWN_TIMEOUT_SECONDS, EndpointConfig, EndpointsConfig, EventHeadersConfig,
    EventsConfig, ForwardedClientCertConfig, HttpConfig, LeaseBackend, LeaseConfig, Listener,
    ManagementConfig, MessagingConfig, MetricsEndpointConfig, ServerArgs, ServerConfig,
    SystemConfig, TasksConfig,
};
#[cfg(feature = "security")]
#[doc(inline)]
pub use config::{CertificatesConfig, IdentityConfig, SecurityConfig};
#[cfg(feature = "messaging")]
#[doc(inline)]
pub use config::{StreamSource, StreamsConfig};
pub use context::ServerContext;
pub use health::{CheckReport, FRAMEWORK_VERSION, HealthCheck, HealthRegistry, Reachable};
#[cfg(feature = "telemetry-prometheus")]
pub use metrics::metrics_handler;
pub use server::{JennyServer, ServerHandle, ServerParts};
pub use tls::{ClientAuth, TlsConfig};
