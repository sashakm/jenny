//! Configuration: CLI arguments, layered loading, and the sections the framework reads.
//!
//! Three layers, each overriding the one before:
//!
//! 1. a YAML file (`--config-path`, defaulting to `config.yaml` when it exists),
//! 2. environment variables prefixed `JENNY__`, using `__` as the section separator —
//!    `JENNY__SERVER__ADDRESS=[::]:9000` sets `server.address`,
//! 3. CLI arguments (`--address`, `--debug`).
//!
//! That order is the deployment order: a file for defaults you commit, environment
//! variables for what differs per environment, flags for what differs per run.
//!
//! The framework reads the sections it owns — `service_name`, `service_version`,
//! `system`, `tasks`, `server`, `telemetry`, and `messaging`, `persistence`,
//! `objects` and `security` when those features are on. Everything else passes
//! through untyped, so it imposes no schema on your configuration: an adapter
//! deserialises its own `applications.<name>` section into whatever type it likes, via
//! [`ServerContext::app_section`](crate::ServerContext::app_section).
//!
//! ```yaml
//! service_name: my-service    # defaults to the package name `jenny::service!()` read
//! service_version: "1.2.3"    # defaults to the package version
//! system:
//!   roles: [Maintenance]      # what tasks and event handlers hold, as System[…]
//! tasks:
//!   lease:                    # optional: each slot of a scheduled task on one replica
//!     backend: postgres       # memory | postgres | nats
//!     ttl: 30                 # seconds; must exceed the clock skew between replicas
//! server:
//!   address: "[::]:8000"
//!   api_path: /api        # where REST adapters mount
//!   framework_path: /j    # the default prefix of health, metrics and OpenAPI
//!   shutdown_delay_seconds: 5     # keep serving, reported not ready, before closing
//!   shutdown_timeout_seconds: 30  # then wait at most this long for in-flight requests
//!   tls:                  # optional: HTTPS, and client certificates (see jenny_server::tls)
//!     cert: /etc/tls/tls.crt
//!     key: /etc/tls/tls.key
//!     client_ca: /etc/tls/ca.crt
//!     client_auth: optional        # none | optional | required
//!   management:           # optional: the framework's endpoints on a port of their own
//!     address: "[::]:8081"
//!     tls: { cert: /etc/tls/tls.crt, key: /etc/tls/tls.key }   # its own, if any
//!   endpoints:            # per group: enabled, listener (api | management | grpc), path, log_requests
//!   # grpc: { address: "[::]:50051", tls: {…}, max_message_size: 4194304 }   # with `grpc`
//!     metrics:
//!       auth:             # optional; omit to leave the scrape endpoint open
//!         username: prometheus
//!         password: s3cret
//!     swagger: { enabled: true }   # off by default; follows `openapi`
//!     public_status: { enabled: true, listener: api, path: /status }
//!   streams:              # with `messaging` (StreamsConfig): event streams, ADR-022
//!     heartbeat_seconds: 15       # an SSE comment line, or a WebSocket ping
//!     max_per_instance: 1000      # open streams; past either limit, 429
//!     max_per_principal: 10
//!     queue: 64                   # events held per stream; one that falls behind ends
//!     source: bus         # the default; or { nats: { stream: NOTES } }
//! telemetry:
//!   logs:                       # service_name and service_version default to the above
//!     stdout: { format: pretty, level: info }   # pretty | compact | json; RUST_LOG wins
//!     otlp: { level: debug }      # log records and spans exported over OTLP
//!   otlp:                         # with telemetry-otlp
//!     endpoint: "http://otel-collector:4317"
//!     protocol: grpc              # or http (http/protobuf, port 4318)
//!   sampling: { ratio: 1.0 }      # parent-based
//! messaging:
//!   buffer_size: 64
//!   events:
//!     headers:                # what `JennyServer::events()` writes into every event
//!       caller: true          # caller-subject, and caller-actor when delegated
//!       source: true          # source-service, source-version
//!       trace: true           # traceparent, tracestate (the default)
//!   nats:                     # one connection: key-value stores and the gateway
//!     url: tls://nats:4222    # JENNY__MESSAGING__NATS__URL
//!     tls:                    # optional; see jenny_messaging::connection
//!       cert: /etc/nats-tls/tls.crt
//!       key: /etc/nats-tls/tls.key
//!     auth:                   # optional: creds, nkey, user + password, or token
//!       creds: /etc/nats/service.creds
//!   inbound:                  # event handlers, on the bus and on JetStream
//!     principal: system       # or envelope: run as the event's caller
//!     max_deliver: 5          # on the bus: calls with an `Unavailable` event
//!     backoff: [1, 5, 30]
//!     # dead_letter: SHOP.dead
//!     subscriptions:
//!       - subject: shop.orders.created
//!         max_deliver: 10
//! persistence:
//!   postgres:
//!     url: postgres://notes:secret@db/notes   # better: JENNY__PERSISTENCE__POSTGRES__URL
//!     outbox: true
//! objects:
//!   url: s3://attachments/notes   # or file:///dir, memory://; AWS_* for credentials
//! security:                       # with jenny's `security` feature
//!   signed_keys:                  # signed API keys (ADR-023); see jenny_security's signed_key
//!     max_ttl: 30d
//!     keys:
//!       - kid: "2026-11"
//!         path: /etc/jenny-keys/2026-11.pem   # a mounted secret; never generated
//!     revocation:                 # optional: revoke single keys by `jti`
//!       store: postgres           # memory | postgres | nats
//!       refresh_interval: 30s
//!       max_staleness: 5m
//!       on_stale: closed          # or open
//!   scopes:                       # stored scopes, Cedar entity parents (ADR-025)
//!     store: postgres             # memory | postgres | nats; or JennyServer::with_scopes
//!     refresh_interval: 10s
//!     max_staleness: 5m           # then every request is a 503, and readiness fails
//!   identity:                     # opt-in (ADR-024); see jenny_security's identity
//!     attributes:                 # only these reach the principal and Cedar, plus `id`
//!       roles:
//!         type: { set: string }
//!         from: [{ claim: realm_access.roles }, { claim: groups }]
//!       email:
//!         type: string
//!         from: [{ claim: email, if: email_verified }]
//!       department:
//!         type: string
//!         from: [{ claim: dept }, { profile: department }]   # stored: JennyServer::with_profiles
//!         on_api_key: reread      # an API key reads the stored profile at use (default: snapshot)
//!       cert_emails:
//!         type: { set: string }
//!         from: [{ certificate: san_email }]   # a client certificate's field
//!       display_name:
//!         type: string
//!         user_editable: true     # only ever principal.claimed.display_name
//!     profiles:                   # the per-principal cache of stored profiles
//!       cache_ttl: 60s
//!       failure_ttl: 5s
//!     userinfo:                   # for `{ userinfo: <path> }` sources; bearer tokens only
//!       url: https://idp.example.com/oauth2/userinfo
//!       timeout: 2s
//!       failure_ttl: 5s
//!       max_cache_ttl: 1h
//!       required: false           # true: 503 rather than absent attributes
//!     introspection:              # opaque bearer tokens (RFC 7662): JennyServer::introspection
//!       url: https://idp.example.com/oauth2/introspect
//!       client_id: notes
//!       client_secret_path: /etc/jenny-idp/client-secret   # or JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET
//!       valid_audience: [notes]   # and/or valid_authorizing_parties (or skip_audience_validation: true)
//!       timeout: 2s
//!       failure_ttl: 5s
//!       max_cache_ttl: 1h
//! applications:
//!   my-notes:            # your shape, your business
//!     greeting: "hello"
//! ```

use crate::telemetry::TelemetryConfig;
use clap::Parser;
use jenny_rest::DEFAULT_API_PATH;
use serde::{Deserialize, de::DeserializeOwned};

/// Probed when `--config-path` is not given. Absent is fine; unreadable is not.
pub const DEFAULT_CONFIG_PATH: &str = "config.yaml";
/// Default environment-variable prefix.
pub const DEFAULT_ENV_PREFIX: &str = "JENNY";
/// Default maximum request body, in bytes.
///
/// Generous enough for ordinary JSON payloads, small enough that an unbounded upload
/// cannot exhaust memory before a handler ever sees it.
pub const DEFAULT_BODY_LIMIT: usize = 256 * 1024;
/// Default prefix for the framework's own endpoints.
pub const DEFAULT_FRAMEWORK_PATH: &str = "/j";
/// Default bound on draining in-flight requests at shutdown.
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECONDS: u64 = 30;
/// Default in-process event bus buffer.
pub const DEFAULT_EVENT_BUFFER: usize = 64;

/// Command-line arguments of a jenny server.
#[derive(Debug, Default, Parser)]
#[command(about = "A service built with jenny", long_about = None)]
pub struct ServerArgs {
    #[clap(
        short,
        long,
        help = "Address to listen on (overrides the config file and environment)."
    )]
    pub address: Option<String>,
    #[clap(
        short,
        long,
        help = "Emit debug-level logs on stdout (telemetry.logs.stdout.level; RUST_LOG still wins). WARNING: may expose sensitive values."
    )]
    pub debug: bool,
    #[clap(
        short,
        long,
        global = true,
        help = "Path to the configuration file (default: config.yaml, if present)."
    )]
    pub config_path: Option<String>,
    #[clap(
        short,
        long,
        global = true,
        help = "Read settings from environment variables prefixed <ENV_PREFIX>__ (default: JENNY)."
    )]
    pub env_prefix: Option<String>,
    /// Run a command instead of the service: `keys mint`, `keys revoke`. See [`Command`](crate::keys::Command).
    #[cfg(feature = "security")]
    #[command(subcommand)]
    pub command: Option<crate::keys::Command>,
}

/// The `server` section.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// Socket address to bind, e.g. `[::]:8000`. Port `0` picks a free one.
    pub address: String,
    /// Maximum accepted request body, in bytes.
    ///
    /// Enforced when a handler *reads* the body, not at the socket — a handler that
    /// ignores the body will happily answer a request that carries an oversized one.
    pub body_limit: usize,
    /// Where REST adapters mount unless they chose a path in code.
    ///
    /// See [`RestAdapter`](jenny_rest::RestAdapter) for the precedence rule: an
    /// explicit `.at(…)` wins over this.
    pub api_path: String,
    /// The prefix of the default paths of the framework's own endpoints: health,
    /// metrics, OpenAPI.
    ///
    /// Namespaced away from `api_path` so the framework can never collide with a route
    /// your service wanted. `/j` is short because it appears in every probe URL. A
    /// group's own [`path`](EndpointConfig::path) replaces its default outright.
    pub framework_path: String,
    /// Serve HTTPS on [`address`](Self::address), and optionally ask for client
    /// certificates (ADR-023). Unset, the listener is plain HTTP. See [`crate::tls`].
    pub tls: Option<crate::tls::TlsConfig>,
    /// Client certificates that a proxy in front of the API listener (an ingress, a mesh
    /// sidecar) verified and forwards in a header (ADR-023). Off by default, and the
    /// header is then refused. See [`ForwardedClientCertConfig`].
    pub forwarded_client_cert: ForwardedClientCertConfig,
    /// A second listener for the framework's endpoints (ADR-020). Unset, everything is
    /// served on [`address`](Self::address).
    pub management: Option<ManagementConfig>,
    /// Which of the framework's endpoint groups are served, on which listener and at
    /// which path.
    pub endpoints: EndpointsConfig,
    /// gRPC (ADR-021), with the `grpc` feature: a listener of its own, its TLS, and the
    /// message size limit. Unset, gRPC shares [`address`](Self::address).
    #[cfg(feature = "grpc")]
    pub grpc: GrpcConfig,
    /// Where the stream hub gets its events (ADR-022), with the `messaging` feature: this
    /// replica's bus (the default) or, across replicas, NATS. See [`StreamsConfig`].
    #[cfg(feature = "messaging")]
    pub streams: StreamsConfig,
    /// After `SIGTERM` (or `SIGINT`, or [`ServerHandle::shutdown`]), how long to keep
    /// accepting requests while `/health/ready` already reports the server as stopping.
    ///
    /// On Kubernetes the pod is removed from the load balancer at the same time as it
    /// is told to stop, not before, so for a few seconds new requests still arrive.
    /// Closing the listener at once refuses them; a delay of about five seconds lets the
    /// endpoint removal catch up. Defaults to `0`.
    ///
    /// [`ServerHandle::shutdown`]: crate::ServerHandle::shutdown
    pub shutdown_delay_seconds: u64,
    /// Once the listener is closed, how long in-flight requests may take to finish
    /// before the server stops waiting for them. Defaults to `30`, which is what
    /// Kubernetes waits before it kills the pod.
    pub shutdown_timeout_seconds: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            address: "[::]:8000".to_string(),
            body_limit: DEFAULT_BODY_LIMIT,
            api_path: DEFAULT_API_PATH.to_string(),
            framework_path: DEFAULT_FRAMEWORK_PATH.to_string(),
            tls: None,
            forwarded_client_cert: ForwardedClientCertConfig::default(),
            management: None,
            endpoints: EndpointsConfig::default(),
            #[cfg(feature = "grpc")]
            grpc: GrpcConfig::default(),
            #[cfg(feature = "messaging")]
            streams: StreamsConfig::default(),
            shutdown_delay_seconds: 0,
            shutdown_timeout_seconds: DEFAULT_SHUTDOWN_TIMEOUT_SECONDS,
        }
    }
}

/// `server.forwarded_client_cert`: client certificates forwarded by trusted proxies.
///
/// TLS often ends at the ingress or the mesh, which forwards the client's certificate in
/// a header. With `enabled`, a request on the API listener whose TCP peer is in
/// `trusted_proxies` is authenticated by the certificate in that header (by an
/// authenticator with certificates enabled, exactly like one from `server.tls`); the
/// same header from any other peer fails the request with 401 and a warning naming the
/// peer. Disabled (the default), `x-forwarded-client-cert` and `ssl-client-cert` fail
/// every request that `Authentication` guards.
///
/// The certificate is not verified again against a CA here: the proxy did that, so
/// `trusted_proxies` is the security boundary. List only the proxies' own addresses,
/// never a range that callers can reach the listener from directly, and make sure the
/// proxy removes the header a caller sent before setting its own (Envoy's
/// `forward_client_cert_details: SANITIZE_SET`, ingress-nginx's
/// `auth-tls-pass-certificate-to-upstream` with `auth-tls-verify-client: on`). The peer
/// is the TCP connection's address; `X-Forwarded-For` and `Forwarded` are never read.
/// A direct mTLS client inside `trusted_proxies` loses its own certificate: from a
/// trusted proxy only the forwarded one counts. In Kubernetes, a cluster-wide range such
/// as `10.0.0.0/8` lets every pod forge the header.
///
/// From a trusted proxy, a header whose last XFCC element has no `Cert` is malformed
/// (401). Envoy and Istio forward one only when asked: Envoy's
/// `set_current_client_cert_details: { cert: true }`, Istio's `forwardClientCertDetails`
/// with `SANITIZE_SET` and a `Cert` in the details.
///
/// Only the API listener, and gRPC's own listener (`server.grpc.address`), read the
/// header; the management listener (`server.management`) refuses it as if disabled. Enabled with a custom `header` or the `nginx` format, the
/// other default name is not looked at.
///
/// ```yaml
/// server:
///   forwarded_client_cert:
///     enabled: true
///     format: xfcc              # or nginx
///     # header: x-forwarded-client-cert   # the format's default
///     trusted_proxies: ["10.0.12.34/32"]   # the ingress's own address, never the pod network
/// ```
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ForwardedClientCertConfig {
    /// Accept the header from `trusted_proxies`. Defaults to `false`.
    pub enabled: bool,
    /// `xfcc` (Envoy, Istio: the last hop's `Cert`, the default) or `nginx`
    /// (ingress-nginx: the URL-encoded PEM).
    pub format: jenny_core::credentials::ForwardedCertificateFormat,
    /// The header, if not the format's default (`x-forwarded-client-cert`,
    /// `ssl-client-cert`). `authorization`, `cookie`, `host`, `x-forwarded-for` and
    /// `forwarded` are refused at startup.
    pub header: Option<String>,
    /// The proxies' addresses, as IPs or CIDRs (`10.0.12.34`, `10.0.12.0/28`, `::1`). Required when
    /// enabled: empty is a startup error.
    pub trusted_proxies: Vec<String>,
}

impl ForwardedClientCertConfig {
    /// What the REST adapter's authentication needs, or `None` when disabled. Fails on
    /// an empty `trusted_proxies`, an entry that is neither an IP nor a CIDR, or a header
    /// name that is not one.
    pub fn build(
        &self,
    ) -> anyhow::Result<Option<jenny_core::credentials::ForwardedClientCertificates>> {
        use anyhow::Context as _;
        if !self.enabled {
            return Ok(None);
        }
        let proxies = self
            .trusted_proxies
            .iter()
            .map(|entry| {
                let entry = entry.trim();
                entry
                    .parse::<ipnet::IpNet>()
                    .or_else(|_| entry.parse::<std::net::IpAddr>().map(ipnet::IpNet::from))
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "`server.forwarded_client_cert.trusted_proxies`: `{entry}` is \
                             neither an IP address nor a CIDR"
                        )
                    })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut forwarded =
            jenny_core::credentials::ForwardedClientCertificates::new(self.format, proxies)
                .map_err(|_| {
                    anyhow::anyhow!(
                        "`server.forwarded_client_cert.enabled` needs `trusted_proxies`: \
                         without them every forwarded certificate would be refused"
                    )
                })?;
        if let Some(header) = &self.header {
            let name =
                jenny_rest::header::HeaderName::try_from(header.trim()).with_context(|| {
                    format!(
                        "`server.forwarded_client_cert.header`: `{header}` is not a header name"
                    )
                })?;
            // A header that carries something else would be read as a certificate, or
            // refused from every caller.
            if matches!(
                name.as_str(),
                "authorization" | "cookie" | "host" | "x-forwarded-for" | "forwarded"
            ) {
                anyhow::bail!(
                    "`server.forwarded_client_cert.header`: `{name}` carries something else"
                );
            }
            forwarded = forwarded.with_header(name.as_str());
        }
        Ok(Some(forwarded))
    }
}

/// `server.management`: the listener the framework's endpoints move to.
///
/// With it set, the API listener serves the REST adapters only and answers
/// `<framework_path>/…` with 404, whatever sits in front of it, unless a group was put
/// on the API listener explicitly. The paths are the same on either listener.
#[derive(Clone, Debug, Deserialize)]
pub struct ManagementConfig {
    /// Socket address to bind, e.g. `[::]:8081`. Port `0` picks a free one.
    pub address: String,
    /// TLS for this listener, set apart from `server.tls`: a management port may
    /// require client certificates the API does not. See [`crate::tls`].
    #[serde(default)]
    pub tls: Option<crate::tls::TlsConfig>,
}

/// `server.grpc`: where gRPC is served, with the `grpc` feature (ADR-021).
///
/// ```yaml
/// server:
///   grpc:
///     address: "[::]:50051"        # unset: gRPC shares server.address, routed by content-type
///     tls:                          # this listener's TLS, as server.tls
///       cert: /tls/tls.crt
///       key: /tls/tls.key
///     max_message_size: 4194304     # bytes; unset: server.body_limit
/// ```
///
/// By default REST and gRPC share the API listener: a request whose `content-type` is
/// `application/grpc…` goes to the gRPC services before the REST router, over HTTP/2 (h2c
/// on a plain listener, ALPN `h2` with `server.tls`). With `address`, gRPC gets a
/// listener of its own, for load balancers that need one, and the API listener refuses
/// the application's gRPC services (`UNIMPLEMENTED`). `server.forwarded_client_cert`
/// applies to both, since an ingress forwards a certificate the same way whatever the
/// protocol.
#[cfg(feature = "grpc")]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GrpcConfig {
    /// Socket address of a gRPC listener of its own. Port `0` picks a free one.
    pub address: Option<String>,
    /// TLS for that listener, with the keys and file reloading of `server.tls`. Only
    /// with `address`. See [`crate::tls`].
    pub tls: Option<crate::tls::TlsConfig>,
    /// The largest request message accepted, in bytes; a larger one is
    /// `RESOURCE_EXHAUSTED`. Defaults to [`HttpConfig::body_limit`].
    pub max_message_size: Option<usize>,
}

/// `server.streams` (ADR-022), with the `messaging` feature: where the stream hub behind
/// [`JennyServer::feed`](crate::JennyServer::feed) gets its events, and, with
/// `streams`, the runtime every event stream shares ([`jenny_core::streams`]).
///
/// ```yaml
/// server:
///   streams:
///     heartbeat_seconds: 15           # an SSE comment line, or a WebSocket ping
///     max_per_instance: 1000          # open streams on this instance; past it, 429
///     max_per_principal: 10           # open streams of one principal on it; past it, 429
///     queue: 64                       # events held per stream; a stream that falls behind ends
///     source: bus                     # the default: this replica's events only
///     # source: { nats: { stream: NOTES } }   # every replica's, through the gateway
/// ```
///
/// - **`heartbeat_seconds`**, **`max_per_instance`**, **`max_per_principal`**: the
///   heartbeat interval and the open-stream limits ([`jenny_core::streams::StreamLimits`]),
///   shared by every stream the server serves. A stream past a limit is refused before
///   it opens: `429` problem JSON. Each must be at least 1.
/// - **`queue`**: the bounded queue each feed subscriber gets
///   ([`StreamHub::with_capacity`](jenny_messaging::StreamHub::with_capacity)). A stream
///   whose queue fills is ended, never buffered without bound; the client reconnects.
/// - **`source: bus`**: the in-process bus. A stream sees the events of the replica its
///   client is connected to and no other: enough for one replica and for development,
///   and the first thing that goes wrong behind a load balancer.
/// - **`source: { nats: { stream } }`**: a plain NATS subscription per replica on what
///   the service's [`NatsGateway`](jenny_messaging::nats::NatsGateway) publishes to
///   `stream` (`<stream>.<namespace>.<event name>`), and nothing from the bus. Every
///   replica sees every event the gateway forwards, its own included, once per publish;
///   a kind the gateway does not forward is never streamed, so its subscription must
///   cover the streamed kinds.
///   The gateway forwards concurrently, so the order may differ from the order the
///   events were raised in. Delivery is at most once: what is published while a replica
///   is disconnected is not streamed there. It needs `messaging.nats.url`, and a NATS server that requires
///   authentication (`event-resource` and `event-scopes` decide which tenant sees an
///   event, ADR-006): without it, `bind` fails naming this key.
///
/// Streams end when the listeners close after `shutdown_delay_seconds`; the drain does
/// not wait for them.
#[cfg(feature = "messaging")]
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct StreamsConfig {
    /// `bus` (the default) or `{ nats: { stream: <name> } }`.
    pub source: StreamSource,
    /// Seconds between heartbeats on an idle stream, 1 to 3600. Defaults to 15.
    pub heartbeat_seconds: u64,
    /// Streams open at once on this instance. Defaults to 1000.
    pub max_per_instance: usize,
    /// Streams one principal may have open at once on this instance. Defaults to 10.
    pub max_per_principal: usize,
    /// Events each feed subscriber may hold. Defaults to 64.
    pub queue: usize,
}

/// The longest `server.streams.heartbeat_seconds`: an hour, far beyond any proxy's idle
/// timeout, and far from overflowing a deadline.
#[cfg(feature = "messaging")]
const MAX_HEARTBEAT_SECONDS: u64 = 3600;

#[cfg(feature = "messaging")]
impl Default for StreamsConfig {
    fn default() -> Self {
        Self {
            source: StreamSource::default(),
            heartbeat_seconds: 15,
            max_per_instance: 1000,
            max_per_principal: 10,
            queue: jenny_core::memory::DEFAULT_FEED_CAPACITY,
        }
    }
}

/// `server.streams.source`. See [`StreamsConfig`].
#[cfg(feature = "messaging")]
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
#[non_exhaustive]
pub enum StreamSource {
    /// The in-process bus: this replica's events only.
    #[default]
    Bus,
    /// What the service's gateway forwards to NATS, on every replica.
    Nats {
        /// The `stream` the service's `NatsGateway` publishes to.
        stream: String,
    },
}

#[cfg(feature = "messaging")]
impl StreamsConfig {
    /// Fails on a `nats` stream that is empty or holds a wildcard, whitespace or an
    /// empty token, which would subscribe to something other than the gateway's subjects,
    /// on a limit or queue of 0, and on a heartbeat outside 1 to 3600 seconds.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=MAX_HEARTBEAT_SECONDS).contains(&self.heartbeat_seconds) {
            anyhow::bail!(
                "`server.streams.heartbeat_seconds` must be between 1 and {MAX_HEARTBEAT_SECONDS}"
            );
        }
        for (key, value) in [
            ("max_per_instance", self.max_per_instance),
            ("max_per_principal", self.max_per_principal),
            ("queue", self.queue),
        ] {
            if value == 0 {
                anyhow::bail!("`server.streams.{key}` must be at least 1");
            }
        }
        if let StreamSource::Nats { stream } = &self.source {
            let bad = stream.is_empty()
                || stream.split('.').any(|token| {
                    token.is_empty()
                        || token == "*"
                        || token == ">"
                        || token
                            .chars()
                            .any(|c| c.is_whitespace() || c == '*' || c == '>')
                });
            if bad {
                anyhow::bail!(
                    "`server.streams.source`: `{stream}` is not a NATS stream subject prefix"
                );
            }
        }
        Ok(())
    }
}

/// Which listener an endpoint group is served on.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Listener {
    /// `server.address`, beside the REST adapters.
    Api,
    /// `server.management.address`.
    Management,
    /// `server.grpc.address`, for the gRPC groups (`grpc_health`, `grpc_reflection`)
    /// when gRPC has a listener of its own.
    Grpc,
}

impl std::fmt::Display for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Listener::Api => "api",
            Listener::Management => "management",
            Listener::Grpc => "grpc",
        })
    }
}

/// One endpoint group under `server.endpoints`.
///
/// A key left out of the configuration keeps the group's default, so
/// `public_status: { listener: api }` leaves that group switched off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointConfig {
    /// Whether the group is served at all.
    pub enabled: bool,
    /// Where it is served. Unset: on the management listener when `server.management`
    /// is set, else on the API listener. `management` without `server.management` is a
    /// startup error.
    pub listener: Option<Listener>,
    /// Replaces the default path. The full path of the one route for `status`,
    /// `metrics`, `openapi`, `public_status`, `jwks`, `keys` and `profile`; a prefix for `probes` (`<path>/live`,
    /// `<path>/ready`), `swagger` (the UI under `<path>`) and `scopes`.
    pub path: Option<String>,
    /// Whether its requests produce a request span and an access-log line. They carry a
    /// request id either way.
    pub log_requests: bool,
}

impl EndpointConfig {
    const fn new(enabled: bool, log_requests: bool) -> Self {
        Self {
            enabled,
            listener: None,
            path: None,
            log_requests,
        }
    }
}

/// `server.endpoints.metrics`: an [`EndpointConfig`], and the scrape's credentials.
#[derive(Clone, Debug)]
pub struct MetricsEndpointConfig {
    pub endpoint: EndpointConfig,
    /// Optional HTTP Basic credentials the scraper must present.
    ///
    /// Left unset the endpoint is open, which is usually right when it is only
    /// reachable from inside the cluster and wrong the moment it is not. Metrics leak
    /// more than people expect: route names, tenant counts, error rates, deploy times.
    pub auth: Option<BasicAuthConfig>,
}

/// `server.endpoints`: the framework's endpoint groups (ADR-020).
///
/// | Group | Default path | Served | `log_requests` |
/// |---|---|---|---|
/// | `probes` | `<framework_path>/health/live`, `…/health/ready` | yes | no |
/// | `status` | `<framework_path>/health/status` | yes | no |
/// | `metrics` | `<framework_path>/metrics` | with `telemetry-prometheus` | no |
/// | `openapi` | `<framework_path>/openapi.json` | with `openapi`, when an adapter supplies a document | yes |
/// | `swagger` | `<framework_path>/swagger` | no, until enabled (with `swagger-ui`); follows `openapi` | yes |
/// | `public_status` | `<framework_path>/health/public` | no, until enabled | no |
/// | `jwks` | `<framework_path>/jwks.json` | with `security`, when `security.signed_keys` is set; on the API listener | no |
/// | `keys` | `<framework_path>/keys` (`POST`; `DELETE …/{jti}` with `security.signed_keys.revocation`) | the same, and with an authenticator and an authorizer; on the API listener | yes |
/// | `profile` | `<framework_path>/me/profile` (`GET`, `PATCH`) | with `security`, when `with_profiles` was called, with an authenticator and an authorizer; on the API listener | yes |
/// | `scopes` | `<framework_path>/scopes`, a prefix (`POST /scopes`, `GET`/`DELETE /scopes/{id}`, `PUT /scopes/{id}/parents`, `PUT`/`DELETE /scopes/{id}/members/{principal}`, `POST /scopes/{id}/merge`, `GET`/`POST /scopes/{id}/links`, `DELETE /scopes/{id}/links/{link}`) | with `security`, when scopes are configured (`with_scopes` or `security.scopes.store`), with an authenticator and an authorizer; on the API listener | yes |
/// | `grpc_health` | none: `grpc.health.v1.Health` | with `grpc`; placed like `probes`, or on the gRPC listener (`server.grpc.address`) without a management one | no |
/// | `grpc_reflection` | none: `grpc.reflection.v1` and `v1alpha` | no, until enabled (with `grpc`); where the gRPC services are | yes |
///
/// The gRPC groups choose a listener but not a path, since gRPC fixes a method's path:
/// a `path` on them is a startup error, and so is `listener: grpc` without
/// `server.grpc.address` or on any other group.
///
/// `jwks`, `keys`, `profile` and `scopes` stay on the API listener when
/// `server.management` is set, unless given a `listener`: other services and end users
/// call them, and Cedar gates them.
///
/// Every group can be switched off and moved to either listener. `swagger` loads the
/// document from the `openapi` group, so it follows it: not served while `openapi` is
/// off, and on `openapi`'s listener unless given one, which must then be the same. `public_status` answers `{"status": "up" | "degraded" | "down"}` and
/// nothing else, for a page the public may see; `status` names every check and its
/// error.
#[derive(Clone, Debug, Deserialize)]
#[serde(from = "RawEndpoints")]
pub struct EndpointsConfig {
    pub probes: EndpointConfig,
    pub status: EndpointConfig,
    pub metrics: MetricsEndpointConfig,
    pub openapi: EndpointConfig,
    pub swagger: EndpointConfig,
    pub public_status: EndpointConfig,
    /// The public halves of the signing keys, as a JWKS.
    #[cfg(feature = "security")]
    pub jwks: EndpointConfig,
    /// Minting signed keys.
    #[cfg(feature = "security")]
    pub keys: EndpointConfig,
    /// The caller's own stored profile (ADR-024).
    #[cfg(feature = "security")]
    pub profile: EndpointConfig,
    /// Managing stored scopes and memberships (ADR-025).
    #[cfg(feature = "security")]
    pub scopes: EndpointConfig,
    /// `grpc.health.v1.Health`, answered from the same readiness as `probes` (ADR-021).
    #[cfg(feature = "grpc")]
    pub grpc_health: EndpointConfig,
    /// `grpc.reflection.v1` and `v1alpha`, from the registered contracts. Off by
    /// default: it hands out the whole contract, to anyone who reaches its listener, as
    /// it takes no credentials.
    #[cfg(feature = "grpc")]
    pub grpc_reflection: EndpointConfig,
}

impl Default for EndpointsConfig {
    fn default() -> Self {
        RawEndpoints::default().into()
    }
}

/// What the configuration says, before each group's defaults fill the gaps.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawEndpoints {
    probes: RawEndpoint,
    status: RawEndpoint,
    metrics: RawMetricsEndpoint,
    openapi: RawEndpoint,
    swagger: RawEndpoint,
    public_status: RawEndpoint,
    #[cfg(feature = "security")]
    jwks: RawEndpoint,
    #[cfg(feature = "security")]
    keys: RawEndpoint,
    #[cfg(feature = "security")]
    profile: RawEndpoint,
    #[cfg(feature = "security")]
    scopes: RawEndpoint,
    #[cfg(feature = "grpc")]
    grpc_health: RawEndpoint,
    #[cfg(feature = "grpc")]
    grpc_reflection: RawEndpoint,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawEndpoint {
    enabled: Option<bool>,
    listener: Option<Listener>,
    path: Option<String>,
    log_requests: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawMetricsEndpoint {
    enabled: Option<bool>,
    listener: Option<Listener>,
    path: Option<String>,
    log_requests: Option<bool>,
    auth: Option<BasicAuthConfig>,
}

impl RawEndpoint {
    fn or(self, default: EndpointConfig) -> EndpointConfig {
        EndpointConfig {
            enabled: self.enabled.unwrap_or(default.enabled),
            listener: self.listener,
            path: self.path,
            log_requests: self.log_requests.unwrap_or(default.log_requests),
        }
    }
}

impl From<RawEndpoints> for EndpointsConfig {
    fn from(raw: RawEndpoints) -> Self {
        let RawMetricsEndpoint {
            enabled,
            listener,
            path,
            log_requests,
            auth,
        } = raw.metrics;
        let metrics = RawEndpoint {
            enabled,
            listener,
            path,
            log_requests,
        };
        Self {
            probes: raw.probes.or(EndpointConfig::new(true, false)),
            status: raw.status.or(EndpointConfig::new(true, false)),
            metrics: MetricsEndpointConfig {
                endpoint: metrics.or(EndpointConfig::new(true, false)),
                auth,
            },
            openapi: raw.openapi.or(EndpointConfig::new(true, true)),
            swagger: raw.swagger.or(EndpointConfig::new(false, true)),
            public_status: raw.public_status.or(EndpointConfig::new(false, false)),
            #[cfg(feature = "security")]
            jwks: raw.jwks.or(EndpointConfig::new(true, false)),
            #[cfg(feature = "security")]
            keys: raw.keys.or(EndpointConfig::new(true, true)),
            #[cfg(feature = "security")]
            profile: raw.profile.or(EndpointConfig::new(true, true)),
            #[cfg(feature = "security")]
            scopes: raw.scopes.or(EndpointConfig::new(true, true)),
            #[cfg(feature = "grpc")]
            grpc_health: raw.grpc_health.or(EndpointConfig::new(true, false)),
            #[cfg(feature = "grpc")]
            grpc_reflection: raw.grpc_reflection.or(EndpointConfig::new(false, true)),
        }
    }
}

/// A single Basic-auth credential from configuration.
///
/// `Debug` deliberately redacts the password. This struct is reachable from
/// [`ServerConfig`], and a config dump at startup is exactly how secrets end up in a
/// log aggregator.
#[derive(Clone, Deserialize)]
pub struct BasicAuthConfig {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for BasicAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuthConfig")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// The `messaging` section. Applies with the `messaging` feature.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct MessagingConfig {
    /// How many events the in-process bus buffers before publishers wait.
    pub buffer_size: usize,
    /// Prefix for every event topic, and for the NATS buckets of key-value stores.
    /// Defaults to the top-level `service_name`.
    pub namespace: Option<String>,
    /// What the events the service raises carry.
    pub events: EventsConfig,
    /// How inbound handlers run, on the bus and on JetStream, and what becomes of a
    /// message that fails: principal policy, retries, dead letters. With `messaging`.
    #[cfg(feature = "messaging")]
    pub inbound: jenny_messaging::consumer::InboundConfig,
    /// The service's NATS connection, which the key-value stores and the gateway share:
    /// its servers, TLS and credentials (ADR-031). With the `messaging` feature.
    #[cfg(feature = "messaging")]
    pub nats: jenny_messaging::NatsConnectionConfig,
}

impl Default for MessagingConfig {
    fn default() -> Self {
        Self {
            buffer_size: DEFAULT_EVENT_BUFFER,
            namespace: None,
            events: EventsConfig::default(),
            #[cfg(feature = "messaging")]
            inbound: jenny_messaging::consumer::InboundConfig::default(),
            #[cfg(feature = "messaging")]
            nats: jenny_messaging::NatsConnectionConfig::default(),
        }
    }
}

/// `messaging.events`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct EventsConfig {
    pub headers: EventHeadersConfig,
}

/// `messaging.events.headers`: the built-in enrichers `JennyServer::events()` adds
/// (ADR-032). `caller` and `source` are off by default: a principal id is personal data,
/// and a stream keeps it for as long as its retention says. `trace` is on: a trace
/// context identifies no one.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct EventHeadersConfig {
    /// `caller-subject`, and `caller-actor` when someone acted on the subject's behalf
    /// ([`Caller`](jenny_core::port::Caller)).
    pub caller: bool,
    /// `source-service` and `source-version`, the top-level service name and version
    /// ([`Source`](jenny_core::port::Source)).
    pub source: bool,
    /// `traceparent` and `tracestate`, the trace context the event was raised in
    /// ([`TraceContext`](jenny_core::port::TraceContext)), so the relay and consumers
    /// continue the request's trace (ADR-026). Writes nothing without `telemetry-otlp`.
    /// Defaults to `true`.
    pub trace: bool,
}

impl Default for EventHeadersConfig {
    fn default() -> Self {
        Self {
            caller: false,
            source: false,
            trace: true,
        }
    }
}

/// The `system` section: the service acting on its own.
///
/// Scheduled tasks run as `System[<service_name>/tasks]` and inbound event handlers as
/// `System[<service_name>/events]`; Cedar sees them as `System::"<service_name>/…"`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SystemConfig {
    /// The roles every system principal holds, for policies written against roles.
    /// Empty by default; a policy can also name `System::"my-notes/tasks"` itself.
    pub roles: Vec<String>,
}

/// Default `tasks.lease.ttl`, in seconds.
pub const DEFAULT_LEASE_TTL_SECONDS: u64 = 30;

/// The `tasks` section: how scheduled tasks run.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct TasksConfig {
    /// Run each slot of every scheduled task on one replica only, the one that acquires
    /// its lease (ADR-029). Unset, every replica runs every task, as without a cluster.
    pub lease: Option<LeaseConfig>,
}

/// `tasks.lease`: where leases live and how long they last.
#[derive(Clone, Debug, Deserialize)]
pub struct LeaseConfig {
    pub backend: LeaseBackend,
    /// Seconds a slot's lease outlives the run's last renewal; renewed every third of
    /// it. Must exceed the clock skew between replicas. Defaults to 30; 0 is a startup
    /// error.
    #[serde(default = "default_lease_ttl")]
    pub ttl: u64,
}

fn default_lease_ttl() -> u64 {
    DEFAULT_LEASE_TTL_SECONDS
}

/// Where `tasks.lease` keeps its leases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseBackend {
    /// In the process: one replica, or tests.
    Memory,
    /// The table `jenny_leases` in `persistence.postgres`. Needs the `persistence`
    /// feature.
    Postgres,
    /// The bucket `<namespace>-leases` over `messaging.nats`, `messaging.namespace`
    /// defaulting to the service name. Needs the `messaging` feature.
    Nats,
}

/// The `persistence` section. Applies with the `persistence` feature.
#[cfg(feature = "persistence")]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PersistenceConfig {
    pub postgres: jenny_persistence::PostgresConfig,
}

/// The `security` section, with the `security` feature.
#[cfg(feature = "security")]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// The signing keys of signed API keys (ADR-023). Unset, the service neither mints
    /// nor verifies them. Each key is read and checked at startup; a key that is
    /// missing or that the key policy refuses stops the service, naming its `kid`.
    pub signed_keys: Option<jenny_security::authentication::signed_key::SignedKeysConfig>,
    /// What a principal carries and where it comes from (ADR-024). Unset, principals
    /// are exactly as the authenticator makes them.
    pub identity: IdentityConfig,
    /// Cedar policy files, an optional schema and static entities, reloaded while the
    /// service runs (ADR-025). Set, they make the service's
    /// [authorizer](crate::JennyServer::policies); a set that does not load at startup
    /// stops the service. See [`jenny_security::PoliciesConfig`].
    pub policies: Option<jenny_security::PoliciesConfig>,
    /// Stored scopes and memberships, which Cedar sees as entity parents (ADR-025):
    /// where they live and how fresh each replica keeps them. Set, or with
    /// [`JennyServer::with_scopes`](crate::JennyServer::with_scopes), they are attached
    /// to the [`security.policies`](Self::policies) authorizer, and the `scopes`
    /// endpoint group manages them. See [`jenny_security::ScopesConfig`].
    pub scopes: Option<jenny_security::ScopesConfig>,
    /// How client certificates authenticate (ADR-023): which field names a machine
    /// certificate, and which CAs issue users' certificates. Read by
    /// [`JennyServer::certificates`](crate::JennyServer::certificates), which the
    /// service hands to `AuthenticationConfig::with_certificates_enabled`; this section
    /// alone enables nothing.
    pub certificates: Option<CertificatesConfig>,
}

/// The `security.certificates` section, with the `security` feature (ADR-023
/// Decisions 6). Unknown keys are refused.
///
/// ```yaml
/// security:
///   certificates:
///     principal_id: uri_san_or_common_name   # machine certificates
///     user_issuers: [/etc/pki/people-ca.pem]  # certificates from these CAs are users'
/// ```
///
/// Each `user_issuers` file holds one or more PEM CA certificates, read once at
/// startup; a missing, unreadable or unparseable file, or one with no certificate,
/// stops the service, naming it. A certificate whose leaf verifies against one of them
/// is the user the service's
/// [`CertificateUsers`](jenny_security::authentication::certificate::CertificateUsers)
/// resolver names; see [`jenny_security::authentication::certificate`].
#[cfg(feature = "security")]
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CertificatesConfig {
    /// The field that names a machine certificate's principal.
    pub principal_id: jenny_security::authentication::certificate::PrincipalIdField,
    /// PEM files of the CAs whose certificates are users'.
    pub user_issuers: Vec<std::path::PathBuf>,
}

#[cfg(feature = "security")]
impl CertificatesConfig {
    /// The authentication configuration, with every `user_issuers` file read and parsed.
    pub fn load(
        &self,
    ) -> anyhow::Result<jenny_security::authentication::certificate::CertificateAuthConfig> {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;

        let mut config =
            jenny_security::authentication::certificate::CertificateAuthConfig::default()
                .with_principal_id(self.principal_id);
        for path in &self.user_issuers {
            let bytes = std::fs::read(path)
                .map_err(|e| anyhow::anyhow!("reading `{}`: {e}", path.display()))?;
            let certificates = CertificateDer::pem_slice_iter(&bytes)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| {
                    anyhow::anyhow!("`{}` is not a PEM certificate: {e}", path.display())
                })?;
            if certificates.is_empty() {
                anyhow::bail!("`{}` holds no certificate", path.display());
            }
            for certificate in certificates {
                config = config
                    .with_user_issuer(certificate.to_vec())
                    .map_err(|e| anyhow::anyhow!("`{}`: {e}", path.display()))?;
            }
        }
        Ok(config)
    }
}

/// The `security.identity` section, with the `security` feature.
///
/// Its `attributes` are an [`IdentitySchema`](jenny_security::IdentitySchema), checked
/// when the configuration loads: a declaration that does not load stops the service,
/// naming the attribute. Service code reaches it through
/// [`JennyServer::identity_schema`](crate::JennyServer::identity_schema), and resolves
/// principals with it through
/// [`JennyServer::identity_authenticator`](crate::JennyServer::identity_authenticator).
///
/// `profiles` says how long stored profiles
/// ([`JennyServer::with_profiles`](crate::JennyServer::with_profiles)) are cached.
///
/// `userinfo` is the identity provider's endpoint that `{ userinfo: <path> }` sources
/// read; a schema with one and no `userinfo` stops the service at startup.
/// `introspection` authenticates opaque bearer tokens
/// ([`JennyServer::introspection`](crate::JennyServer::introspection)); its client secret
/// is read at startup, and a missing one stops the service.
#[cfg(feature = "security")]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityConfig {
    /// The declared attributes. See [`jenny_security::identity`].
    pub attributes: Option<jenny_security::IdentitySchema>,
    /// The cache of stored profiles. See [`jenny_security::profiles`].
    pub profiles: jenny_security::ProfilesConfig,
    /// The identity provider's `userinfo` endpoint. See [`jenny_security::userinfo`].
    pub userinfo: Option<jenny_security::UserinfoConfig>,
    /// The identity provider's token introspection. See
    /// [`jenny_security::authentication::introspection`].
    pub introspection: Option<jenny_security::IntrospectionConfig>,
}

/// The part of the configuration tree the framework itself interprets.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Who the service is (`JENNY__SERVICE_NAME`). Overrides the name [`jenny::service!()`](jenny_core::service!)
    /// read from the package, and is the default for `telemetry.service_name`, for
    /// `messaging.namespace` and for `/health/status`. Empty is a startup error.
    pub service_name: Option<String>,
    /// The service's version (`JENNY__SERVICE_VERSION`). Overrides the package version,
    /// and is the default for `telemetry.service_version` and `/health/status`.
    pub service_version: Option<String>,
    pub system: SystemConfig,
    pub tasks: TasksConfig,
    pub server: HttpConfig,
    pub telemetry: TelemetryConfig,
    pub messaging: MessagingConfig,
    #[cfg(feature = "persistence")]
    pub persistence: PersistenceConfig,
    /// Where blobs live. Applies with the `objects` feature.
    #[cfg(feature = "objects")]
    pub objects: jenny_objects::ObjectsConfig,
    /// Signing keys for signed API keys. Applies with the `security` feature.
    #[cfg(feature = "security")]
    pub security: SecurityConfig,
}

impl ServerConfig {
    /// Settle who the service is: `service_name` and `service_version` from
    /// configuration, else `service`'s, written back here and into the `telemetry`
    /// values that are unset.
    ///
    /// Fails when the name is empty after that, because topics, buckets, consumers and
    /// system principals are all named after it.
    pub fn identify(
        &mut self,
        service: jenny_core::Service,
    ) -> anyhow::Result<jenny_core::Service> {
        let name = self.service_name.clone().unwrap_or(service.name);
        if name.trim().is_empty() {
            anyhow::bail!(
                "`service_name` is empty: set it (JENNY__SERVICE_NAME) or leave it unset to \
                 use the package name"
            );
        }
        let version = self.service_version.clone().unwrap_or(service.version);
        self.service_name = Some(name.clone());
        self.service_version = Some(version.clone());
        self.telemetry
            .service_name
            .get_or_insert_with(|| name.clone());
        self.telemetry
            .service_version
            .get_or_insert_with(|| version.clone());
        Ok(jenny_core::Service::new(name, version))
    }
}

/// The merged configuration tree, file and environment.
///
/// The whole tree is kept so application sections can be deserialised on demand
/// rather than up front.
#[derive(Clone, Debug)]
pub struct ConfigSource(config::Config);

impl ConfigSource {
    pub fn load(args: &ServerArgs) -> anyhow::Result<Self> {
        let mut builder = config::Config::builder();
        // An explicitly requested file that is missing is an error the operator needs
        // to see; the conventional default one simply may not exist.
        let path = args.config_path.clone().or_else(|| {
            std::fs::metadata(DEFAULT_CONFIG_PATH)
                .is_ok()
                .then(|| DEFAULT_CONFIG_PATH.to_string())
        });
        if let Some(path) = path {
            builder = builder.add_source(config::File::with_name(&path));
        }
        let prefix = args.env_prefix.as_deref().unwrap_or(DEFAULT_ENV_PREFIX);
        builder = builder.add_source(
            config::Environment::with_prefix(prefix)
                .prefix_separator("__")
                .separator("__"),
        );
        Ok(Self(builder.build()?))
    }

    /// Deserialise any section, e.g. `"applications.my-notes"`.
    pub fn section<T: DeserializeOwned>(&self, key: &str) -> anyhow::Result<T> {
        Ok(self.0.get(key)?)
    }

    pub fn has_section(&self, key: &str) -> bool {
        self.0.get_table(key).is_ok() || self.0.get_string(key).is_ok()
    }

    /// Deserialise [`ServerConfig`] and apply the CLI overrides on top.
    ///
    /// The service's identity is not resolved yet: [`ServerConfig::identify`] does that
    /// with what [`jenny::service!()`](jenny_core::service!) read.
    pub fn server_config(&self, args: &ServerArgs) -> anyhow::Result<ServerConfig> {
        let mut config: ServerConfig = self.0.clone().try_deserialize()?;
        // Before anything starts, rather than when the connection is first made.
        #[cfg(feature = "messaging")]
        config
            .messaging
            .nats
            .validate()
            .map_err(|e| anyhow::anyhow!("invalid `messaging.nats` configuration: {e}"))?;
        #[cfg(feature = "messaging")]
        config
            .messaging
            .inbound
            .validate()
            .map_err(|e| anyhow::anyhow!("invalid `messaging.inbound` configuration: {e}"))?;
        #[cfg(feature = "messaging")]
        config.server.streams.validate()?;
        if let Some(address) = &args.address {
            config.server.address = address.clone();
        }
        if args.debug {
            config.telemetry.logs.stdout.level = "debug".into();
        }
        config.telemetry.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_yaml(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    #[cfg(feature = "messaging")]
    fn streams(yaml: &str) -> anyhow::Result<StreamsConfig> {
        let file = write_yaml(yaml);
        let args = ServerArgs {
            env_prefix: Some("JENNY_TEST_STREAMS_NONE".into()),
            config_path: Some(file.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        Ok(ConfigSource::load(&args)?
            .server_config(&args)?
            .server
            .streams)
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn the_stream_source_is_the_bus_unless_it_names_the_gateways_nats_stream() {
        assert_eq!(streams("{}").unwrap().source, StreamSource::Bus);
        assert_eq!(
            streams("server: { streams: { source: bus } }")
                .unwrap()
                .source,
            StreamSource::Bus
        );
        assert_eq!(
            streams("server: { streams: { source: { nats: { stream: NOTES.v1 } } } }")
                .unwrap()
                .source,
            StreamSource::Nats {
                stream: "NOTES.v1".into()
            }
        );
        for (yaml, says) in [
            ("server: { streams: { sauce: bus } }", "sauce"),
            ("server: { streams: { source: kafka } }", "kafka"),
            (
                "server: { streams: { source: { nats: { stream: N, durable: x } } } }",
                "durable",
            ),
            ("server: { streams: { source: { nats: {} } } }", "stream"),
            (
                "server: { streams: { source: { nats: { stream: \"N.>\" } } } }",
                "server.streams.source",
            ),
            (
                "server: { streams: { source: { nats: { stream: \"A..B\" } } } }",
                "server.streams.source",
            ),
            (
                "server: { streams: { source: { nats: { stream: \"\" } } } }",
                "server.streams.source",
            ),
        ] {
            let err = format!("{:#}", streams(yaml).unwrap_err());
            assert!(err.contains(says), "{yaml}: {err}");
        }
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn the_stream_runtime_has_defaults_and_refuses_zero() {
        let defaults = streams("{}").unwrap();
        assert_eq!(
            (
                defaults.heartbeat_seconds,
                defaults.max_per_instance,
                defaults.max_per_principal,
                defaults.queue
            ),
            (15, 1000, 10, 64)
        );
        let set = streams(
            "server: { streams: { heartbeat_seconds: 5, max_per_instance: 20, \
             max_per_principal: 2, queue: 8 } }",
        )
        .unwrap();
        assert_eq!(
            (
                set.heartbeat_seconds,
                set.max_per_instance,
                set.max_per_principal,
                set.queue
            ),
            (5, 20, 2, 8)
        );
        for key in [
            "heartbeat_seconds",
            "max_per_instance",
            "max_per_principal",
            "queue",
        ] {
            let err = format!(
                "{:#}",
                streams(&format!("server: {{ streams: {{ {key}: 0 }} }}")).unwrap_err()
            );
            assert!(err.contains(&format!("server.streams.{key}")), "{err}");
        }
        let err = format!(
            "{:#}",
            streams("server: { streams: { heartbeat_seconds: 3601 } }").unwrap_err()
        );
        assert!(err.contains("between 1 and 3600"), "{err}");
    }

    #[test]
    fn an_explicitly_named_missing_file_is_an_error() {
        let args = ServerArgs {
            env_prefix: Some("JENNY_TEST_NONE".into()),
            config_path: Some("/definitely/not/there.yaml".into()),
            ..Default::default()
        };
        assert!(ConfigSource::load(&args).is_err());
    }

    #[test]
    fn with_no_file_and_no_env_the_defaults_apply() {
        let args = ServerArgs {
            env_prefix: Some("JENNY_TEST_NONE".into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();
        assert_eq!(config.server.address, "[::]:8000");
        assert_eq!(config.server.body_limit, DEFAULT_BODY_LIMIT);
        assert!(config.server.management.is_none());
        assert_eq!(config.telemetry.logs.stdout.level, "info");
        assert_eq!(config.telemetry.logs.otlp.level, "info");
        assert!(config.telemetry.otlp.is_none());
        assert_eq!(config.telemetry.sampling.ratio, 1.0);
    }

    fn server_section(yaml: &str, prefix: &str) -> HttpConfig {
        let file = write_yaml(yaml);
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some(prefix.into()),
            ..Default::default()
        };
        ConfigSource::load(&args)
            .unwrap()
            .server_config(&args)
            .unwrap()
            .server
    }

    #[test]
    fn every_endpoint_group_has_its_own_defaults() {
        let endpoints = EndpointsConfig::default();
        let on = |log_requests| EndpointConfig::new(true, log_requests);
        assert_eq!(endpoints.probes, on(false));
        assert_eq!(endpoints.status, on(false));
        assert_eq!(endpoints.metrics.endpoint, on(false));
        assert!(endpoints.metrics.auth.is_none());
        assert_eq!(endpoints.openapi, on(true));
        assert_eq!(endpoints.swagger, EndpointConfig::new(false, true));
        assert_eq!(endpoints.public_status, EndpointConfig::new(false, false));

        // A management listener changes no group's settings; it only changes where an
        // unset `listener` resolves to.
        let server = server_section(
            "server:\n  management:\n    address: \"127.0.0.1:0\"\n",
            "JENNY_TEST_ENDPOINTS_MANAGED",
        );
        assert_eq!(server.management.unwrap().address, "127.0.0.1:0");
        assert_eq!(server.endpoints.probes, on(false));
        assert_eq!(server.endpoints.public_status.listener, None);
    }

    #[test]
    fn a_group_takes_what_is_configured_and_keeps_its_defaults_for_the_rest() {
        let server = server_section(
            r#"
server:
  endpoints:
    public_status: { listener: api, path: /status }
    openapi: { listener: management, path: /docs/openapi.json }
    swagger: { enabled: true }
    probes: { log_requests: true }
    metrics:
      path: /scrape
      auth: { username: prometheus, password: s3cret }
"#,
            "JENNY_TEST_ENDPOINTS_SET",
        );
        let endpoints = server.endpoints;
        assert_eq!(
            endpoints.public_status,
            EndpointConfig {
                enabled: false,
                listener: Some(Listener::Api),
                path: Some("/status".into()),
                log_requests: false,
            },
            "enabled stays off unless asked for"
        );
        assert_eq!(endpoints.openapi.listener, Some(Listener::Management));
        assert_eq!(
            endpoints.openapi.path.as_deref(),
            Some("/docs/openapi.json")
        );
        assert!(endpoints.openapi.log_requests);
        assert!(endpoints.swagger.enabled);
        assert!(endpoints.swagger.log_requests);
        assert!(endpoints.probes.enabled);
        assert!(endpoints.probes.log_requests);
        assert_eq!(endpoints.metrics.endpoint.path.as_deref(), Some("/scrape"));
        let auth = endpoints.metrics.auth.unwrap();
        assert_eq!(auth.username, "prometheus");
        assert!(!format!("{auth:?}").contains("s3cret"));
    }

    #[test]
    fn a_group_can_be_switched_on_from_the_environment() {
        let prefix = "JENNY_TEST_ENDPOINTS_ENV";
        // SAFETY: the variable names are unique to this test.
        unsafe {
            std::env::set_var(
                format!("{prefix}__SERVER__ENDPOINTS__PUBLIC_STATUS__ENABLED"),
                "true",
            );
            std::env::set_var(
                format!("{prefix}__SERVER__MANAGEMENT__ADDRESS"),
                "[::]:8081",
            );
        }
        let server = server_section("{}", prefix);
        unsafe {
            std::env::remove_var(format!(
                "{prefix}__SERVER__ENDPOINTS__PUBLIC_STATUS__ENABLED"
            ));
            std::env::remove_var(format!("{prefix}__SERVER__MANAGEMENT__ADDRESS"));
        }
        assert!(server.endpoints.public_status.enabled);
        assert_eq!(server.management.unwrap().address, "[::]:8081");
    }

    #[test]
    fn the_removed_keys_no_longer_mean_anything() {
        // `server.health`, `server.metrics` and `telemetry.prometheus_port` are gone
        // from the types: they are ignored like any unknown key.
        let server = server_section(
            "server:\n  health: false\n  metrics:\n    enabled: false\ntelemetry:\n  prometheus_port: 9090\n",
            "JENNY_TEST_ENDPOINTS_REMOVED",
        );
        assert!(server.endpoints.probes.enabled);
        assert!(server.endpoints.status.enabled);
        assert!(server.endpoints.metrics.endpoint.enabled);
    }

    #[test]
    fn each_layer_overrides_the_one_before() {
        let file = write_yaml(
            r#"
server:
  address: "127.0.0.1:7000"
  body_limit: 4096
service_name: from-file
applications:
  my-notes:
    greeting: "hi"
"#,
        );
        let prefix = "JENNY_TEST_LAYERING";
        // SAFETY: the variable name is unique to this test.
        unsafe { std::env::set_var(format!("{prefix}__SERVICE_NAME"), "from-env") };

        #[allow(clippy::needless_update)]
        let args = ServerArgs {
            address: Some("127.0.0.1:9000".into()),
            debug: true,
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some(prefix.into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();

        assert_eq!(
            config.service_name.as_deref(),
            Some("from-env"),
            "env beats file"
        );
        assert_eq!(config.server.address, "127.0.0.1:9000", "cli beats file");
        assert_eq!(config.server.body_limit, 4096, "file beats the default");
        assert_eq!(
            config.telemetry.logs.stdout.level, "debug",
            "--debug is applied to stdout"
        );

        unsafe { std::env::remove_var(format!("{prefix}__SERVICE_NAME")) };
    }

    fn identified(yaml: &str, prefix: &str) -> anyhow::Result<(ServerConfig, jenny_core::Service)> {
        let file = write_yaml(yaml);
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some(prefix.into()),
            ..Default::default()
        };
        let mut config = ConfigSource::load(&args)?.server_config(&args)?;
        let service = config.identify(jenny_core::Service::new("from-package", "0.1.0"))?;
        Ok((config, service))
    }

    #[test]
    fn tasks_lease_is_off_unless_configured_and_ttl_defaults_to_30() {
        let (config, _) = identified("{}", "JENNY_TEST_LEASE_NONE").unwrap();
        assert!(config.tasks.lease.is_none());

        let (config, _) = identified(
            "tasks:\n  lease:\n    backend: nats\n",
            "JENNY_TEST_LEASE_NATS",
        )
        .unwrap();
        let lease = config.tasks.lease.unwrap();
        assert_eq!(lease.backend, LeaseBackend::Nats);
        assert_eq!(lease.ttl, DEFAULT_LEASE_TTL_SECONDS);

        let (config, _) = identified(
            "tasks:\n  lease:\n    backend: postgres\n    ttl: 12\n",
            "JENNY_TEST_LEASE_PG",
        )
        .unwrap();
        let lease = config.tasks.lease.unwrap();
        assert_eq!(lease.backend, LeaseBackend::Postgres);
        assert_eq!(lease.ttl, 12);

        assert!(
            identified(
                "tasks:\n  lease:\n    backend: redis\n",
                "JENNY_TEST_LEASE_BAD"
            )
            .is_err()
        );
    }

    #[test]
    fn the_package_identity_applies_unless_configuration_overrides_it() {
        let (config, service) = identified("{}", "JENNY_TEST_IDENTITY_DEFAULT").unwrap();
        assert_eq!(service, jenny_core::Service::new("from-package", "0.1.0"));
        assert_eq!(
            config.telemetry.service_name.as_deref(),
            Some("from-package")
        );
        assert_eq!(config.telemetry.service_version.as_deref(), Some("0.1.0"));

        let prefix = "JENNY_TEST_IDENTITY_ENV";
        // SAFETY: the variable name is unique to this test.
        unsafe { std::env::set_var(format!("{prefix}__SERVICE_VERSION"), "2.0.0") };
        let (config, service) = identified("service_name: from-file\n", prefix).unwrap();
        unsafe { std::env::remove_var(format!("{prefix}__SERVICE_VERSION")) };
        assert_eq!(service, jenny_core::Service::new("from-file", "2.0.0"));
        assert_eq!(config.service_name.as_deref(), Some("from-file"));
        assert_eq!(config.telemetry.service_name.as_deref(), Some("from-file"));
    }

    #[test]
    fn telemetry_names_apply_to_telemetry_only() {
        let (config, service) = identified(
            "service_name: notes\ntelemetry:\n  service_name: notes-eu\n  service_version: 9.9.9\n",
            "JENNY_TEST_IDENTITY_TELEMETRY",
        )
        .unwrap();
        assert_eq!(service, jenny_core::Service::new("notes", "0.1.0"));
        assert_eq!(config.telemetry.service_name.as_deref(), Some("notes-eu"));
        assert_eq!(config.telemetry.service_version.as_deref(), Some("9.9.9"));
    }

    fn telemetry_section(yaml: &str, prefix: &str) -> anyhow::Result<TelemetryConfig> {
        let file = write_yaml(yaml);
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some(prefix.into()),
            ..Default::default()
        };
        Ok(ConfigSource::load(&args)?.server_config(&args)?.telemetry)
    }

    #[test]
    fn the_telemetry_section_reads_its_new_shape() {
        use crate::telemetry::{LogFormat, OtlpProtocol};
        let telemetry = telemetry_section(
            r#"
telemetry:
  logs:
    stdout: { format: compact, level: "info,jenny_server=debug" }
    otlp: { level: debug }
  otlp:
    endpoint: "http://otel-collector:4318"
    protocol: http
  sampling:
    ratio: 0.25
"#,
            "JENNY_TEST_TELEMETRY_SHAPE",
        )
        .unwrap();
        assert_eq!(telemetry.logs.stdout.format, LogFormat::Compact);
        assert_eq!(telemetry.logs.stdout.level, "info,jenny_server=debug");
        assert_eq!(telemetry.logs.otlp.level, "debug");
        let otlp = telemetry.otlp.unwrap();
        assert_eq!(otlp.endpoint, "http://otel-collector:4318");
        assert_eq!(otlp.protocol, OtlpProtocol::Http);
        assert_eq!(telemetry.sampling.ratio, 0.25);

        // An endpoint alone is gRPC; the rest keeps its defaults.
        let telemetry = telemetry_section(
            "telemetry:\n  otlp:\n    endpoint: \"http://c:4317\"\n  logs:\n    stdout:\n      format: json\n",
            "JENNY_TEST_TELEMETRY_PARTIAL",
        )
        .unwrap();
        assert_eq!(telemetry.otlp.unwrap().protocol, OtlpProtocol::Grpc);
        assert_eq!(telemetry.logs.stdout.format, LogFormat::Json);
        assert_eq!(telemetry.logs.stdout.level, "info");
    }

    #[test]
    fn the_telemetry_section_takes_environment_overrides() {
        let prefix = "JENNY_TEST_TELEMETRY_ENV";
        // SAFETY: the variable names are unique to this test.
        unsafe {
            std::env::set_var(
                format!("{prefix}__TELEMETRY__OTLP__ENDPOINT"),
                "http://c:4317",
            );
            std::env::set_var(format!("{prefix}__TELEMETRY__SAMPLING__RATIO"), "0.5");
            std::env::set_var(format!("{prefix}__TELEMETRY__LOGS__OTLP__LEVEL"), "debug");
        }
        let telemetry = telemetry_section("{}", prefix);
        unsafe {
            std::env::remove_var(format!("{prefix}__TELEMETRY__OTLP__ENDPOINT"));
            std::env::remove_var(format!("{prefix}__TELEMETRY__SAMPLING__RATIO"));
            std::env::remove_var(format!("{prefix}__TELEMETRY__LOGS__OTLP__LEVEL"));
        }
        let telemetry = telemetry.unwrap();
        assert_eq!(telemetry.otlp.unwrap().endpoint, "http://c:4317");
        assert_eq!(telemetry.sampling.ratio, 0.5);
        assert_eq!(telemetry.logs.otlp.level, "debug");
    }

    #[test]
    fn the_removed_telemetry_keys_are_ignored() {
        // Unknown keys are ignored throughout the runtime's configuration, so the old
        // keys neither fail nor take effect.
        let telemetry = telemetry_section(
            "telemetry:\n  log_format: json\n  debug: true\n  otlp_endpoint: \"http://c:4317\"\n  loki_url: \"http://loki:3100\"\n",
            "JENNY_TEST_TELEMETRY_REMOVED",
        )
        .unwrap();
        assert_eq!(
            telemetry.logs.stdout.format,
            crate::telemetry::LogFormat::Pretty
        );
        assert_eq!(telemetry.logs.stdout.level, "info");
        assert!(telemetry.otlp.is_none());
    }

    #[test]
    fn an_invalid_level_or_ratio_stops_the_service_naming_its_key() {
        for (yaml, key) in [
            (
                "telemetry:\n  logs:\n    stdout:\n      level: \"jenny=loud\"\n",
                "telemetry.logs.stdout.level",
            ),
            (
                "telemetry:\n  logs:\n    otlp:\n      level: \"=[\"\n",
                "telemetry.logs.otlp.level",
            ),
            (
                "telemetry:\n  sampling:\n    ratio: 1.5\n",
                "telemetry.sampling.ratio",
            ),
        ] {
            let err = telemetry_section(yaml, "JENNY_TEST_TELEMETRY_INVALID")
                .unwrap_err()
                .to_string();
            assert!(err.contains(key), "{yaml}: {err}");
        }
    }

    #[test]
    fn an_empty_service_name_stops_the_service() {
        let err = identified("service_name: \"  \"\n", "JENNY_TEST_IDENTITY_EMPTY")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`service_name` is empty"), "{err}");
    }

    #[test]
    fn application_sections_pass_through_untyped() {
        let file = write_yaml(
            r#"
applications:
  my-notes:
    greeting: "hi"
    retries: 3
"#,
        );
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some("JENNY_TEST_PASSTHROUGH".into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();

        #[derive(Deserialize)]
        struct MyNotesConfig {
            greeting: String,
            retries: u8,
        }

        let config: MyNotesConfig = source.section("applications.my-notes").unwrap();
        assert_eq!(config.greeting, "hi");
        assert_eq!(config.retries, 3);

        assert!(source.has_section("applications.my-notes"));
        assert!(!source.has_section("applications.unknown"));
        assert!(
            source
                .section::<MyNotesConfig>("applications.unknown")
                .is_err()
        );
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn the_nats_section_takes_its_secrets_from_the_environment() {
        let file = write_yaml(
            r#"
messaging:
  nats:
    url: tls://nats:4222
    refresh_interval: 5
    tls:
      ca: /etc/nats-tls/ca.crt
      cert: /etc/nats-tls/tls.crt
      key: /etc/nats-tls/tls.key
    auth:
      user: notes
"#,
        );
        let prefix = "JENNY_TEST_NATS_SECRETS";
        // SAFETY: the variable name is unique to this test.
        unsafe {
            std::env::set_var(
                format!("{prefix}__MESSAGING__NATS__AUTH__PASSWORD"),
                "s3cret",
            )
        };
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some(prefix.into()),
            ..Default::default()
        };
        let config = ConfigSource::load(&args)
            .unwrap()
            .server_config(&args)
            .unwrap();
        unsafe { std::env::remove_var(format!("{prefix}__MESSAGING__NATS__AUTH__PASSWORD")) };

        let nats = &config.messaging.nats;
        assert_eq!(nats.url.as_deref(), Some("tls://nats:4222"));
        assert_eq!(nats.refresh_interval, 5);
        let tls = nats.tls.as_ref().unwrap();
        assert_eq!(
            tls.cert.as_deref(),
            Some(std::path::Path::new("/etc/nats-tls/tls.crt"))
        );
        assert_eq!(nats.auth.password.as_deref(), Some("s3cret"));
        assert!(
            !format!("{config:?}").contains("s3cret"),
            "the dump is redacted"
        );
    }

    #[test]
    fn event_headers_carry_the_trace_unless_told_not_to() {
        let config = |yaml: &str| {
            let file = write_yaml(yaml);
            let args = ServerArgs {
                config_path: Some(file.path().to_string_lossy().into_owned()),
                env_prefix: Some("JENNY_TEST_EVENT_HEADERS".into()),
                ..Default::default()
            };
            ConfigSource::load(&args)
                .unwrap()
                .server_config(&args)
                .unwrap()
                .messaging
                .events
                .headers
        };
        let headers = config("messaging:\n  events:\n    headers:\n      caller: true\n");
        assert!(headers.caller && headers.trace && !headers.source);
        let headers = config("messaging:\n  events:\n    headers:\n      trace: false\n");
        assert!(!headers.trace);
        assert!(EventHeadersConfig::default().trace);
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn a_bare_tls_key_in_yaml_asks_for_tls() {
        let file = write_yaml(
            r#"
messaging:
  nats:
    url: nats://nats:4222
    tls:
      # ca: /etc/nats-tls/ca.crt
"#,
        );
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some("JENNY_TEST_NATS_BARE_TLS".into()),
            ..Default::default()
        };
        let config = ConfigSource::load(&args)
            .unwrap()
            .server_config(&args)
            .unwrap();
        assert!(
            config.messaging.nats.tls.is_some(),
            "{:?}",
            config.messaging.nats
        );
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn an_invalid_nats_section_stops_the_service_naming_the_keys() {
        let file = write_yaml(
            r#"
messaging:
  nats:
    url: tls://nats:4222
    tls:
      cert: /etc/nats-tls/tls.crt
    auth:
      token: t
      creds: /etc/nats/service.creds
"#,
        );
        let args = ServerArgs {
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some("JENNY_TEST_NATS_INVALID".into()),
            ..Default::default()
        };
        let err = ConfigSource::load(&args)
            .unwrap()
            .server_config(&args)
            .unwrap_err()
            .to_string();
        for key in [
            "`messaging.nats`",
            "`tls.key`",
            "`auth.creds`",
            "`auth.token`",
        ] {
            assert!(err.contains(key), "{key} in {err}");
        }
    }
}
