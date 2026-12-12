//! The composition root.

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::serve::{ListenerExt, TapIo};
use clap::Parser;
use jenny_core::task::{ScheduledTask, TaskScheduler};
#[cfg(feature = "messaging")]
use jenny_messaging::MessagingAdapter;
use jenny_rest::{RequestId, RequestIdLayer, RestAdapter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

use crate::{
    config::{ConfigSource, Listener, ServerArgs, ServerConfig},
    context::ServerContext,
    endpoints::{AdapterRoutes, Available, Group},
    health::{AdapterSummary, HealthCheck, HealthRegistry, StatusInfo},
    telemetry::TelemetryHandle,
    tls::{Tls, TlsListener, WithClientCertificates},
};

/// The one place that knows every layer.
///
/// `main` is the composition root of a jenny service: it reads configuration,
/// constructs the concrete driven adapters, injects them into use cases, hands those
/// to the driving adapters, and registers the result here. There is no container and
/// no runtime injection — the dependency graph is the code you can read in `main`, and
/// if something is not wired there, it does not exist.
///
/// ```no_run
/// use jenny_server::JennyServer;
///
/// #[tokio::main]
/// async fn main() -> anyhow::Result<()> {
///     let mut server = JennyServer::from_args(jenny_core::service!())?; // config, telemetry
///
///     // let config: MyConfig = server.context().app_section("my-notes")?;
///     // let store = Arc::new(Memory::<Note>::new());              // driven adapter
///     // let notes = Notes::new(store, Events::new(Arc::new(EventLog))); // application
///     // let adapter = RestAdapter::new("my-notes")?              // driving adapter
///     //     .mount(rest::notes::routes(notes))?;
///     // server = server.register(adapter)?;
///
///     server.run().await
/// }
/// ```
pub struct JennyServer {
    service: jenny_core::Service,
    config: ServerConfig,
    context: ServerContext,
    telemetry: Option<TelemetryHandle>,
    rest_adapters: Vec<RestAdapter>,
    #[cfg(feature = "grpc")]
    grpc_adapters: Vec<jenny_grpc::GrpcAdapter>,
    #[cfg(feature = "messaging")]
    messaging_adapters: Vec<MessagingAdapter>,
    scheduler: TaskScheduler,
    /// The `tasks.lease` backend, once `lease()` built it.
    lease: Option<Arc<dyn jenny_core::port::Lease>>,
    checks: Vec<Arc<dyn HealthCheck>>,
    authorizer: Option<Arc<dyn jenny_core::port::outbound::Authorizer>>,
    /// Whether `handle` has built a dispatcher, which took the authorizer as it was.
    handlers_registered: bool,
    #[cfg(feature = "messaging")]
    events: Option<Arc<jenny_messaging::EventBus>>,
    #[cfg(feature = "messaging")]
    broker: Option<SharedBroker>,
    /// The retries the bus handlers have pending, given up at the drain deadline.
    #[cfg(feature = "messaging")]
    bus_retries: jenny_messaging::inbound::BusRetries,
    /// The stream hub, once `feed` built it.
    #[cfg(feature = "messaging")]
    feed: Option<Arc<jenny_messaging::StreamHub>>,
    /// The resource types resource streams ask `subscribe` about, for the schema.
    #[cfg(feature = "streams")]
    stream_resource_kinds: Vec<String>,
    #[cfg(feature = "persistence")]
    postgres: Option<jenny_persistence::Postgres>,
    #[cfg(feature = "messaging")]
    nats: Option<jenny_messaging::kv::Nats>,
    #[cfg(feature = "messaging")]
    nats_options: Option<jenny_messaging::kv::OptionsHook>,
    #[cfg(feature = "objects")]
    objects: Option<Arc<jenny_objects::ObjectBlobs>>,
    /// From `security.signed_keys`, loaded and checked in `from_config`.
    #[cfg(feature = "security")]
    signed_keys: Option<Arc<jenny_security::authentication::signed_key::SignedKeys>>,
    /// What the mint endpoint authenticates its callers with.
    #[cfg(feature = "security")]
    authenticator: Option<Arc<dyn jenny_core::port::outbound::Authenticator>>,
    /// From `security.identity.attributes`, validated when the configuration loaded.
    #[cfg(feature = "security")]
    identity_schema: Option<Arc<jenny_security::IdentitySchema>>,
    /// Stored profiles, from `with_profiles`, behind the `security.identity.profiles`
    /// cache.
    #[cfg(feature = "security")]
    profiles: Option<Arc<jenny_security::CachedProfiles>>,
    /// From `security.identity.userinfo`, for `userinfo` sources.
    #[cfg(feature = "security")]
    userinfo: Option<Arc<jenny_security::Userinfo>>,
    /// From `security.identity.introspection`, with its secret read.
    #[cfg(feature = "security")]
    introspection: Option<Arc<jenny_security::Introspection>>,
    /// From `security.certificates`, with the user issuers' files read.
    #[cfg(feature = "security")]
    certificates: Option<jenny_security::authentication::certificate::CertificateAuthConfig>,
    /// Whether `identity_authenticator` has wrapped an authenticator, which took the
    /// profiles as they were.
    #[cfg(feature = "security")]
    identity_resolved: std::sync::atomic::AtomicBool,
    /// Where `security.signed_keys.revocation` keeps its list, once `bind` built it.
    #[cfg(feature = "security")]
    revocation_store: Option<RevocationStoreHandle>,
    /// From `security.policies`: loaded in `bind`, reloaded until shutdown.
    #[cfg(feature = "security")]
    policies: Option<Arc<jenny_security::CedarAuthorizer>>,
    /// Stored scopes, from `with_scopes` or `security.scopes.store`, once attached to
    /// `policies`; whether they came from `with_scopes`.
    #[cfg(feature = "security")]
    scopes: Option<(Arc<dyn jenny_core::port::Scopes>, bool)>,
    /// Stored policy links, from `with_policy_links` or beside `security.scopes.store`,
    /// once attached to `policies`.
    #[cfg(feature = "security")]
    policy_links: Option<Arc<dyn jenny_core::port::PolicyLinks>>,
}

/// The running broker, shared with the stream hub, which subscribes on a name's first
/// subscriber; shutdown takes it out and stops it.
#[cfg(feature = "messaging")]
type SharedBroker =
    Arc<std::sync::Mutex<Option<topmesys::EventBroker<topmesys::type_states::Running>>>>;

/// Why `server.streams.source: nats` cannot work without a NATS connection.
#[cfg(feature = "messaging")]
const NATS_SOURCE_WITHOUT_NATS: &str =
    "`server.streams.source` is `nats`, which needs a NATS connection: set `messaging.nats.url`";

/// Subscribe `consumer` to the broker in `shared`, unless it has stopped.
#[cfg(feature = "messaging")]
fn add_consumer(
    shared: &SharedBroker,
    consumer: impl topmesys::EventConsumer,
) -> anyhow::Result<topmesys::SubscriptionHandle> {
    match shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        Some(broker) => Ok(broker.add_topic_consumer(consumer)?),
        None => anyhow::bail!("the event bus has stopped"),
    }
}

/// Where the scope use cases' events go without a bus: the log, at `debug`.
#[cfg(all(feature = "security", not(feature = "messaging")))]
struct LoggedEvents;

#[cfg(all(feature = "security", not(feature = "messaging")))]
#[async_trait::async_trait]
impl jenny_core::port::outbound::EventPublisher for LoggedEvents {
    async fn publish(
        &self,
        event: jenny_core::port::outbound::EventEnvelope,
    ) -> Result<(), jenny_core::port::outbound::PublishError> {
        tracing::debug!(event = event.name(), "raised");
        Ok(())
    }
}

/// The revocation list's store.
#[cfg(feature = "security")]
type RevocationStoreHandle =
    Arc<dyn jenny_core::port::Store<jenny_security::authentication::revocation::RevokedKey>>;

/// Combine every adapter's OpenAPI document into one.
///
/// Adapters are separate bounded contexts but they share a host and a port, so clients
/// want one document describing everything reachable at that address.
#[cfg(feature = "openapi")]
fn merged_openapi(adapters: &[RestAdapter]) -> Option<utoipa::openapi::OpenApi> {
    let mut documents = adapters.iter().filter_map(|a| a.openapi().cloned());
    let mut merged = documents.next()?;
    for document in documents {
        merged.merge(document);
    }
    Some(merged)
}

/// Asks a running server to shut down gracefully. Cheap to clone.
#[derive(Clone, Debug)]
pub struct ServerHandle(watch::Sender<bool>);

impl ServerHandle {
    /// Begin the shutdown sequence: report not ready, keep serving for
    /// `server.shutdown_delay_seconds`, then stop accepting connections and let
    /// in-flight requests finish within `server.shutdown_timeout_seconds`.
    pub fn shutdown(&self) {
        let _ = self.0.send(true);
    }
}

/// Resolves on `SIGINT` or, on Unix, `SIGTERM`, which is what `docker stop` and
/// Kubernetes send. A signal handler that cannot be installed never resolves rather
/// than shutting the server down at once.
async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            warn!("cannot listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                terminate.recv().await;
            }
            Err(e) => {
                warn!("cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => info!("SIGINT received"),
        () = terminate => info!("SIGTERM received"),
    }
}

/// A bound socket: plain HTTP, or TLS (`server.tls`) with its handshakes and its
/// certificate watcher running. Either way, every accepted connection goes through
/// [`no_delay`].
enum Bound {
    Plain(TapIo<TcpListener, fn(&mut TcpStream)>),
    Tls(TlsListener),
}

/// Turn Nagle's algorithm off on an accepted connection. An HTTP/2 response written in
/// more than one write (a gRPC message's DATA frame, then its trailers) would otherwise
/// hold the second write until the client acknowledges the first, which a client that
/// delays its ACKs does about 40 ms later. A connection it fails on is served anyway.
pub(crate) fn no_delay(tcp: &TcpStream) {
    if let Err(e) = tcp.set_nodelay(true) {
        debug!(error = %e, "setting TCP_NODELAY on an accepted connection");
    }
}

type Serving = std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

impl Bound {
    /// Bind `address` and, with `tls`, terminate TLS on it. `section` names the address
    /// in an error.
    async fn bind(section: &str, address: &str, tls: Option<Tls>) -> anyhow::Result<Self> {
        let tcp = TcpListener::bind(address).await.map_err(|e| {
            anyhow::Error::from(e).context(format!("binding `{section}` (`{address}`)"))
        })?;
        Ok(match tls {
            Some(tls) => Bound::Tls(tls.listen(tcp)?),
            None => Bound::Plain(tcp.tap_io(|tcp: &mut TcpStream| no_delay(tcp))),
        })
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Bound::Plain(listener) => axum::serve::Listener::local_addr(listener),
            Bound::Tls(listener) => axum::serve::Listener::local_addr(listener),
        }
    }

    fn is_tls(&self) -> bool {
        matches!(self, Bound::Tls(_))
    }

    /// Serve until `signal`, then stop accepting and wait for the open connections, the
    /// same way for either kind.
    fn serve(self, router: Router, signal: impl Future<Output = ()> + Send + 'static) -> Serving {
        match self {
            // The peer address, for `server.forwarded_client_cert.trusted_proxies`.
            Bound::Plain(listener) => Box::pin(
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(signal)
                .into_future(),
            ),
            Bound::Tls(listener) => Box::pin(
                axum::serve(listener, WithClientCertificates(router))
                    .with_graceful_shutdown(signal)
                    .into_future(),
            ),
        }
    }
}

/// A bound-but-not-yet-serving server.
///
/// [`JennyServer::bind`] stops one step short of serving so tests and embedders can
/// take the socket's real address before any traffic flows — which is what makes
/// binding to port `0` practical instead of hard-coding a port and hoping it is free.
pub struct ServerParts {
    listener: Bound,
    router: Router,
    /// The management listener and what it serves, with `server.management`.
    management: Option<(Bound, Router)>,
    /// gRPC's own listener and what it serves, with `server.grpc.address`.
    #[cfg(feature = "grpc")]
    grpc: Option<(Bound, Router)>,
    /// Ends the gRPC server streams when the listeners close.
    #[cfg(feature = "grpc")]
    grpc_stop: tokio::sync::watch::Sender<bool>,
    /// What the event streams share, stopped when the listeners close.
    #[cfg(feature = "streams")]
    streams: jenny_core::streams::StreamRuntime,
    shutdown: watch::Sender<bool>,
    shutdown_delay: Duration,
    shutdown_timeout: Duration,
    /// Dropping this flushes telemetry exporters.
    pub telemetry: Option<TelemetryHandle>,
    /// The background scheduler, if any tasks were scheduled. It stops starting runs
    /// when shutdown begins and finishes once the runs in progress have.
    pub scheduler: Option<tokio::task::JoinHandle<()>>,
    /// The health registry of this server.
    pub health: HealthRegistry,
    /// The running event broker, stopped on shutdown so in-flight listeners finish.
    #[cfg(feature = "messaging")]
    broker: Option<SharedBroker>,
    /// The retries the bus handlers have pending: waited for before the broker stops,
    /// given up at the drain deadline.
    #[cfg(feature = "messaging")]
    bus_retries: jenny_messaging::inbound::BusRetries,
    /// The NATS connection, closed once the broker's listeners are done with it.
    #[cfg(feature = "messaging")]
    nats: Option<jenny_messaging::kv::Nats>,
    /// The stream hub, whose NATS subscriptions are dropped before the connection closes.
    #[cfg(feature = "messaging")]
    hub: Option<Arc<jenny_messaging::StreamHub>>,
    /// The JetStream consumers, which stop fetching as soon as shutdown begins.
    #[cfg(feature = "messaging")]
    consumers: Vec<tokio::task::JoinHandle<()>>,
    /// The Postgres pool, closed once requests and listeners are done with it.
    #[cfg(feature = "persistence")]
    postgres: Option<jenny_persistence::Postgres>,
    /// The outbox relay and the switch that stops it after one last pass.
    #[cfg(feature = "persistence")]
    relay: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    /// What reloads `security.policies`, and the switch that stops it.
    #[cfg(feature = "security")]
    policy_reload: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
}

impl ServerParts {
    /// The address actually bound — the resolved one, when the configured port was `0`.
    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// The management listener's address, resolved like [`local_addr`](Self::local_addr),
    /// or `None` without `server.management`.
    pub fn management_addr(&self) -> anyhow::Result<Option<SocketAddr>> {
        self.management
            .as_ref()
            .map(|(listener, _)| listener.local_addr())
            .transpose()
            .map_err(Into::into)
    }

    /// gRPC's own listener's address, resolved like [`local_addr`](Self::local_addr), or
    /// `None` without `server.grpc.address`.
    #[cfg(feature = "grpc")]
    pub fn grpc_addr(&self) -> anyhow::Result<Option<SocketAddr>> {
        self.grpc
            .as_ref()
            .map(|(listener, _)| listener.local_addr())
            .transpose()
            .map_err(Into::into)
    }

    /// A handle that can ask this server to stop.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle(self.shutdown.clone())
    }

    /// Serve until [`ServerHandle::shutdown`] is called, then drain, flush and stop.
    ///
    /// Readiness turns false first, the API keeps serving for `shutdown_delay`, then
    /// closes and drains; the `security.policies` reload, the outbox relay, the broker, the
    /// stream hub's NATS subscriptions, the NATS connection and the Postgres pool stop in
    /// that order; the management listener closes last, so a
    /// load balancer sees "not ready" rather than a refused connection for all of it.
    /// `shutdown_delay + shutdown_timeout` bounds the whole sequence's waiting on
    /// requests, management listener included.
    pub async fn serve(self) -> anyhow::Result<()> {
        let Self {
            listener,
            router,
            management,
            #[cfg(feature = "grpc")]
            grpc,
            #[cfg(feature = "grpc")]
            grpc_stop,
            #[cfg(feature = "streams")]
            streams,
            shutdown,
            shutdown_delay,
            shutdown_timeout,
            telemetry,
            scheduler,
            health,
            #[cfg(feature = "messaging")]
            broker,
            #[cfg(feature = "messaging")]
            bus_retries,
            #[cfg(feature = "messaging")]
            nats,
            #[cfg(feature = "messaging")]
            hub,
            #[cfg(feature = "messaging")]
            consumers,
            #[cfg(feature = "persistence")]
            postgres,
            #[cfg(feature = "persistence")]
            relay,
            #[cfg(feature = "security")]
            policy_reload,
        } = self;

        let mut requested = shutdown.subscribe();
        let close_listener = async move {
            let _ = requested.wait_for(|stopping| *stopping).await;
            health.mark_stopping();
            info!(
                delay_seconds = shutdown_delay.as_secs(),
                "shutting down: reporting not ready"
            );
            tokio::time::sleep(shutdown_delay).await;
            info!("closing the listener and draining in-flight requests");
            // Server streams would hold the drain until its timeout: end them now.
            #[cfg(feature = "grpc")]
            let _ = grpc_stop.send(true);
            #[cfg(feature = "streams")]
            streams.stop();
        };
        // gRPC's own listener closes with the API's, and drains beside it.
        let close_listener = futures::FutureExt::shared(Box::pin(close_listener));
        #[cfg(feature = "grpc")]
        let grpc_serving =
            grpc.map(|(listener, router)| listener.serve(router, close_listener.clone()));
        #[cfg(not(feature = "grpc"))]
        let grpc_serving: Option<Serving> = None;
        let mut requested = shutdown.subscribe();
        let deadline = futures::FutureExt::shared(Box::pin(async move {
            let _ = requested.wait_for(|stopping| *stopping).await;
            tokio::time::sleep(shutdown_delay + shutdown_timeout).await;
        }));
        // Pending bus retries never outlast the drain deadline, whichever step of the
        // shutdown is running then.
        #[cfg(feature = "messaging")]
        let give_up_retries = tokio::spawn({
            let deadline = deadline.clone();
            let retries = bus_retries.clone();
            async move {
                deadline.await;
                retries.give_up();
            }
        });

        // Serving beside the API from the start, and closed only at the very end.
        let management = management.map(|(listener, router)| {
            let (close, mut closing) = watch::channel(false);
            let serving = tokio::spawn(listener.serve(router, async move {
                let _ = closing.wait_for(|close| *close).await;
            }));
            (close, serving)
        });

        let serving = listener.serve(router, close_listener);
        let abort_scheduler = scheduler.as_ref().map(|handle| handle.abort_handle());
        #[cfg(feature = "messaging")]
        let abort_consumers: Vec<_> = consumers.iter().map(|c| c.abort_handle()).collect();
        // The consumers stopped fetching when shutdown began; the messages they hold are
        // finished and settled while the HTTP server drains beside them.
        #[cfg(feature = "messaging")]
        let consumed = futures::future::join_all(consumers);
        #[cfg(not(feature = "messaging"))]
        let consumed = std::future::ready(());
        // In-flight requests, messages and scheduled runs in progress share one deadline.
        let grpc_served = async move {
            match grpc_serving {
                Some(serving) => serving.await,
                None => Ok(()),
            }
        };
        let drain = async move {
            let (result, _, grpc_result) = tokio::join!(serving, consumed, grpc_served);
            let result = result.and(grpc_result);
            if let Some(handle) = scheduler {
                let _ = handle.await;
            }
            result
        };
        let result = tokio::select! {
            result = drain => result,
            () = deadline.clone() => {
                warn!(
                    timeout_seconds = shutdown_timeout.as_secs(),
                    "in-flight work did not finish in time; stopping without it"
                );
                if let Some(abort) = abort_scheduler {
                    abort.abort();
                }
                #[cfg(feature = "messaging")]
                for abort in abort_consumers {
                    abort.abort();
                }
                Ok(())
            }
        };
        // Requests are done with the policies; nothing reloads them from here on.
        #[cfg(feature = "security")]
        if let Some((stop, mut handle)) = policy_reload {
            let _ = stop.send(true);
            // It stops mid-look when asked; bounded all the same.
            if tokio::time::timeout(shutdown_timeout, &mut handle)
                .await
                .is_err()
            {
                warn!("the `security.policies` reload did not stop in time; aborting it");
                handle.abort();
            }
        }
        // The relay forwards what the last requests committed, into the bus, so it stops
        // after them and before the broker.
        #[cfg(feature = "persistence")]
        if let Some((stop, handle)) = relay {
            let _ = stop.send(true);
            let _ = handle.await;
        }
        // Bus handlers' pending retries (of an `Unavailable` event) still publish into
        // the running broker: wait for them, until the drain deadline at most, when the
        // task above gives them up.
        #[cfg(feature = "messaging")]
        if broker.is_some() {
            bus_retries.finish().await;
        }
        // Stopping the broker waits for listeners that are still handling an event, so
        // a graceful shutdown does not drop side effects that were already in flight.
        #[cfg(feature = "messaging")]
        if let Some(shared) = broker {
            let running = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(broker) = running {
                broker.stop().await;
            }
        }
        // A retry that began while the broker stopped would publish into a stopped bus.
        #[cfg(feature = "messaging")]
        {
            bus_retries.give_up();
            bus_retries.finish().await;
            give_up_retries.abort();
        }
        // The stream hub's NATS subscriptions, before the connection they are on.
        #[cfg(feature = "messaging")]
        if let Some(hub) = hub {
            hub.close().await;
        }
        // After the broker, whose listeners (a gateway among them) may still have been
        // publishing: stops the credential watcher and drains the connection.
        #[cfg(feature = "messaging")]
        if let Some(nats) = nats {
            nats.close().await;
        }
        // Last, because listeners stopping above may still have been writing.
        #[cfg(feature = "persistence")]
        if let Some(postgres) = postgres {
            postgres.close().await;
        }
        // Last of all, so readiness answered `stopping` until here.
        let mut management_result = Ok(());
        if let Some((close, mut serving)) = management {
            info!("closing the management listener");
            let _ = close.send(true);
            tokio::select! {
                biased;
                joined = &mut serving => {
                    management_result = joined
                        .map_err(anyhow::Error::from)
                        .and_then(|served| served.map_err(Into::into));
                }
                () = deadline => {
                    warn!("the management listener did not drain in time; stopping without it");
                    serving.abort();
                }
            }
        }
        drop(telemetry);
        result?;
        management_result
    }
}

impl JennyServer {
    /// Load configuration from the process arguments and bring telemetry up.
    ///
    /// `service` is who the service is, from [`jenny_core::service!`], which reads your
    /// package's name and version where you write it:
    ///
    /// ```no_run
    /// # use jenny_server::JennyServer;
    /// # fn go() -> anyhow::Result<()> {
    /// let server = JennyServer::from_args(jenny_core::service!())?;
    /// # Ok(()) }
    /// ```
    ///
    /// The top-level `service_name` and `service_version` keys override it, and
    /// `telemetry`, `messaging.namespace` and `/health/status` default to the result.
    pub fn from_args(service: jenny_core::Service) -> anyhow::Result<Self> {
        Self::from_parsed_args(ServerArgs::parse(), service)
    }

    /// [`from_args`](Self::from_args) with arguments you built yourself.
    ///
    /// With the `security` feature, a subcommand (`keys mint …`, see
    /// [`keys`](crate::keys)) runs instead: before telemetry, and before anything is
    /// connected or bound. It prints its result and exits the process with 0, or
    /// returns its error, which `main` reports with a non-zero exit.
    pub fn from_parsed_args(
        args: ServerArgs,
        service: jenny_core::Service,
    ) -> anyhow::Result<Self> {
        #[cfg(feature = "security")]
        if let Some(command) = &args.command {
            let output = crate::keys::run(command, &args, &service)?;
            println!("{output}");
            std::process::exit(0);
        }
        let source = ConfigSource::load(&args)?;
        let config = source.server_config(&args)?;
        let mut server = Self::from_config(config, source, service)?;
        server.telemetry = Some(server.config.telemetry.clone().init()?);
        Ok(server)
    }

    /// Build from an already-loaded configuration, **without** touching telemetry.
    /// Use [`from_args`](Self::from_args) for the full bootstrap. Without telemetry
    /// there is no Prometheus registry, so the `metrics` endpoint group is not served.
    ///
    /// Fails when the service name is empty once configuration has had its say, and,
    /// with the `security` feature, when a key in `security.signed_keys` is missing,
    /// unreadable or refused by the key policy.
    pub fn from_config(
        mut config: ServerConfig,
        source: ConfigSource,
        service: jenny_core::Service,
    ) -> anyhow::Result<Self> {
        let service = config.identify(service)?;
        #[cfg(feature = "security")]
        let signed_keys = config
            .security
            .signed_keys
            .as_ref()
            .map(|keys| keys.load(&service.name))
            .transpose()
            .map_err(|e| anyhow::anyhow!("invalid `security.signed_keys`: {e}"))?
            .map(Arc::new);
        #[cfg(feature = "security")]
        let identity_schema = config.security.identity.attributes.clone().map(Arc::new);
        #[cfg(feature = "security")]
        let userinfo = config
            .security
            .identity
            .userinfo
            .as_ref()
            .map(|userinfo| userinfo.load())
            .transpose()
            .map_err(|e| anyhow::anyhow!("invalid `security.identity.userinfo`: {e}"))?
            .map(Arc::new);
        #[cfg(feature = "security")]
        if userinfo.is_none()
            && identity_schema
                .as_ref()
                .is_some_and(|schema| schema.needs_userinfo())
        {
            anyhow::bail!(
                "`security.identity.attributes` has a `userinfo` source, and \
                 `security.identity.userinfo` is not set: configure the endpoint"
            );
        }
        #[cfg(feature = "security")]
        let introspection = config
            .security
            .identity
            .introspection
            .as_ref()
            .map(|introspection| introspection.load())
            .transpose()
            .map_err(|e| anyhow::anyhow!("invalid `security.identity.introspection`: {e}"))?
            .map(Arc::new);
        // Read once, at startup: a file that does not load stops the service.
        #[cfg(feature = "security")]
        let certificates = config
            .security
            .certificates
            .as_ref()
            .map(|certificates| certificates.load())
            .transpose()
            .map_err(|e| anyhow::anyhow!("invalid `security.certificates.user_issuers`: {e}"))?;
        // Built now, so the service can hand it to its REST layers while wiring; loaded
        // in `bind`, which fails when it does not load.
        #[cfg(feature = "security")]
        let policies = match &config.security.policies {
            Some(policies) => {
                if policies.files.is_empty() {
                    anyhow::bail!("`security.policies.files` names no policy file or directory");
                }
                let mut cedar = policies
                    .authorizer()
                    .map_err(|e| anyhow::anyhow!("invalid `security.policies`: {e}"))?;
                if let Some(identity) = &identity_schema {
                    cedar = cedar.with_identity_schema(identity)?;
                }
                Some(Arc::new(cedar))
            }
            None => None,
        };
        #[cfg(feature = "security")]
        let authorizer = policies
            .clone()
            .map(|cedar| cedar as Arc<dyn jenny_core::port::outbound::Authorizer>);
        #[cfg(not(feature = "security"))]
        let authorizer = None;
        Ok(Self {
            service,
            config,
            context: ServerContext::new(source),
            telemetry: None,
            rest_adapters: Vec::new(),
            #[cfg(feature = "grpc")]
            grpc_adapters: Vec::new(),
            #[cfg(feature = "messaging")]
            messaging_adapters: Vec::new(),
            scheduler: TaskScheduler::default(),
            lease: None,
            checks: Vec::new(),
            authorizer,
            handlers_registered: false,
            #[cfg(feature = "messaging")]
            events: None,
            #[cfg(feature = "messaging")]
            broker: None,
            #[cfg(feature = "messaging")]
            bus_retries: jenny_messaging::inbound::BusRetries::default(),
            #[cfg(feature = "messaging")]
            feed: None,
            #[cfg(feature = "streams")]
            stream_resource_kinds: Vec::new(),
            #[cfg(feature = "persistence")]
            postgres: None,
            #[cfg(feature = "messaging")]
            nats: None,
            #[cfg(feature = "messaging")]
            nats_options: None,
            #[cfg(feature = "objects")]
            objects: None,
            #[cfg(feature = "security")]
            signed_keys,
            #[cfg(feature = "security")]
            authenticator: None,
            #[cfg(feature = "security")]
            identity_schema,
            #[cfg(feature = "security")]
            profiles: None,
            #[cfg(feature = "security")]
            userinfo,
            #[cfg(feature = "security")]
            introspection,
            #[cfg(feature = "security")]
            certificates,
            #[cfg(feature = "security")]
            identity_resolved: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "security")]
            revocation_store: None,
            #[cfg(feature = "security")]
            policies,
            #[cfg(feature = "security")]
            scopes: None,
            #[cfg(feature = "security")]
            policy_links: None,
        })
    }

    /// Who the service is, once configuration has overridden what `service!()` read.
    pub fn service(&self) -> &jenny_core::Service {
        &self.service
    }

    /// The service acting on its own as `component`: `System[<service_name>/<component>]`,
    /// with the roles under `system.roles`.
    pub fn system_principal(&self, component: &str) -> jenny_core::domain::Principal {
        jenny_core::domain::Principal::system(&self.service.name, component)
            .with_roles(self.config.system.roles.iter().cloned())
    }

    /// The policy engine attached to the [`Context`](jenny_core::port::Context) of every
    /// scheduled run and every inbound event, so a use case's `cx.authorize(…)` gets an
    /// answer there as it does in a request. REST adapters take theirs from their own
    /// `Authorization` layer.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_server::JennyServer;
    /// # fn wire(mut server: JennyServer, cedar: Arc<dyn jenny_core::port::outbound::Authorizer>) -> anyhow::Result<()> {
    /// server.with_authorizer(cedar)?;
    /// # Ok(()) }
    /// ```
    ///
    /// With `security.policies`, the authorizer they configure is already in place
    /// ([`policies`](Self::policies)); this replaces it, and those files are still loaded
    /// at startup and reloaded.
    ///
    /// Fails when an event handler is already registered: its contexts would be built
    /// without it.
    pub fn with_authorizer(
        &mut self,
        authorizer: Arc<dyn jenny_core::port::outbound::Authorizer>,
    ) -> anyhow::Result<&mut Self> {
        if self.handlers_registered {
            anyhow::bail!(
                "with_authorizer() must come before handle(): an event handler was already \
                 registered without it"
            );
        }
        self.authorizer = Some(authorizer);
        Ok(self)
    }

    /// The Cedar authorizer `security.policies` configures, which is also the server's
    /// [authorizer](Self::authorizer) unless [`with_authorizer`](Self::with_authorizer)
    /// replaced it. Hand it to the REST adapters' `Authorization` layers.
    ///
    /// It is built from the files, in `security.policies.namespace` if set, with the
    /// [identity schema](Self::identity_schema), and
    /// loads nothing until [`bind`](Self::bind): a set that does not load, parse or
    /// validate then stops the service. From then on it reloads every
    /// `security.policies.reload.interval` (10 s by default) until shutdown; a set that
    /// fails then is logged and the previous one stays in force. See
    /// [`jenny_security::authorization`](jenny_security::authorization#reloading).
    #[cfg(feature = "security")]
    pub fn policies(&self) -> Option<&Arc<jenny_security::CedarAuthorizer>> {
        self.policies.as_ref()
    }

    /// Where scopes and memberships live (ADR-025): a
    /// [`StoreScopes`](jenny_core::port::StoreScopes) over the stores the service
    /// chose, or a [`Scopes`](jenny_core::port::Scopes) of its own.
    ///
    /// ```no_run
    /// # use jenny_core::domain::{Membership, Scope};
    /// # use jenny_core::memory::Memory;
    /// # use jenny_core::port::StoreScopes;
    /// # fn wire(mut server: jenny_server::JennyServer) -> anyhow::Result<()> {
    /// // `postgres.documents::<Scope>()` or `nats.kv::<Scope>()` alike.
    /// server.with_scopes(StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new()))?;
    /// let scopes = server.scope_admin()?.expect("just configured");
    /// # Ok(()) }
    /// ```
    ///
    /// They are attached to the [`security.policies`](Self::policies) authorizer, which
    /// then adds them to every request (see
    /// [`jenny_security::authorization`](jenny_security::authorization#scopes)), so
    /// `security.policies` is required, and its schema, if any, must declare `Scope`.
    /// `bind` loads them, and they are re-read every `security.scopes.refresh_interval`
    /// (10 s) until shutdown, and right after each write through
    /// [`scope_admin`](Self::scope_admin) or the `scopes` endpoint group. If none has
    /// loaded for `security.scopes.max_staleness` (5 min), no request is allowed: each is
    /// answered as unavailable (503 with `Retry-After` the refresh interval), and
    /// readiness reports the `scopes` check failing, until one does.
    ///
    /// `security.scopes.store` configures the stores instead (`memory`, the tables
    /// [`jenny_scopes`](crate::scopes::SCOPES_TABLE) and
    /// [`jenny_scope_memberships`](crate::scopes::MEMBERSHIPS_TABLE), or the buckets
    /// `<namespace>-scopes` and `<namespace>-scope-memberships`); setting both is an
    /// error.
    #[cfg(feature = "security")]
    pub fn with_scopes(
        &mut self,
        scopes: impl jenny_core::port::Scopes,
    ) -> anyhow::Result<&mut Self> {
        if self.scopes.is_some() {
            anyhow::bail!("stored scopes are configured already");
        }
        if self
            .config
            .security
            .scopes
            .as_ref()
            .is_some_and(|config| config.store.is_some())
        {
            anyhow::bail!(
                "`security.scopes.store` is set and `with_scopes` was called: choose one"
            );
        }
        self.attach_scopes(Arc::new(scopes), true)?;
        Ok(self)
    }

    /// Attach `scopes` to the `security.policies` authorizer, with the configured
    /// freshness.
    #[cfg(feature = "security")]
    fn attach_scopes(
        &mut self,
        scopes: Arc<dyn jenny_core::port::Scopes>,
        given: bool,
    ) -> anyhow::Result<()> {
        let Some(policies) = &self.policies else {
            anyhow::bail!(
                "stored scopes need `security.policies`: they are attached to the Cedar \
                 authorizer the policies configure"
            );
        };
        let settings = self
            .config
            .security
            .scopes
            .clone()
            .unwrap_or_default()
            .settings()
            .map_err(|e| anyhow::anyhow!("invalid `security.scopes`: {e}"))?;
        policies
            .use_scopes(scopes.clone(), settings)
            .map_err(|e| anyhow::anyhow!("could not attach the stored scopes: {e}"))?;
        self.scopes = Some((scopes, given));
        Ok(())
    }

    /// The stores `security.scopes.store` names, built and attached the first time.
    #[cfg(feature = "security")]
    fn configured_scopes(&mut self) -> anyhow::Result<Option<Arc<dyn jenny_core::port::Scopes>>> {
        use jenny_core::domain::{Membership, Scope};
        use jenny_security::ScopeStore;
        if let Some((scopes, _)) = &self.scopes {
            return Ok(Some(scopes.clone()));
        }
        let Some(config) = self.config.security.scopes.clone() else {
            return Ok(None);
        };
        let Some(store) = config.store else {
            anyhow::bail!(
                "`security.scopes` names no `store`, and `with_scopes` was not called: set \
                 `security.scopes.store` (memory, postgres or nats), or call \
                 `JennyServer::with_scopes`"
            );
        };
        let scopes: Arc<dyn jenny_core::port::Scopes> = match store {
            ScopeStore::Memory => Arc::new(jenny_core::port::StoreScopes::new(
                jenny_core::memory::Memory::<Scope>::new(),
                jenny_core::memory::Memory::<Membership>::new(),
            )),
            ScopeStore::Postgres => self.postgres_scopes()?,
            ScopeStore::Nats => self.nats_scopes()?,
        };
        self.attach_scopes(scopes.clone(), false)?;
        let links: Arc<dyn jenny_core::port::PolicyLinks> = match store {
            ScopeStore::Memory => Arc::new(jenny_core::port::StorePolicyLinks::new(
                jenny_core::memory::Memory::<jenny_core::domain::PolicyLink>::new(),
            )),
            ScopeStore::Postgres => self.postgres_policy_links()?,
            ScopeStore::Nats => self.nats_policy_links()?,
        };
        self.attach_policy_links(links)?;
        info!(?store, "stored scopes and policy links configured");
        Ok(Some(scopes))
    }

    /// Where links of delegable Cedar templates live (ADR-025), beside the scopes given
    /// to [`with_scopes`](Self::with_scopes), which must come first: a
    /// [`StorePolicyLinks`](jenny_core::port::StorePolicyLinks) over a store the service
    /// chose, or a [`PolicyLinks`](jenny_core::port::PolicyLinks) of its own.
    ///
    /// ```no_run
    /// # use jenny_core::domain::{Membership, PolicyLink, Scope};
    /// # use jenny_core::memory::Memory;
    /// # use jenny_core::port::{StorePolicyLinks, StoreScopes};
    /// # fn wire(mut server: jenny_server::JennyServer) -> anyhow::Result<()> {
    /// server.with_scopes(StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new()))?;
    /// // `postgres.documents::<PolicyLink>()` or `nats.kv::<PolicyLink>()` alike.
    /// server.with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))?;
    /// let delegation = server.policy_delegation()?.expect("just configured");
    /// # Ok(()) }
    /// ```
    ///
    /// They are attached to the [`security.policies`](Self::policies) authorizer, read
    /// with the scopes and as fresh as they are, and linked into its policy set (see
    /// [`jenny_security::authorization`](jenny_security::authorization#delegation)).
    /// [`policy_delegation`](Self::policy_delegation) hands out the use cases, and the
    /// `scopes` endpoint group serves them under `<framework_path>/scopes/{id}/links`.
    ///
    /// With `security.scopes.store`, links live in the same backend unasked (`memory`,
    /// the table [`jenny_policy_links`](crate::scopes::POLICY_LINKS_TABLE), or the bucket
    /// `<namespace>-policy-links`), and this is an error. Without either, scopes work
    /// and nothing can be delegated.
    #[cfg(feature = "security")]
    pub fn with_policy_links(
        &mut self,
        links: impl jenny_core::port::PolicyLinks,
    ) -> anyhow::Result<&mut Self> {
        if self.policy_links.is_some() {
            anyhow::bail!("policy links are configured already");
        }
        match &self.scopes {
            Some((_, true)) => {}
            Some((_, false)) => anyhow::bail!(
                "`security.scopes.store` keeps policy links beside the scopes; \
                 `with_policy_links` is for scopes given to `with_scopes`"
            ),
            None => anyhow::bail!("policy links need stored scopes: call `with_scopes` first"),
        }
        self.attach_policy_links(Arc::new(links))?;
        Ok(self)
    }

    /// Attach `links` to the `security.policies` authorizer, which has the scopes.
    #[cfg(feature = "security")]
    fn attach_policy_links(
        &mut self,
        links: Arc<dyn jenny_core::port::PolicyLinks>,
    ) -> anyhow::Result<()> {
        let Some(policies) = &self.policies else {
            anyhow::bail!("policy links need `security.policies`");
        };
        policies
            .use_policy_links(links.clone())
            .map_err(|e| anyhow::anyhow!("could not attach the policy links: {e}"))?;
        self.policy_links = Some(links);
        Ok(())
    }

    #[cfg(all(feature = "security", feature = "persistence"))]
    fn postgres_policy_links(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::PolicyLinks>> {
        use jenny_core::domain::PolicyLink;
        match self.postgres()? {
            Some(postgres) => Ok(Arc::new(jenny_core::port::StorePolicyLinks::new(
                postgres.documents_in::<PolicyLink>(crate::scopes::POLICY_LINKS_TABLE),
            ))),
            None => anyhow::bail!(
                "`security.scopes.store: postgres` needs `persistence.postgres.url` \
                 (JENNY__PERSISTENCE__POSTGRES__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "persistence")))]
    fn postgres_policy_links(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::PolicyLinks>> {
        anyhow::bail!("`security.scopes.store: postgres` needs jenny's `persistence` feature")
    }

    #[cfg(all(feature = "security", feature = "messaging"))]
    fn nats_policy_links(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::PolicyLinks>> {
        use jenny_core::domain::PolicyLink;
        let namespace = self.namespace();
        match self.nats() {
            Some(nats) => Ok(Arc::new(jenny_core::port::StorePolicyLinks::new(
                nats.kv_in::<PolicyLink>(&crate::scopes::policy_links_bucket(&namespace)),
            ))),
            None => anyhow::bail!(
                "`security.scopes.store: nats` needs `messaging.nats.url` \
                 (JENNY__MESSAGING__NATS__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "messaging")))]
    fn nats_policy_links(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::PolicyLinks>> {
        anyhow::bail!("`security.scopes.store: nats` needs jenny's `messaging` feature")
    }

    /// The delegation use cases over the stored scopes and policy links
    /// ([`with_policy_links`](Self::with_policy_links), or `security.scopes.store`), for
    /// routes, tasks and handlers of the service's own: each link is applied by this
    /// replica's authorizer at once. They link what the `security.policies` authorizer
    /// says is delegable, and hold each scope to `security.scopes.max_links_per_scope`
    /// (100). Their events go where [`scope_admin`](Self::scope_admin)'s do. `None`
    /// without policy links.
    #[cfg(feature = "security")]
    pub fn policy_delegation(
        &mut self,
    ) -> anyhow::Result<Option<jenny_core::delegation::Delegation>> {
        let Some(scopes) = self.configured_scopes()? else {
            return Ok(None);
        };
        let (Some(links), Some(policies)) = (self.policy_links.clone(), self.policies.clone())
        else {
            return Ok(None);
        };
        let max = self.config.security.scopes.as_ref().map_or(
            jenny_core::delegation::DEFAULT_MAX_LINKS_PER_SCOPE,
            |config| config.links_per_scope(),
        );
        Ok(Some(
            jenny_core::delegation::Delegation::new(
                scopes,
                links,
                policies.clone(),
                self.scope_events()?,
            )
            .with_listener(policies)
            .with_max_links_per_scope(max),
        ))
    }

    #[cfg(all(feature = "security", feature = "persistence"))]
    fn postgres_scopes(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Scopes>> {
        use jenny_core::domain::{Membership, Scope};
        match self.postgres()? {
            Some(postgres) => Ok(Arc::new(jenny_core::port::StoreScopes::new(
                postgres.documents_in::<Scope>(crate::scopes::SCOPES_TABLE),
                postgres.documents_in::<Membership>(crate::scopes::MEMBERSHIPS_TABLE),
            ))),
            None => anyhow::bail!(
                "`security.scopes.store: postgres` needs `persistence.postgres.url` \
                 (JENNY__PERSISTENCE__POSTGRES__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "persistence")))]
    fn postgres_scopes(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Scopes>> {
        anyhow::bail!("`security.scopes.store: postgres` needs jenny's `persistence` feature")
    }

    #[cfg(all(feature = "security", feature = "messaging"))]
    fn nats_scopes(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Scopes>> {
        use jenny_core::domain::{Membership, Scope};
        let namespace = self.namespace();
        match self.nats() {
            Some(nats) => Ok(Arc::new(jenny_core::port::StoreScopes::new(
                nats.kv_in::<Scope>(&crate::scopes::scopes_bucket(&namespace)),
                nats.kv_in::<Membership>(&crate::scopes::memberships_bucket(&namespace)),
            ))),
            None => anyhow::bail!(
                "`security.scopes.store: nats` needs `messaging.nats.url` \
                 (JENNY__MESSAGING__NATS__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "messaging")))]
    fn nats_scopes(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Scopes>> {
        anyhow::bail!("`security.scopes.store: nats` needs jenny's `messaging` feature")
    }

    /// The scope use cases over the stored scopes ([`with_scopes`](Self::with_scopes) or
    /// `security.scopes.store`), for routes, tasks and handlers of the service's own:
    /// each write is seen by this replica's authorizer at once. With policy links, they
    /// refuse to delete a scope a link names, so call
    /// [`with_policy_links`](Self::with_policy_links) first. Their events go through
    /// [`events`](Self::events) with `messaging`, and are logged at `debug` without it
    /// (a Postgres store with an outbox commits them either way). `None` without scopes.
    #[cfg(feature = "security")]
    pub fn scope_admin(&mut self) -> anyhow::Result<Option<jenny_core::scopes::ScopeAdmin>> {
        let Some(scopes) = self.configured_scopes()? else {
            return Ok(None);
        };
        let mut admin = jenny_core::scopes::ScopeAdmin::new(scopes, self.scope_events()?);
        if let Some(policies) = &self.policies {
            // Merging asks which policies name the scopes.
            admin = admin
                .with_listener(policies.clone())
                .with_scope_policies(policies.clone());
        }
        // A scope a link names is not deleted, so its id can never revive the link.
        if let Some(links) = &self.policy_links {
            admin = admin.with_policy_links(links.clone());
        }
        Ok(Some(admin))
    }

    #[cfg(all(feature = "security", feature = "messaging"))]
    fn scope_events(&mut self) -> anyhow::Result<jenny_core::port::Events> {
        self.events()
    }

    #[cfg(all(feature = "security", not(feature = "messaging")))]
    fn scope_events(&mut self) -> anyhow::Result<jenny_core::port::Events> {
        Ok(jenny_core::port::Events::new(Arc::new(LoggedEvents)))
    }

    /// The signing keys from `security.signed_keys`, for an
    /// [`AuthenticationConfig`](jenny_security::AuthenticationConfig) to verify signed
    /// API keys with ([`with_signed_keys_enabled`](jenny_security::AuthenticationConfig::with_signed_keys_enabled)).
    /// `None` when the section is not set. See [`keys`](crate::keys).
    ///
    /// With `security.signed_keys.revocation`, they carry the revocation list, which
    /// `bind` loads from its store and keeps fresh until shutdown: a revoked key, and
    /// under `on_stale: closed` every key while the list is too stale, fails to verify.
    #[cfg(feature = "security")]
    pub fn signed_keys(
        &self,
    ) -> Option<Arc<jenny_security::authentication::signed_key::SignedKeys>> {
        self.signed_keys.clone()
    }

    /// The identity attribute schema from `security.identity.attributes` (ADR-024), or
    /// `None` without one. Give it to
    /// [`CedarAuthorizer::with_identity_schema`](jenny_security::CedarAuthorizer::with_identity_schema)
    /// before `with_schema`, so that Cedar's `User` and `Certificate` types are generated
    /// from it.
    #[cfg(feature = "security")]
    pub fn identity_schema(&self) -> Option<&Arc<jenny_security::IdentitySchema>> {
        self.identity_schema.as_ref()
    }

    /// `authenticator`, resolving the principals it returns through
    /// `security.identity.attributes` when that is configured: the declared attributes
    /// from their sources, and nothing else (an
    /// [`IdentityAuthenticator`](jenny_security::IdentityAuthenticator)). Without the
    /// section, `authenticator` itself, so principals are exactly as it makes them.
    ///
    /// Wrap the authenticator once, and give the result to the REST adapters'
    /// `Authentication` layer and to [`with_authenticator`](Self::with_authenticator)
    /// alike; wrapped twice, the second pass would see only the declared attributes.
    /// An authenticator left unwrapped hands the authorizer raw claims under the declared
    /// names, which it cannot tell from resolved ones.
    ///
    /// A key minted over `POST <framework_path>/keys` by a caller resolved here carries a
    /// snapshot of the caller's resolved attributes, with claimed values kept apart. Per
    /// attribute, `on_api_key` decides whether that snapshot stands (`snapshot`, the
    /// default) or the owner's stored profile is read at use (`reread`); see
    /// [`jenny_security::identity`]'s *API keys*.
    ///
    /// With [`with_profiles`](Self::with_profiles), which must come first, `profile`
    /// sources and `user_editable` attributes read each principal's stored profile,
    /// through the `security.identity.profiles` cache. For a signed key's owner it is
    /// read only for `on_api_key: reread` attributes; otherwise the key's snapshot stands
    /// and no store is asked.
    ///
    /// With `security.identity.userinfo`, `userinfo` sources read the identity
    /// provider's `userinfo` answer for the request's bearer token (see
    /// [`jenny_security::userinfo`]); never for an API key or a certificate.
    #[cfg(feature = "security")]
    pub fn identity_authenticator(
        &self,
        authenticator: Arc<dyn jenny_core::port::outbound::Authenticator>,
    ) -> Arc<dyn jenny_core::port::outbound::Authenticator> {
        match &self.identity_schema {
            Some(schema) => {
                self.identity_resolved
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                let mut resolving =
                    jenny_security::IdentityAuthenticator::new(authenticator, schema.clone());
                if let Some(profiles) = &self.profiles {
                    resolving = resolving.with_profiles(profiles.clone());
                }
                if let Some(userinfo) = &self.userinfo {
                    resolving = resolving.with_userinfo(userinfo.clone());
                }
                Arc::new(resolving)
            }
            None => authenticator,
        }
    }

    /// The identity provider's token introspection from
    /// `security.identity.introspection` (ADR-024), with its client secret read, or
    /// `None` without the section. Give it to
    /// [`AuthenticationConfig::with_introspection_enabled`](jenny_security::AuthenticationConfig::with_introspection_enabled),
    /// and opaque bearer tokens authenticate through it (see
    /// [`jenny_security::authentication::introspection`]).
    #[cfg(feature = "security")]
    pub fn introspection(&self) -> Option<Arc<jenny_security::Introspection>> {
        self.introspection.clone()
    }

    /// How client certificates authenticate, from `security.certificates` (ADR-023), or
    /// `None` without the section: the field that names a machine certificate, and the
    /// CAs in `user_issuers`, whose files were read and parsed once, when the server was
    /// built (one that did not load stopped it, naming the file). Attach the service's
    /// [`CertificateUsers`](jenny_security::authentication::certificate::CertificateUsers)
    /// resolver, then give it to
    /// [`AuthenticationConfig::with_certificates_enabled`](jenny_security::AuthenticationConfig::with_certificates_enabled):
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_security::AuthenticationConfig;
    /// # use jenny_security::authentication::certificate::CertificateUsers;
    /// # fn wire(server: &jenny_server::JennyServer, directory: Arc<dyn CertificateUsers>) -> anyhow::Result<()> {
    /// let mut authentication = AuthenticationConfig::default();
    /// if let Some(certificates) = server.certificates()? {
    ///     authentication =
    ///         authentication.with_certificates_enabled(certificates.with_users(directory));
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// With `user_issuers` and no resolver attached, a certificate those CAs issued is
    /// refused (401): this section cannot see whether the service attached one.
    #[cfg(feature = "security")]
    pub fn certificates(
        &self,
    ) -> anyhow::Result<Option<jenny_security::authentication::certificate::CertificateAuthConfig>>
    {
        Ok(self.certificates.clone())
    }

    /// Where principals' stored profiles live (ADR-024): a
    /// [`StoreProfiles`](jenny_core::port::StoreProfiles) over the store the service
    /// already has, or an adapter of its own over a directory.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_core::domain::Profile;
    /// # use jenny_core::memory::Memory;
    /// # use jenny_core::port::StoreProfiles;
    /// # use jenny_server::JennyServer;
    /// # fn wire(mut server: JennyServer, inner: Arc<dyn jenny_security::Authenticator>) -> anyhow::Result<()> {
    /// // `postgres.documents::<Profile>()` or `nats.kv::<Profile>()` alike.
    /// server.with_profiles(StoreProfiles::new(Memory::<Profile>::new()))?;
    /// let authenticator = server.identity_authenticator(inner); // after with_profiles
    /// server.with_authenticator(authenticator.clone());
    /// # Ok(()) }
    /// ```
    ///
    /// They are what `{ profile: <name> }` sources and `user_editable` attributes in
    /// `security.identity.attributes` read, through a per-principal cache
    /// (`security.identity.profiles`: `cache_ttl`, default 60 s; `failure_ttl`, 5 s). A
    /// schema that reads them without this call stops the service at startup.
    ///
    /// With an [authenticator](Self::with_authenticator) and an
    /// [authorizer](Self::with_authorizer) too, users read and set their own
    /// `user_editable` attributes at `GET` and `PATCH <framework_path>/me/profile` (see
    /// [`profile`](crate::profile)). Admins write either map through
    /// [`user_profiles`](Self::user_profiles), from routes of their own.
    ///
    /// Fails when [`identity_authenticator`](Self::identity_authenticator) already
    /// wrapped an authenticator: it would not read them.
    #[cfg(feature = "security")]
    pub fn with_profiles(
        &mut self,
        profiles: impl jenny_core::port::Profiles,
    ) -> anyhow::Result<&mut Self> {
        if self
            .identity_resolved
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            anyhow::bail!(
                "with_profiles() must come before identity_authenticator(): an authenticator \
                 was already wrapped without them"
            );
        }
        self.profiles = Some(Arc::new(jenny_security::CachedProfiles::new(
            Arc::new(profiles),
            self.config.security.identity.profiles,
        )));
        Ok(self)
    }

    /// The stored profiles given to [`with_profiles`](Self::with_profiles), behind their
    /// cache, or `None`. A write through it is seen by this process at once.
    #[cfg(feature = "security")]
    pub fn profiles(&self) -> Option<Arc<jenny_security::CachedProfiles>> {
        self.profiles.clone()
    }

    /// The profile use cases over [`profiles`](Self::profiles), checking values against
    /// `security.identity.attributes`: for an admin route of the service's own
    /// ([`UserProfiles::update`](jenny_security::UserProfiles::update), gated by Cedar's
    /// `"write-profile"`). `None` without `with_profiles`.
    #[cfg(feature = "security")]
    pub fn user_profiles(&self) -> Option<jenny_security::UserProfiles> {
        let profiles = self.profiles.clone()?;
        Some(jenny_security::UserProfiles::new(
            profiles,
            self.identity_schema.clone().unwrap_or_default(),
        ))
    }

    /// What the framework's own authenticated endpoints, `POST <framework_path>/keys`
    /// and `<framework_path>/me/profile`, authenticate their callers with. Usually the same authenticator the REST
    /// adapters use, wrapped by [`identity_authenticator`](Self::identity_authenticator).
    /// Without it, and an [authorizer](Self::with_authorizer), keys are not minted over
    /// HTTP.
    #[cfg(feature = "security")]
    pub fn with_authenticator(
        &mut self,
        authenticator: Arc<dyn jenny_core::port::outbound::Authenticator>,
    ) -> &mut Self {
        self.authenticator = Some(authenticator);
        self
    }

    /// The authorizer given to [`with_authorizer`](Self::with_authorizer), else the one
    /// `security.policies` configures ([`policies`](Self::policies)), if any.
    pub fn authorizer(&self) -> Option<&Arc<dyn jenny_core::port::outbound::Authorizer>> {
        self.authorizer.as_ref()
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// What use cases publish events through: [`Events`](jenny_core::port::Events) over
    /// the in-process bus, with the enrichers `messaging.events.headers` turns on
    /// (`caller`, `source`; both off by default).
    ///
    /// The broker starts on the first call and stops when the server does. Available
    /// during wiring, which is the point — use cases need it before anything is served.
    /// Add enrichers of your own after the configured ones:
    ///
    /// ```no_run
    /// # use jenny_core::port::{Context, Headers};
    /// # use jenny_server::JennyServer;
    /// # struct Notes; impl Notes { fn new(_: jenny_core::port::Events) -> Self { Notes } }
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// let events = server.events()?.enriched_with(|cx: &Context, headers: &mut Headers| {
    ///     headers.insert("region", "eu-1");
    /// });
    /// let notes = Notes::new(events);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Each call returns a new `Events` with the configured enrichers only. Use the same
    /// one for every use case whose events should carry your own.
    ///
    /// Fails only when there is no tokio runtime to run the broker's event loop on.
    #[cfg(feature = "messaging")]
    pub fn events(&mut self) -> anyhow::Result<jenny_core::port::Events> {
        let mut events = jenny_core::port::Events::new(self.publisher()?);
        let headers = &self.config.messaging.events.headers;
        if headers.caller {
            events = events.enriched_with(jenny_core::port::Caller);
        }
        if headers.source {
            events = events.enriched_with(jenny_core::port::Source::new(
                &self.service.name,
                &self.service.version,
            ));
        }
        if headers.trace {
            events = events.enriched_with(jenny_core::port::TraceContext);
        }
        Ok(events)
    }

    /// The bus itself, unenriched: what the outbox relay forwards to, because what it
    /// replays was enriched when it was raised.
    #[cfg(feature = "messaging")]
    fn publisher(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::outbound::EventPublisher>> {
        self.ensure_broker()?;
        Ok(self.events.clone().expect("broker was just started"))
    }

    /// The event feed stream adapters follow events through (ADR-022): a
    /// [`StreamHub`](jenny_messaging::StreamHub), built on the first call and shared after
    /// it, on the source `server.streams.source` names
    /// ([`StreamsConfig`](crate::StreamsConfig)):
    ///
    /// - `bus` (the default): the in-process bus. It sees this replica's events only.
    /// - `{ nats: { stream: <name> } }`: what the service's
    ///   [`NatsGateway`](jenny_messaging::nats::NatsGateway) publishes to that stream, on
    ///   every replica, through a plain subscription per event name over the service's
    ///   NATS connection, and nothing from the bus. A kind the gateway does not forward is
    ///   never streamed. `bind` refuses to start unless the NATS server requires
    ///   authentication; the subscriptions are dropped at shutdown before the connection
    ///   closes.
    ///
    /// It matches scope filters through the [`security.policies`](Self::policies)
    /// authorizer, so with stored scopes ([`with_scopes`](Self::with_scopes) or
    /// `security.scopes.store`) a scope takes in the scopes below it, from the snapshot
    /// requests are authorized with, and scope-filtered feeds end when that snapshot is
    /// stale. Without them, a scope matches itself only
    /// ([`ExactScopes`](jenny_core::port::ExactScopes)).
    ///
    /// The feed does not authorize. Its queues hold `server.streams.queue` events per
    /// subscriber (64 by default).
    ///
    /// With `streams`, using it also merges Cedar's `subscribe` action into the
    /// policies' schema when they have one (see
    /// [`stream_resource_kinds`](Self::stream_resource_kinds)).
    ///
    /// ```no_run
    /// # use jenny_core::port::{Context, FeedFilter, FeedRequest};
    /// # use jenny_server::JennyServer;
    /// # async fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// let feed = server.feed()?;
    /// let request = FeedRequest::new(["note.updated"], FeedFilter::Resource("n-1".into()))?;
    /// let notes = feed.subscribe(request, &Context::new()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Fails when there is no tokio runtime to run the broker's event loop on, or, with
    /// the `nats` source, without `messaging.nats.url`.
    #[cfg(feature = "messaging")]
    pub fn feed(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::EventFeed>> {
        if let Some(feed) = &self.feed {
            return Ok(feed.clone());
        }
        // Changed only with `security`, which may be off.
        #[allow(unused_mut)]
        let mut hub = match self.config.server.streams.source.clone() {
            crate::config::StreamSource::Bus => {
                self.ensure_broker()?;
                let shared = self.broker.clone().expect("broker was just started");
                jenny_messaging::StreamHub::on_bus(self.namespace(), move |listener| {
                    add_consumer(&shared, listener).map(drop)
                })
            }
            crate::config::StreamSource::Nats { stream } => {
                let nats = self
                    .nats()
                    .ok_or_else(|| anyhow::anyhow!(NATS_SOURCE_WITHOUT_NATS))?;
                jenny_messaging::StreamHub::on_nats(&nats, stream, self.namespace())
            }
        };
        #[cfg(feature = "security")]
        if let Some(policies) = &self.policies {
            // Without stored scopes it matches a scope to itself, as `ExactScopes` does;
            // scopes attached later are seen as soon as they load.
            hub = hub.with_scope_tree(policies.clone());
        }
        let hub = Arc::new(hub.with_capacity(self.config.server.streams.queue));
        self.feed = Some(hub.clone());
        Ok(hub)
    }

    /// The resource types this service's resource streams ask Cedar's `subscribe` about:
    /// the kinds its loaders build (`Resource::new("Note", …)`, see
    /// [`EventStream::for_resource`](jenny_core::streams::EventStream::for_resource)),
    /// and those its live resources' reads return
    /// ([`LiveResource::of`](jenny_core::streams::LiveResource::of)).
    ///
    /// Once [`feed`](Self::feed) is used, or this is called, and the policies have a
    /// schema, `bind` merges the declaration of `subscribe` into it, as it merges gRPC's
    /// methods. A service whose streams follow an `EventFeed` of its own calls this (with
    /// no kinds, if its streams are scope or unscoped streams only) to get it. For `User`,
    /// `System` and `Certificate` (which the schema declares) on `Scope`, `Adapter` and
    /// these kinds
    /// ([`subscribe_schema_fragment_for`](jenny_core::streams::subscribe_schema_fragment_for)).
    /// Cedar declares an action once, so a service lists its kinds here rather than
    /// declaring `subscribe` itself; its schema declares the types, and `Scope`.
    /// Without a schema, nothing needs declaring.
    ///
    /// ```no_run
    /// # fn wire(server: jenny_server::JennyServer) -> jenny_server::JennyServer {
    /// server.stream_resource_kinds(["Note"])
    /// # }
    /// ```
    #[cfg(feature = "streams")]
    pub fn stream_resource_kinds(
        mut self,
        kinds: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.stream_resource_kinds
            .extend(kinds.into_iter().map(Into::into));
        self
    }

    /// Subscribe a listener to the in-process bus.
    ///
    /// Each listener is its own small outbound effect, and one published event reaches
    /// every listener whose topic pattern matches. Adding one is additive: nothing that
    /// publishes needs to know it exists.
    ///
    /// ```no_run
    /// # use jenny_server::JennyServer;
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// # #[derive(Debug)] struct AuditLog;
    /// # #[async_trait::async_trait]
    /// # impl topmesys::EventConsumer for AuditLog {
    /// #     type Topic = ();
    /// #     fn subscriptions(&self) -> topmesys::Subscriptions<()> { "my-notes.note.*".into() }
    /// #     async fn handle_event(&self, _: &(), _: &topmesys::Delivery) -> Result<(), topmesys::HandlerError> { Ok(()) }
    /// # }
    /// server.subscribe(AuditLog)?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "messaging")]
    pub fn subscribe(
        &mut self,
        listener: impl topmesys::EventConsumer,
    ) -> anyhow::Result<&mut Self> {
        self.ensure_broker()?;
        let consumer = std::any::type_name_of_val(&listener);
        add_consumer(
            self.broker.as_ref().expect("broker was just started"),
            listener,
        )?;
        info!(consumer, "subscribed event listener");
        Ok(self)
    }

    /// Handle events of the in-process bus whose topic matches `pattern`
    /// (`"my-notes.note.*"`) with a typed handler: a
    /// [`Handler`](jenny_messaging::inbound::Handler), or a closure taking the message and
    /// its [`Context`](jenny_core::port::Context) by value.
    ///
    /// The payload is decoded as JSON into the handler's type. The handler runs as
    /// `System[<service_name>/events]`, or as the event's caller under
    /// `principal: envelope` (in `messaging.inbound`, or in its `subscriptions` entry whose
    /// `subject` is `pattern`); bus headers are always trusted. Its context carries the
    /// event's correlation id as request id, the [authorizer](Self::with_authorizer), and
    /// an [`InboundEvent`](jenny_core::port::InboundEvent). An `Unavailable` failure (an
    /// authorizer or identity source that cannot answer now) is retried after its
    /// `retry_after`, up to `messaging.inbound.max_deliver` calls (or the `max_deliver` of
    /// the `subscriptions` entry whose `subject` is `pattern`), without holding up the
    /// publisher, at most 1024 at a time across the handlers, and given up at the drain
    /// deadline on shutdown; then the event is dropped, logged and counted in
    /// `jenny.events.dropped`. Any other failure or an undecodable payload is logged with
    /// the event id and name, and not retried.
    ///
    /// ```no_run
    /// # use jenny_core::domain::DomainError;
    /// # use jenny_core::port::Context;
    /// # use jenny_server::JennyServer;
    /// # #[derive(serde::Deserialize)] struct NoteArchived { id: String }
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// server.handle("my-notes.note.archived", |event: NoteArchived, cx: Context| async move {
    ///     tracing::info!(note = event.id, by = %cx.require_principal()?, "archived");
    ///     Ok::<(), DomainError>(())
    /// })?;
    /// # Ok(()) }
    /// ```
    ///
    /// The raw [`subscribe`](Self::subscribe) stays for listeners that want the message
    /// itself.
    #[cfg(feature = "messaging")]
    pub fn handle<M, K>(
        &mut self,
        pattern: &str,
        handler: impl jenny_messaging::inbound::IntoHandler<M, K>,
    ) -> anyhow::Result<&mut Self> {
        use jenny_messaging::inbound::{BusHandler, Dispatch, Dispatcher};
        self.ensure_broker()?;
        let dispatcher = Dispatcher::new(self.system_principal("events"), true)
            .with_authorizer(self.authorizer.clone())
            .with_policy(self.config.messaging.inbound.principal(pattern))?;
        let handler = BusHandler::new(pattern, Dispatch::new(handler), dispatcher)
            .with_max_deliver(self.config.messaging.inbound.failures(pattern).max_deliver)
            .with_retries(self.bus_retries.clone());
        add_consumer(
            self.broker.as_ref().expect("broker was just started"),
            handler,
        )?;
        self.handlers_registered = true;
        info!(pattern, "registered bus event handler");
        Ok(self)
    }

    /// The service's NATS connection, from `messaging.nats`, or `None` when no URL is
    /// configured. The key-value stores and the gateway share it.
    ///
    /// It connects on first use, so it is available during wiring. Before the socket is
    /// bound, the runtime connects — whenever a URL is configured, even if this was never
    /// called — opens or creates the bucket of every store handed out, named
    /// `<namespace>-<kind>` (the namespace being `messaging.namespace` or the service
    /// name), and registers a `nats` readiness check. A server that refuses the
    /// connection stops the service there, with its reason.
    ///
    /// `messaging.nats` configures TLS, a client certificate and credentials (ADR-031);
    /// see [`NatsConnectionConfig`](jenny_messaging::NatsConnectionConfig). The
    /// certificates and `.creds` it names are watched, and a rotation forces a reconnect.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_core::memory::Memory;
    /// # use jenny_core::port::Store;
    /// # use jenny_server::JennyServer;
    /// # #[derive(serde::Serialize, serde::Deserialize)] struct Session { id: String }
    /// # impl jenny_core::domain::Aggregate for Session { type Id = String; const KIND: &'static str = "session"; fn id(&self) -> String { self.id.clone() } }
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// let sessions: Arc<dyn Store<Session>> = match server.nats() {
    ///     Some(nats) => {
    ///         server.subscribe(nats.gateway("my-notes", "my-notes.*"))?; // events to JetStream
    ///         Arc::new(nats.kv::<Session>())
    ///     }
    ///     None => Arc::new(Memory::<Session>::new()),
    /// };
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "messaging")]
    pub fn nats(&mut self) -> Option<jenny_messaging::kv::Nats> {
        if self.nats.is_none() && self.config.messaging.nats.url.is_some() {
            let prefix = self.namespace();
            info!(prefix, "nats configured");
            let config = self.config.messaging.nats.clone();
            self.nats = Some(match self.nats_options.clone() {
                Some(hook) => {
                    jenny_messaging::kv::Nats::with_options(config, prefix, move |o| hook(o))
                }
                None => jenny_messaging::kv::Nats::new(config, prefix),
            });
        }
        self.nats.clone()
    }

    /// Adjust the [`ConnectOptions`](async_nats::ConnectOptions) built from
    /// `messaging.nats` before the connection is made, for credentials the configuration
    /// cannot name — from Vault, a cloud secret manager, a sidecar's socket.
    ///
    /// The hook receives the options built from the section and returns the ones to
    /// connect with. It may extend or replace them; replacing them is the only way to
    /// set an auth callback, which async-nats offers only as a constructor. Replacing
    /// them also drops the event callback jenny installs, so the `nats` stream source
    /// (`server.streams.source`) then logs no warning when it resubscribes after a
    /// reconnect. It runs
    /// again before each attempt to make the first connection. The files the section
    /// names are the only ones watched for rotation.
    ///
    /// ```no_run
    /// # use std::path::PathBuf;
    /// # use jenny_server::JennyServer;
    /// use async_nats::ConnectOptions;
    /// # mod vault { pub async fn nats_auth(_: Vec<u8>) -> Result<async_nats::Auth, async_nats::AuthError> { unimplemented!() } }
    /// # fn wire(mut server: JennyServer, cert: PathBuf, key: PathBuf) -> anyhow::Result<()> {
    /// server.nats_options(move |_options: ConnectOptions| {
    ///     ConnectOptions::with_auth_callback(|nonce| vault::nats_auth(nonce))
    ///         .require_tls(true)
    ///         .add_client_certificate(cert.clone(), key.clone())
    /// })?;
    /// let nats = server.nats();
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Fails when [`nats`](Self::nats) has already built the connection: the stores and
    /// gateways handed out would use options this hook never saw.
    ///
    /// `ConnectOptions` is async-nats's own type, so a new async-nats major is a breaking
    /// change of this method.
    #[cfg(feature = "messaging")]
    pub fn nats_options(
        &mut self,
        options: impl Fn(async_nats::ConnectOptions) -> async_nats::ConnectOptions
        + Send
        + Sync
        + 'static,
    ) -> anyhow::Result<&mut Self> {
        if self.nats.is_some() {
            anyhow::bail!(
                "nats_options() must come before nats(): the NATS connection was already \
                 built, and the stores and gateways handed out would not use these options"
            );
        }
        self.nats_options = Some(Arc::new(options));
        Ok(self)
    }

    /// The object store blobs live in, from `objects.url`, or `None` when no URL is
    /// configured.
    ///
    /// `s3://bucket[/prefix]` for S3 and everything that speaks it, configured by
    /// `objects.options` over the standard `AWS_*` variables; `file:///directory` or
    /// `memory://` for development. The first call builds it and registers an `objects`
    /// readiness check, which fails while the bucket cannot be listed.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_core::memory::MemoryBlobs;
    /// # use jenny_core::port::Blobs;
    /// # use jenny_server::JennyServer;
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// let attachments: Arc<dyn Blobs> = match server.objects()? {
    ///     Some(objects) => objects,
    ///     None => Arc::new(MemoryBlobs::new()),
    /// };
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Fails when the URL or an option does not parse.
    #[cfg(feature = "objects")]
    pub fn objects(&mut self) -> anyhow::Result<Option<Arc<jenny_objects::ObjectBlobs>>> {
        if self.objects.is_none() && self.config.objects.url.is_some() {
            let objects = Arc::new(
                jenny_objects::ObjectBlobs::from_config(&self.config.objects)
                    .map_err(|e| e.context("configuring the object store from `objects`"))?,
            );
            info!(store = ?objects, "object store configured");
            self.checks.push(Arc::new(objects.health_check()));
            self.objects = Some(objects);
        }
        Ok(self.objects.clone())
    }

    /// The prefix for event topics and NATS buckets: `messaging.namespace`, else the
    /// service name.
    ///
    /// An empty namespace would produce topics like `.note.created`, which the broker
    /// rejects as having an empty segment, so a blank one falls back too; the service
    /// name never is blank.
    #[cfg(feature = "messaging")]
    pub fn namespace(&self) -> String {
        self.config
            .messaging
            .namespace
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| self.service.name.clone())
    }

    /// Start the broker if it is not running yet.
    #[cfg(feature = "messaging")]
    fn ensure_broker(&mut self) -> anyhow::Result<()> {
        if self.broker.is_some() {
            return Ok(());
        }
        let namespace = self.namespace();
        let broker = topmesys::EventBroker::new(self.config.messaging.buffer_size).run()?;
        info!(
            namespace,
            buffer = self.config.messaging.buffer_size,
            "event broker started"
        );
        self.events = Some(Arc::new(jenny_messaging::EventBus::new(
            broker.get_sender(),
            namespace,
        )));
        self.broker = Some(Arc::new(std::sync::Mutex::new(Some(broker))));
        Ok(())
    }

    /// The Postgres pool configured under `persistence.postgres`, or `None` when no
    /// `url` is set.
    ///
    /// The pool connects lazily, so this is available during wiring without a database
    /// being up yet. The runtime then does the rest before it binds its socket: it runs
    /// the migrations given to [`Postgres::migrate`](jenny_persistence::Postgres::migrate),
    /// creates the tables of every document store handed out, and registers a
    /// `postgres` readiness check. A database that is down or a migration that fails
    /// stops the service at startup, not on its first request.
    ///
    /// `None` is what makes "it only needs configuration" work: the same build keeps its
    /// data in memory until a URL is configured.
    ///
    /// With `persistence.postgres.outbox`, the events a change raises are committed with
    /// it and forwarded to the event bus by a relay the runtime runs until shutdown
    /// (ADR-016).
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use jenny_core::domain::{Aggregate, ValueKind};
    /// # use jenny_core::memory::Memory;
    /// # use jenny_core::port::Store;
    /// # use jenny_server::JennyServer;
    /// # #[derive(serde::Serialize, serde::Deserialize)] struct Note { id: u32 }
    /// # impl Aggregate for Note { type Id = u32; const KIND: &'static str = "note"; fn id(&self) -> u32 { self.id } }
    /// # fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// const QUERYABLE: [(&str, ValueKind); 1] = [("title", ValueKind::Text)];
    ///
    /// let notes: Arc<dyn Store<Note>> = match server.postgres()? {
    ///     Some(postgres) => Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)),
    ///     None => Arc::new(Memory::<Note>::new().queryable(QUERYABLE)),
    /// };
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "persistence")]
    pub fn postgres(&mut self) -> anyhow::Result<Option<jenny_persistence::Postgres>> {
        if self.postgres.is_none() && self.config.persistence.postgres.url.is_some() {
            let postgres =
                jenny_persistence::Postgres::connect_lazy(&self.config.persistence.postgres)?;
            if self.config.persistence.postgres.outbox {
                #[cfg(feature = "messaging")]
                postgres.with_outbox(self.publisher()?);
                #[cfg(not(feature = "messaging"))]
                anyhow::bail!(
                    "persistence.postgres.outbox forwards to the event bus, which needs the \
                     `messaging` feature; without it, call `Postgres::with_outbox` with a \
                     publisher of your own"
                );
            }
            info!(
                max_connections = self.config.persistence.postgres.max_connections,
                outbox = postgres.has_outbox(),
                "postgres pool configured"
            );
            self.postgres = Some(postgres);
        }
        Ok(self.postgres.clone())
    }

    /// Configuration and shared resources for wiring adapters up.
    pub fn context(&self) -> &ServerContext {
        &self.context
    }

    pub fn context_mut(&mut self) -> &mut ServerContext {
        &mut self.context
    }

    /// Mount a REST driving adapter. Fails when another adapter already occupies the
    /// same base path, because the second one's routes would silently never match.
    pub fn register(mut self, adapter: RestAdapter) -> anyhow::Result<Self> {
        if let Some(existing) = self
            .rest_adapters
            .iter()
            .find(|a| a.path() == adapter.path())
        {
            anyhow::bail!(
                "cannot mount `{}` at `{}`: `{}` is already mounted there",
                adapter.name(),
                adapter.path(),
                existing.name()
            );
        }
        self.rest_adapters.push(adapter);
        Ok(self)
    }

    /// Register a gRPC driving adapter (ADR-021).
    ///
    /// Its services are served beside REST on the API listener, where a request whose
    /// `content-type` is `application/grpc…` reaches them before the REST router, or on
    /// `server.grpc.address` when that is set. Messages larger than
    /// `server.grpc.max_message_size` (default `server.body_limit`) are refused, unless
    /// the adapter set its own limit. Fails when another gRPC adapter has the same name;
    /// `bind` fails when a service is registered twice.
    ///
    /// With `security.policies` and a Cedar schema, the `GrpcService` entity type and an
    /// action per method are merged into the schema when it loads
    /// ([`GrpcAdapter::cedar_schema`](jenny_grpc::GrpcAdapter::cedar_schema)); the
    /// service's schema declares `User`, `Certificate`, `Resource` and `Adapter`, as for
    /// REST.
    ///
    /// With `streams`, the adapter's server-streaming methods count against
    /// `server.streams`' limits, the same count as the REST event streams, unless it was
    /// given limits of its own ([`GrpcAdapter::stream_limits`](jenny_grpc::GrpcAdapter::stream_limits)):
    /// turning `streams` on puts existing plain server streams under those limits too,
    /// by default 1000 per instance and 10 per principal. Without `streams`, its plain
    /// server streams are unlimited. Either way they end at their
    /// credential's expiry. Its event streams and live resources follow `feed()` like
    /// REST's, and `stream_resource_kinds` names their loaders' kinds for `subscribe`.
    #[cfg(feature = "grpc")]
    pub fn register_grpc(mut self, adapter: jenny_grpc::GrpcAdapter) -> anyhow::Result<Self> {
        if self
            .grpc_adapters
            .iter()
            .any(|registered| registered.name() == adapter.name())
        {
            anyhow::bail!(
                "a gRPC adapter named `{}` is registered already",
                adapter.name()
            );
        }
        self.grpc_adapters.push(adapter);
        Ok(self)
    }

    /// Register a messaging driving adapter.
    ///
    /// Every subject bound with [`MessagingAdapter::on`] is consumed: at `bind` the
    /// runtime creates or updates a durable pull consumer, `<service_name>-<adapter>`, on
    /// the adapter's [`stream`](MessagingAdapter::stream), over the shared NATS connection,
    /// and runs it until shutdown, configured by `messaging.inbound`. `bind` fails when
    /// such an adapter has no stream, the stream does not exist, or `messaging.nats.url` is
    /// unset. Subjects given to [`subscribe`](MessagingAdapter::subscribe) are only
    /// declared, and listed in `/health/status`.
    #[cfg(feature = "messaging")]
    pub fn register_messaging(mut self, adapter: MessagingAdapter) -> Self {
        self.messaging_adapters.push(adapter);
        self
    }

    /// Add a readiness signal, reported by `/health/ready` and `/health/status`.
    pub fn register_health_check(mut self, check: impl HealthCheck) -> Self {
        self.checks.push(Arc::new(check));
        self
    }

    /// Run a task on a cron schedule alongside the server.
    ///
    /// Every run gets a fresh [`Context`](jenny_core::port::Context) as the system
    /// principal `System[<service_name>/tasks]`, with `system.roles`, the
    /// [authorizer](Self::with_authorizer) when there is one, and the label `task=<name>`.
    ///
    /// With `tasks.lease` configured, each slot runs on one replica only and the run's
    /// context carries a [`TaskLease`](jenny_core::port::TaskLease) with its fencing
    /// token, unless the task is [`per_replica`](ScheduledTask::per_replica) (ADR-029).
    pub fn schedule(mut self, task: ScheduledTask) -> Self {
        self.scheduler = self.scheduler.with_task(task);
        self
    }

    /// The lease configured under `tasks.lease`, built the first time: what makes each
    /// slot of a scheduled task run on one replica (ADR-029), and a
    /// [`Lease`](jenny_core::port::Lease) for leader election of your own.
    ///
    /// `memory` is a [`MemoryLease`](jenny_core::memory::MemoryLease); `postgres` the
    /// table `jenny_leases` through [`postgres`](Self::postgres); `nats` the bucket
    /// `<namespace>-leases` through [`nats`](Self::nats), its `max_age` the `ttl`. `None`
    /// without `tasks.lease`. Fails, naming the key, when `ttl` is 0 or the backend is
    /// not available: its feature is off, or its connection is not configured. `bind`
    /// calls it too, so a misconfigured lease stops the service at startup.
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # use jenny_server::JennyServer;
    /// # async fn wire(mut server: JennyServer) -> anyhow::Result<()> {
    /// if let Some(lease) = server.lease()? {
    ///     let me = format!("my-notes/{}", jenny_core::task::instance());
    ///     let leading = lease.acquire("my-notes/leader", &me, Duration::from_secs(30)).await?;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn lease(&mut self) -> anyhow::Result<Option<Arc<dyn jenny_core::port::Lease>>> {
        if self.lease.is_none()
            && let Some(config) = self.config.tasks.lease.clone()
        {
            anyhow::ensure!(
                config.ttl > 0,
                "`tasks.lease.ttl` is 0: a lease must last at least a second (default {})",
                crate::config::DEFAULT_LEASE_TTL_SECONDS
            );
            let ttl = Duration::from_secs(config.ttl);
            let lease: Arc<dyn jenny_core::port::Lease> = match config.backend {
                crate::config::LeaseBackend::Memory => {
                    Arc::new(jenny_core::memory::MemoryLease::new())
                }
                crate::config::LeaseBackend::Postgres => self.postgres_lease()?,
                crate::config::LeaseBackend::Nats => self.nats_lease(ttl)?,
            };
            info!(backend = ?config.backend, ttl = config.ttl, "task leases configured");
            self.lease = Some(lease);
        }
        Ok(self.lease.clone())
    }

    #[cfg(feature = "persistence")]
    fn postgres_lease(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Lease>> {
        match self.postgres()? {
            Some(postgres) => Ok(Arc::new(postgres.lease())),
            None => anyhow::bail!(
                "`tasks.lease.backend: postgres` needs `persistence.postgres.url` \
                 (JENNY__PERSISTENCE__POSTGRES__URL)"
            ),
        }
    }

    #[cfg(not(feature = "persistence"))]
    fn postgres_lease(&mut self) -> anyhow::Result<Arc<dyn jenny_core::port::Lease>> {
        anyhow::bail!("`tasks.lease.backend: postgres` needs jenny's `persistence` feature")
    }

    #[cfg(feature = "messaging")]
    fn nats_lease(&mut self, ttl: Duration) -> anyhow::Result<Arc<dyn jenny_core::port::Lease>> {
        match self.nats() {
            Some(nats) => Ok(Arc::new(nats.lease(ttl))),
            None => anyhow::bail!(
                "`tasks.lease.backend: nats` needs `messaging.nats.url` \
                 (JENNY__MESSAGING__NATS__URL)"
            ),
        }
    }

    #[cfg(not(feature = "messaging"))]
    fn nats_lease(&mut self, _: Duration) -> anyhow::Result<Arc<dyn jenny_core::port::Lease>> {
        anyhow::bail!("`tasks.lease.backend: nats` needs jenny's `messaging` feature")
    }

    /// The store of `security.signed_keys.revocation`, built the first time: a
    /// [`Memory`](jenny_core::memory::Memory), the table
    /// [`jenny_revoked_keys`](crate::keys::REVOCATION_TABLE) through
    /// [`postgres`](Self::postgres), or the bucket `<namespace>-revoked-keys` through
    /// [`nats`](Self::nats). Fails when the backend is not available.
    #[cfg(feature = "security")]
    fn revocation_store(&mut self) -> anyhow::Result<Option<RevocationStoreHandle>> {
        use jenny_security::authentication::revocation::{RevocationStore, RevokedKey};
        if self.revocation_store.is_none()
            && let Some(config) = self
                .config
                .security
                .signed_keys
                .as_ref()
                .and_then(|keys| keys.revocation.clone())
        {
            let store: RevocationStoreHandle = match config.store {
                RevocationStore::Memory => {
                    Arc::new(jenny_core::memory::Memory::<RevokedKey>::new())
                }
                RevocationStore::Postgres => self.postgres_revocations()?,
                RevocationStore::Nats => self.nats_revocations()?,
            };
            info!(store = ?config.store, "signed-key revocation list configured");
            self.revocation_store = Some(store);
        }
        Ok(self.revocation_store.clone())
    }

    #[cfg(all(feature = "security", feature = "persistence"))]
    fn postgres_revocations(&mut self) -> anyhow::Result<RevocationStoreHandle> {
        match self.postgres()? {
            Some(postgres) => Ok(Arc::new(
                postgres.documents_in::<jenny_security::authentication::revocation::RevokedKey>(
                    crate::keys::REVOCATION_TABLE,
                ),
            )),
            None => anyhow::bail!(
                "`security.signed_keys.revocation.store: postgres` needs \
                 `persistence.postgres.url` (JENNY__PERSISTENCE__POSTGRES__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "persistence")))]
    fn postgres_revocations(&mut self) -> anyhow::Result<RevocationStoreHandle> {
        anyhow::bail!(
            "`security.signed_keys.revocation.store: postgres` needs jenny's `persistence` feature"
        )
    }

    #[cfg(all(feature = "security", feature = "messaging"))]
    fn nats_revocations(&mut self) -> anyhow::Result<RevocationStoreHandle> {
        let bucket = crate::keys::revocation_bucket(&self.namespace());
        match self.nats() {
            Some(nats) => Ok(Arc::new(
                nats.kv_in::<jenny_security::authentication::revocation::RevokedKey>(&bucket),
            )),
            None => anyhow::bail!(
                "`security.signed_keys.revocation.store: nats` needs `messaging.nats.url` \
                 (JENNY__MESSAGING__NATS__URL)"
            ),
        }
    }

    #[cfg(all(feature = "security", not(feature = "messaging")))]
    fn nats_revocations(&mut self) -> anyhow::Result<RevocationStoreHandle> {
        anyhow::bail!(
            "`security.signed_keys.revocation.store: nats` needs jenny's `messaging` feature"
        )
    }

    /// Assemble the router and bind the socket, without serving yet.
    pub async fn bind(mut self) -> anyhow::Result<ServerParts> {
        // A schema that reads stored profiles needs somewhere to read them from.
        #[cfg(feature = "security")]
        if self.profiles.is_none()
            && let Some(schema) = &self.identity_schema
            && schema.needs_profiles()
        {
            anyhow::bail!(
                "`security.identity.attributes` reads stored profiles (a `profile` source, or \
                 a `user_editable` attribute), but none were given: call \
                 `JennyServer::with_profiles` before `identity_authenticator`"
            );
        }
        // Given, but no authenticator reads them: their attributes never reach anyone.
        #[cfg(feature = "security")]
        if self.profiles.is_some()
            && self
                .identity_schema
                .as_ref()
                .is_some_and(|s| s.needs_profiles())
            && !self
                .identity_resolved
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            warn!(
                "stored profiles are configured, but no authenticator resolves principals \
                 through `identity_authenticator`: their attributes and claimed values are \
                 absent from every principal"
            );
        }
        // The certificates first: files that do not load, or trusted proxies that do not
        // parse, stop the service before it connects to anything.
        let forwarded_client_cert = self.config.server.forwarded_client_cert.build()?;
        let api_tls = match self.config.server.tls.as_ref() {
            Some(tls) => Some(Tls::load("server.tls", tls).await?),
            None => None,
        };
        let management_tls = match self
            .config
            .server
            .management
            .as_ref()
            .and_then(|management| management.tls.as_ref())
        {
            Some(tls) => Some(Tls::load("server.management.tls", tls).await?),
            None => None,
        };
        #[cfg(feature = "grpc")]
        let grpc_tls = match (
            self.config.server.grpc.address.as_ref(),
            self.config.server.grpc.tls.as_ref(),
        ) {
            (Some(_), Some(tls)) => Some(Tls::load("server.grpc.tls", tls).await?),
            (None, Some(_)) => anyhow::bail!(
                "`server.grpc.tls` is set, but `server.grpc.address` is not: TLS on the API \
                 listener, which gRPC shares by default, is `server.tls`"
            ),
            _ => None,
        };
        // gRPC's types and actions go into the schema before the policies first load.
        #[cfg(all(feature = "grpc", feature = "security"))]
        if let Some(policies) = &self.policies {
            let methods = self
                .grpc_adapters
                .iter()
                .filter(|adapter| adapter.is_authorized())
                .flat_map(|adapter| adapter.services().map(|(_, service)| service.clone()))
                .collect::<Vec<_>>();
            if let Some(fragment) = jenny_grpc::security::cedar_schema(&methods) {
                policies
                    .add_schema_fragment(fragment)
                    .map_err(|e| anyhow::anyhow!("gRPC's Cedar declarations: {e}"))?;
            }
        }
        // And `subscribe`, once anything follows the feed or a service named its kinds.
        #[cfg(all(feature = "streams", feature = "security"))]
        if let Some(policies) = &self.policies
            && (self.feed.is_some() || !self.stream_resource_kinds.is_empty())
        {
            policies
                .add_schema_fragment(jenny_core::streams::subscribe_schema_fragment_for(
                    &self.stream_resource_kinds,
                ))
                .map_err(|e| anyhow::anyhow!("streams' Cedar declarations: {e}"))?;
        }
        // Stored scopes are attached before the policies first load, which check that
        // their schema declares `Scope`.
        #[cfg(feature = "security")]
        let scope_admin = self.scope_admin()?;
        #[cfg(feature = "security")]
        let delegation = self.policy_delegation()?;
        // The policies too: a set that does not load is a startup error.
        #[cfg(feature = "security")]
        if let Some(policies) = &self.policies {
            policies
                .refresh()
                .await
                .map_err(|e| anyhow::anyhow!("`security.policies` do not load: {e}"))?;
        }
        // Whenever NATS is configured, even if nothing asked for the connection: a
        // server that refuses it should stop the service now, not at its first event.
        #[cfg(feature = "messaging")]
        self.nats();
        // Before the stores are prepared, so they create the lease table or bucket.
        let lease = self.lease()?;
        // The same, for the revocation list's table or bucket.
        #[cfg(feature = "security")]
        self.revocation_store()?;
        // Every run as the service itself, checked by the same policies as a request.
        let scheduler =
            std::mem::take(&mut self.scheduler).running_as(self.system_principal("tasks"));
        let scheduler = match (lease, self.config.tasks.lease.as_ref()) {
            (Some(lease), Some(config)) => {
                scheduler.with_lease(lease, Duration::from_secs(config.ttl), &self.service.name)
            }
            _ => scheduler,
        };
        let scheduler = match self.authorizer.clone() {
            Some(authorizer) => scheduler.with_authorizer(authorizer),
            None => scheduler,
        };
        let Self {
            service,
            config,
            context: _,
            telemetry,
            mut rest_adapters,
            #[cfg(feature = "grpc")]
            grpc_adapters,
            #[cfg(feature = "messaging")]
            messaging_adapters,
            scheduler: _,
            lease: _,
            #[allow(unused_mut)]
            mut checks,
            authorizer,
            handlers_registered: _,
            #[cfg(feature = "messaging")]
            events,
            #[cfg(feature = "messaging")]
            broker,
            #[cfg(feature = "messaging")]
            bus_retries,
            #[cfg(feature = "messaging")]
                feed: hub,
            #[cfg(feature = "streams")]
                stream_resource_kinds: _,
            #[cfg(feature = "persistence")]
            postgres,
            #[cfg(feature = "messaging")]
            nats,
            #[cfg(feature = "messaging")]
                nats_options: _,
            #[cfg(feature = "objects")]
                objects: _,
            #[cfg(feature = "security")]
            signed_keys,
            #[cfg(feature = "security")]
            authenticator,
            #[cfg(feature = "security")]
            identity_schema,
            #[cfg(feature = "security")]
            profiles,
            #[cfg(feature = "security")]
                userinfo: _,
            #[cfg(feature = "security")]
                introspection: _,
            #[cfg(feature = "security")]
                certificates: _,
            #[cfg(feature = "security")]
                identity_resolved: _,
            #[cfg(feature = "security")]
            revocation_store,
            #[cfg(feature = "security")]
            policies,
            #[cfg(feature = "security")]
                scopes: _,
            #[cfg(feature = "security")]
                policy_links: _,
        } = self;
        // The list `signed_keys` verifies against, with the store it is loaded from.
        #[cfg(feature = "security")]
        let revocations = match (
            signed_keys
                .as_ref()
                .and_then(|keys| keys.revocations().cloned()),
            revocation_store,
        ) {
            (Some(list), Some(store)) => Some((list, store)),
            _ => None,
        };
        // What serves and gates the profile endpoint.
        #[cfg(feature = "security")]
        let own_profile = match (profiles, &authenticator, &authorizer) {
            (Some(profiles), Some(authenticator), Some(authorizer)) => Some((
                jenny_security::UserProfiles::new(profiles, identity_schema.unwrap_or_default()),
                authenticator.clone(),
                authorizer.clone(),
            )),
            (Some(_), _, _) => {
                if config.server.endpoints.profile.enabled {
                    warn!(
                        "stored profiles are configured but `<framework_path>/me/profile` \
                         (`server.endpoints.profile`) is not served: that needs \
                         `with_authenticator` and `with_authorizer`"
                    );
                }
                None
            }
            _ => None,
        };
        // What serves and gates the scopes endpoint group.
        #[cfg(feature = "security")]
        let scope_endpoints = match (scope_admin, &authenticator, &authorizer) {
            (Some(admin), Some(authenticator), Some(authorizer)) => {
                Some((admin, delegation, authenticator.clone(), authorizer.clone()))
            }
            (Some(_), _, _) => {
                if config.server.endpoints.scopes.enabled {
                    warn!(
                        "stored scopes are configured but `<framework_path>/scopes` \
                         (`server.endpoints.scopes`) is not served: that needs \
                         `with_authenticator` and an authorizer"
                    );
                }
                None
            }
            _ => None,
        };
        // The authorizer that holds the stored scopes, loaded and kept fresh below.
        #[cfg(feature = "security")]
        let scoped = policies.clone().filter(|policies| policies.has_scopes());
        // Replaced by `with_authorizer`, the server's authorizer judges requests without
        // them.
        #[cfg(feature = "security")]
        if let (Some(scoped), Some(authorizer)) = (&scoped, &authorizer)
            && !std::ptr::addr_eq(Arc::as_ptr(scoped), Arc::as_ptr(authorizer))
        {
            warn!(
                "stored scopes are attached to the `security.policies` authorizer, but \
                 `with_authorizer` replaced it as the server's: requests, tasks and handlers \
                 are judged without the scopes, and their staleness denies nothing"
            );
        }
        // What gates the mint endpoint, before the authorizer goes to the consumers.
        #[cfg(feature = "security")]
        let minting = match (&signed_keys, authenticator, authorizer.clone()) {
            (Some(keys), Some(authenticator), Some(authorizer)) => {
                Some((keys.clone(), authenticator, authorizer, revocations.clone()))
            }
            (Some(_), _, _) => {
                if config.server.endpoints.keys.enabled {
                    warn!(
                        "`security.signed_keys` is set but keys are not minted over HTTP \
                         (`server.endpoints.keys`): that needs `with_authenticator` and \
                         `with_authorizer`"
                    );
                }
                None
            }
            _ => None,
        };

        // Only scheduled runs (above) and inbound consumers (below) need it.
        #[cfg(not(feature = "messaging"))]
        let _ = authorizer;

        // Adapters that did not choose a path in code take the configured one.
        for adapter in &mut rest_adapters {
            adapter.apply_default_path(&config.server.api_path);
        }

        // `register` rejects collisions between the paths known at that point, but
        // applying the configured default can create a new one — an adapter explicitly
        // at `/x` and `server.api_path: /x`. Checking again here is what makes that
        // a startup failure rather than routes that silently never match.
        for (index, adapter) in rest_adapters.iter().enumerate() {
            if let Some(other) = rest_adapters[..index]
                .iter()
                .find(|earlier| earlier.path() == adapter.path())
            {
                anyhow::bail!(
                    "`{}` and `{}` both resolve to the mount path `{}`; \
                     set `server.api_path` or call `.at(…)` on one of them",
                    other.name(),
                    adapter.name(),
                    adapter.path()
                );
            }
        }

        // Where each of the framework's endpoint groups goes: decided, and refused when
        // it cannot work, before anything connects or binds.
        #[cfg(feature = "openapi")]
        let document = merged_openapi(&rest_adapters);
        #[cfg(feature = "telemetry-prometheus")]
        let registry = telemetry
            .as_ref()
            .and_then(|handle| handle.prometheus_registry().cloned());
        let layout = crate::endpoints::resolve(
            &config.server,
            Available {
                #[cfg(feature = "telemetry-prometheus")]
                metrics: registry.is_some(),
                #[cfg(not(feature = "telemetry-prometheus"))]
                metrics: false,
                #[cfg(feature = "openapi")]
                openapi: document.is_some(),
                #[cfg(not(feature = "openapi"))]
                openapi: false,
                swagger: cfg!(feature = "swagger-ui"),
                #[cfg(feature = "security")]
                jwks: signed_keys.is_some(),
                #[cfg(not(feature = "security"))]
                jwks: false,
                #[cfg(feature = "security")]
                keys: minting.is_some(),
                #[cfg(not(feature = "security"))]
                keys: false,
                #[cfg(feature = "security")]
                profile: own_profile.is_some(),
                #[cfg(not(feature = "security"))]
                profile: false,
                #[cfg(feature = "security")]
                scopes: scope_endpoints.is_some(),
                #[cfg(not(feature = "security"))]
                scopes: false,
            },
            &rest_adapters
                .iter()
                .map(|adapter| AdapterRoutes {
                    name: adapter.name().to_string(),
                    mount: adapter.path().to_string(),
                    routes: adapter
                        .resources()
                        .iter()
                        .flat_map(|resource| resource.endpoints())
                        .map(|endpoint| match (adapter.path(), endpoint.path.as_str()) {
                            ("", path) => path.to_string(),
                            (mount, "/") => mount.to_string(),
                            (mount, path) => format!("{mount}{path}"),
                        })
                        .collect(),
                })
                .collect::<Vec<_>>(),
        )?;

        // Buckets too: a store whose bucket cannot be opened fails here, not later.
        #[cfg(feature = "messaging")]
        if let Some(nats) = nats.as_ref() {
            nats.prepare()
                .await
                .map_err(|e| e.context("preparing the NATS connection (`messaging.nats`)"))?;
            info!("nats connected, buckets prepared");
            checks.push(Arc::new(nats.health_check()));
        }
        // Whether or not `feed()` was called: a misconfigured source stops the service now.
        #[cfg(feature = "messaging")]
        if let crate::config::StreamSource::Nats { .. } = &config.server.streams.source {
            let Some(nats) = nats.as_ref() else {
                anyhow::bail!(NATS_SOURCE_WITHOUT_NATS);
            };
            if !nats.is_authenticated().await? {
                anyhow::bail!(
                    "`server.streams.source` is `nats`, but the NATS server does not require \
                     authentication, so anyone could publish the `event-resource` and \
                     `event-scopes` headers that decide which tenant sees an event; configure \
                     NATS users (or client certificates mapped to them) or use `bus`"
                );
            }
        }

        // Schema first: nothing should be served against tables that do not exist yet.
        #[cfg(feature = "persistence")]
        if let Some(postgres) = postgres.as_ref() {
            postgres
                .prepare()
                .await
                .map_err(|e| e.context("preparing the Postgres schema"))?;
            info!("postgres schema prepared");
            checks.push(Arc::new(postgres.health_check()));
        }
        // Loaded once before serving, so a replica whose store answers is ready at once;
        // one that does not is not ready (under `closed`) until a refresh succeeds.
        #[cfg(feature = "security")]
        if let Some((list, store)) = revocations.as_ref() {
            match list.refresh(store.as_ref()).await {
                Ok(revoked) => info!(revoked, "revocation list loaded"),
                Err(e) => warn!("could not load the revocation list: {e}"),
            }
            checks.push(Arc::new(list.clone()));
        }
        // The same for stored scopes: a replica that cannot read them refuses every
        // request as unavailable (503), and is not ready, until it can.
        #[cfg(feature = "security")]
        if let Some(scoped) = scoped.as_ref() {
            // A failure is logged inside, and the refresh task tries again.
            let _ = scoped.refresh_scopes().await;
            checks.push(Arc::new(jenny_security::ScopesCheck::new(scoped.clone())));
        }
        // Started now, so events committed by the first request go out at once; stopped
        // in `serve` only once the last request is done.
        #[cfg(feature = "persistence")]
        let relay = postgres.as_ref().and_then(|p| p.relay()).map(|relay| {
            let (stop, mut stopping) = watch::channel(false);
            let handle = tokio::spawn(relay.run(async move {
                let _ = stopping.wait_for(|stop| *stop).await;
            }));
            (stop, handle)
        });

        #[cfg(feature = "messaging")]
        for adapter in &messaging_adapters {
            for binding in adapter.subjects() {
                info!(
                    adapter = adapter.name(),
                    subject = binding.subject,
                    "declared messaging subject"
                );
            }
        }

        // Created before serving, so a missing stream or a refused consumer stops the
        // service now; they consume from here on, and stop as soon as shutdown begins.
        let (shutdown, _) = watch::channel(false);
        // `db.client.connection.count`, sampled while the API serves.
        #[cfg(feature = "persistence")]
        if let Some(postgres) = postgres.clone() {
            let mut requested = shutdown.subscribe();
            tokio::spawn(async move {
                let mut every = tokio::time::interval(POOL_SAMPLE_INTERVAL);
                loop {
                    tokio::select! {
                        _ = requested.wait_for(|stopping| *stopping) => break,
                        _ = every.tick() => postgres.record_pool_metrics(),
                    }
                }
            });
        }
        // Stopped in `serve` once the API has drained.
        #[cfg(feature = "security")]
        let policy_reload = policies.and_then(|policies| {
            let interval = config.security.policies.as_ref()?.reload.interval()?;
            let (stop, mut stopping) = watch::channel(false);
            let handle = tokio::spawn(async move {
                policies
                    .watch(interval, async move {
                        let _ = stopping.wait_for(|stop| *stop).await;
                    })
                    .await;
            });
            info!(?interval, "reloading `security.policies`");
            Some((stop, handle))
        });
        #[cfg(feature = "security")]
        if let Some(scoped) = scoped {
            let mut requested = shutdown.subscribe();
            tokio::spawn(async move {
                scoped
                    .keep_scopes_fresh(async move {
                        let _ = requested.wait_for(|stopping| *stopping).await;
                    })
                    .await;
            });
        }
        #[cfg(feature = "security")]
        if let Some((list, store)) = revocations {
            let mut requested = shutdown.subscribe();
            tokio::spawn(list.keep_fresh(store, async move {
                let _ = requested.wait_for(|stopping| *stopping).await;
            }));
        }
        #[cfg(feature = "messaging")]
        let mut consumer_status = Vec::new();
        #[cfg(feature = "messaging")]
        let consumers = {
            let mut handles = Vec::new();
            for adapter in &messaging_adapters {
                if adapter.handlers().is_empty() {
                    continue;
                }
                let Some(nats) = nats.as_ref() else {
                    anyhow::bail!(
                        "messaging adapter `{}` consumes from JetStream, but `messaging.nats.url` \
                         is not set",
                        adapter.name()
                    );
                };
                let consumer = jenny_messaging::consumer::JetStreamConsumer::bind(
                    nats,
                    &service.name,
                    adapter,
                    &config.messaging.inbound,
                    jenny_core::domain::Principal::system(&service.name, "events")
                        .with_roles(config.system.roles.iter().cloned()),
                    authorizer.clone(),
                )
                .await?
                .expect("the adapter has handlers");
                let status = consumer.status();
                consumer_status.push(Arc::new(move || {
                    let status = status.clone();
                    Box::pin(async move { status.report().await })
                        as futures::future::BoxFuture<'static, serde_json::Value>
                }) as crate::health::StatusProbe);
                handles.push(consumer);
            }
            handles
        };

        // Checks for what the runtime itself owns, the Postgres pool among them (above).
        // Anything it does not own is registered by the composition root.
        #[cfg(feature = "telemetry-otlp")]
        if let Some(otlp) = config.telemetry.otlp.as_ref()
            && let Some(check) =
                crate::health::Reachable::from_url("otlp", "telemetry", &otlp.endpoint)
        {
            info!(target = check.authority(), "watching otlp endpoint");
            checks.push(Arc::new(check));
        }
        #[cfg(feature = "messaging")]
        if let Some(bus) = events.as_ref() {
            checks.push(Arc::new(jenny_messaging::EventBusCheck::new(
                "event-bus",
                bus.as_ref(),
            )));
        }

        let health = HealthRegistry::new(checks);
        let status = StatusInfo {
            service: service.name.clone(),
            service_version: service.version.clone(),
            framework_version: crate::health::FRAMEWORK_VERSION,
            #[cfg(feature = "messaging")]
            consumers: consumer_status,
            #[cfg(not(feature = "messaging"))]
            consumers: Vec::new(),
            adapters: {
                #[allow(unused_mut)]
                let mut adapters: Vec<AdapterSummary> = rest_adapters
                    .iter()
                    .map(|adapter| AdapterSummary {
                        name: adapter.name().to_string(),
                        kind: "rest",
                        path: adapter.path().to_string(),
                        resources: adapter
                            .resources()
                            .iter()
                            .map(|r| r.urn().to_string())
                            .collect(),
                    })
                    .collect();
                #[cfg(feature = "grpc")]
                adapters.extend(grpc_adapters.iter().map(|adapter| {
                    AdapterSummary {
                        name: adapter.name().to_string(),
                        kind: "grpc",
                        path: config.server.grpc.address.clone().unwrap_or_default(),
                        resources: adapter
                            .services()
                            .map(|(urn, service)| format!("{urn} {}", service.name))
                            .collect(),
                    }
                }));
                #[cfg(feature = "messaging")]
                adapters.extend(messaging_adapters.iter().map(|adapter| AdapterSummary {
                    name: adapter.name().to_string(),
                    kind: "messaging",
                    path: adapter.subject_prefix().to_string(),
                    resources: adapter.subjects().into_iter().map(|b| b.subject).collect(),
                }));
                adapters
            },
        };

        // The REST adapters, traced and measured, with the problem documents for a
        // wrong method. The framework's groups below are neither measured nor, unless
        // their `log_requests` says so, traced.
        let mut api = Router::new();
        for adapter in rest_adapters {
            api = api.merge(adapter.into_router());
        }
        let mut api = api
            .method_not_allowed_fallback(jenny_rest::method_not_allowed)
            .layer(trace_layer())
            .layer(jenny_rest::HttpMetrics);
        let mut management = config.server.management.as_ref().map(|_| Router::new());

        // Each of the framework's groups is a router of its own, traced only when its
        // `log_requests` says so, merged into the router of its listener.
        let mut place = |group: Group, router: Router| {
            let Some(placement) = layout.get(group) else {
                return;
            };
            let router = router.method_not_allowed_fallback(jenny_rest::method_not_allowed);
            let router = if placement.log_requests {
                router.layer(trace_layer())
            } else {
                router
            };
            match (placement.listener, management.as_mut()) {
                (Listener::Management, Some(management)) => {
                    *management = std::mem::take(management).merge(router);
                }
                _ => api = std::mem::take(&mut api).merge(router),
            }
        };
        // Only the groups that are served are built: a disabled one may have no path.
        let path = |group: Group| layout.get(group).map(|p| p.path.clone());
        if let Some(prefix) = path(Group::Probes) {
            place(
                Group::Probes,
                crate::health::probes_router(health.clone(), &prefix),
            );
        }
        if let Some(route) = path(Group::Status) {
            place(
                Group::Status,
                crate::health::status_router(health.clone(), status, &route),
            );
        }
        if let Some(route) = path(Group::PublicStatus) {
            place(
                Group::PublicStatus,
                crate::health::public_status_router(health.clone(), &route),
            );
        }
        #[cfg(feature = "telemetry-prometheus")]
        if let (Some(registry), Some(route)) = (registry, path(Group::Metrics)) {
            // The 405 fallback first, so the credentials guard it too.
            let mut metrics = crate::metrics::metrics_router(registry, &route)
                .method_not_allowed_fallback(jenny_rest::method_not_allowed);
            if let Some(auth) = config.server.endpoints.metrics.auth.as_ref() {
                info!("metrics endpoint requires basic authentication");
                metrics = metrics.layer(
                    jenny_rest::security::BasicAuth::new(&auth.username, &auth.password)
                        .with_realm("metrics"),
                );
            }
            place(Group::Metrics, metrics);
        }
        #[cfg(feature = "openapi")]
        if let (Some(document), Some(route)) = (document, path(Group::Openapi)) {
            #[cfg(feature = "swagger-ui")]
            if let Some(prefix) = path(Group::Swagger) {
                place(
                    Group::Swagger,
                    crate::openapi::swagger_router(&prefix, &route),
                );
            }
            place(
                Group::Openapi,
                crate::openapi::document_router(document, &route),
            );
        }
        #[cfg(feature = "security")]
        if let (Some(keys), Some(route)) = (signed_keys.as_ref(), path(Group::Jwks)) {
            place(Group::Jwks, crate::keys::jwks_router(keys, &route));
        }
        #[cfg(feature = "security")]
        if let (Some((keys, authenticator, authorizer, revocations)), Some(route)) =
            (minting, path(Group::Keys))
        {
            let mut router = crate::keys::mint_router(
                keys.clone(),
                authenticator.clone(),
                authorizer.clone(),
                &service.name,
                &route,
            );
            if let Some((list, store)) = revocations {
                router = router.merge(crate::keys::revoke_router(
                    keys,
                    authenticator,
                    authorizer,
                    &service.name,
                    &route,
                    store,
                    list,
                ));
            }
            place(Group::Keys, router);
        }
        #[cfg(feature = "security")]
        if let (Some((profiles, authenticator, authorizer)), Some(route)) =
            (own_profile, path(Group::Profile))
        {
            place(
                Group::Profile,
                crate::profile::router(profiles, authenticator, authorizer, &route),
            );
        }
        #[cfg(feature = "security")]
        if let (Some((admin, delegation, authenticator, authorizer)), Some(prefix)) =
            (scope_endpoints, path(Group::Scopes))
        {
            place(
                Group::Scopes,
                crate::scopes::router(admin, delegation, authenticator, authorizer, &prefix),
            );
        }
        drop(place);

        // Everything below applies to every route of a listener, including the
        // fallback, so that a 404 looks like every other failure rather than like a
        // hole in the API.
        let body_limit = config.server.body_limit;
        let finish = |router: Router, measured: bool| {
            // On the API's listener a 404 is measured too, as `http.route="unmatched"`:
            // that is where scanners and broken clients show up.
            let router = if measured {
                router.fallback(axum::handler::Handler::layer(
                    jenny_rest::not_found,
                    (jenny_rest::HttpMetrics, trace_layer()),
                ))
            } else {
                router.fallback(axum::handler::Handler::layer(
                    jenny_rest::not_found,
                    trace_layer(),
                ))
            };
            router
                .layer(DefaultBodyLimit::max(body_limit))
                // Outermost, so the trace span, every layer and every problem document
                // see the same id, traced or not.
                .layer(RequestIdLayer)
        };
        let mut router = finish(api, true);
        // What every events route shares; stopped when the listeners close.
        #[cfg(feature = "streams")]
        let streams = jenny_core::streams::StreamRuntime::new(
            jenny_core::streams::StreamLimits::new(
                config.server.streams.max_per_instance,
                config.server.streams.max_per_principal,
            ),
            Duration::from_secs(config.server.streams.heartbeat_seconds),
        );
        #[cfg(feature = "streams")]
        {
            router = router.layer(axum::Extension(streams.clone()));
        }
        #[allow(unused_mut)]
        let mut management = management.map(|router| finish(router, false));
        // gRPC goes before every REST layer, so a call is traced and measured once, as
        // gRPC; the extensions below are outside it, so both protocols see them.
        #[cfg(feature = "grpc")]
        let (grpc_router, grpc_stop) = {
            #[cfg(feature = "streams")]
            let stream_limits = Some(streams.limits().clone());
            #[cfg(not(feature = "streams"))]
            let stream_limits = None;
            let routers = crate::grpc::routers(
                grpc_adapters,
                &config.server,
                &layout,
                &health,
                stream_limits,
            )?;
            router = crate::grpc::steer(routers.api, router);
            if !routers.management.is_empty() {
                management =
                    management.map(|router| crate::grpc::steer(routers.management, router));
            }
            let grpc_router = routers.grpc.map(|grpc| {
                let router = crate::grpc::grpc_only(grpc);
                match forwarded_client_cert.clone() {
                    Some(forwarded) => router.layer(axum::Extension(forwarded)),
                    None => router,
                }
            });
            (grpc_router, routers.stop)
        };
        // Only the API listener (and gRPC's own) reads forwarded certificates; elsewhere
        // the header is refused like when disabled.
        if let Some(forwarded) = forwarded_client_cert {
            router = router.layer(axum::Extension(forwarded));
        }

        // Both sockets before the server counts as started; if either cannot be bound,
        // neither serves.
        let listener = Bound::bind("server.address", &config.server.address, api_tls).await?;
        let management = match (config.server.management.as_ref(), management) {
            (Some(settings), Some(router)) => Some((
                Bound::bind(
                    "server.management.address",
                    &settings.address,
                    management_tls,
                )
                .await?,
                router,
            )),
            _ => None,
        };
        #[cfg(feature = "grpc")]
        let grpc = match (config.server.grpc.address.as_ref(), grpc_router) {
            (Some(address), Some(router)) => Some((
                Bound::bind("server.grpc.address", address, grpc_tls).await?,
                router,
            )),
            _ => None,
        };

        // Consuming starts only once nothing else can fail startup, so no message is acked
        // by a service that then does not come up.
        #[cfg(feature = "messaging")]
        let consumers: Vec<_> = consumers
            .into_iter()
            .map(|consumer| {
                let mut requested = shutdown.subscribe();
                let (stop, stopping) = watch::channel(false);
                tokio::spawn(async move {
                    let _ = requested.wait_for(|stopping| *stopping).await;
                    let _ = stop.send(true);
                });
                consumer.spawn(stopping)
            })
            .collect();

        let scheduler_handle = (!scheduler.is_empty()).then(|| {
            let mut requested = shutdown.subscribe();
            tokio::spawn(scheduler.run_until(async move {
                let _ = requested.wait_for(|stopping| *stopping).await;
            }))
        });

        match management.as_ref() {
            Some((management, _)) => info!(
                address = %listener.local_addr()?,
                tls = listener.is_tls(),
                management = %management.local_addr()?,
                management_tls = management.is_tls(),
                "jenny server bound"
            ),
            None => info!(
                address = %listener.local_addr()?,
                tls = listener.is_tls(),
                "jenny server bound"
            ),
        }
        health.mark_started();
        // Constant 1, so a dashboard can join on which versions are running.
        jenny_core::metrics::framework::gauge("jenny.build.info", "{build}")
            .description("The running service's and framework's versions")
            .build()
            .record(
                1.0,
                &[
                    ("service.version", service.version.clone()),
                    (
                        "jenny.version",
                        crate::health::FRAMEWORK_VERSION.to_string(),
                    ),
                ],
            );

        Ok(ServerParts {
            listener,
            router,
            management,
            #[cfg(feature = "grpc")]
            grpc,
            #[cfg(feature = "grpc")]
            grpc_stop,
            #[cfg(feature = "streams")]
            streams,
            shutdown,
            shutdown_delay: Duration::from_secs(config.server.shutdown_delay_seconds),
            shutdown_timeout: Duration::from_secs(config.server.shutdown_timeout_seconds),
            telemetry,
            scheduler: scheduler_handle,
            health,
            #[cfg(feature = "messaging")]
            broker,
            #[cfg(feature = "messaging")]
            bus_retries,
            #[cfg(feature = "messaging")]
            nats,
            #[cfg(feature = "messaging")]
            hub,
            #[cfg(feature = "messaging")]
            consumers,
            #[cfg(feature = "persistence")]
            postgres,
            #[cfg(feature = "persistence")]
            relay,
            #[cfg(feature = "security")]
            policy_reload,
        })
    }

    /// Bind and serve until `SIGINT` or `SIGTERM`, then shut down gracefully.
    pub async fn run(self) -> anyhow::Result<()> {
        let parts = self.bind().await?;
        let handle = parts.handle();
        tokio::spawn(async move {
            shutdown_signal().await;
            handle.shutdown();
        });
        parts.serve().await
    }
}

/// How often the Postgres pool's connections are counted.
#[cfg(feature = "persistence")]
const POOL_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// The request span and access log, for the REST adapters and every group whose
/// `log_requests` is on.
fn trace_layer() -> tower_http::trace::TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    fn(&axum::extract::Request) -> tracing::Span,
> {
    TraceLayer::new_for_http()
        .make_span_with(request_span as fn(&axum::extract::Request) -> tracing::Span)
}

/// The span every request is traced in, carrying the id [`RequestIdLayer`] assigned.
///
/// Named `<METHOD> <route template>` (`GET /api/notes/{id}`), as OpenTelemetry's HTTP
/// conventions name server spans, or just the method when no route matched; the
/// template is `http.route`. Its parent is the trace context of the request's
/// `traceparent` and `tracestate`, through [`jenny_core::trace`]; without one, or with a
/// malformed one, it starts a new trace (ADR-026).
fn request_span(request: &axum::extract::Request) -> tracing::Span {
    let span = untraced_request_span(request);
    jenny_core::trace::continue_from(&span, |name| request.headers().get(name)?.to_str().ok());
    span
}

fn untraced_request_span(request: &axum::extract::Request) -> tracing::Span {
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .map(ToString::to_string)
        .unwrap_or_default();
    let method = jenny_rest::metrics::method_label(request.method());
    match jenny_rest::metrics::route_template(request) {
        Some(route) => tracing::debug_span!(
            "request",
            otel.name = %format_args!("{method} {route}"),
            http.route = route,
            method = %request.method(),
            uri = %request.uri(),
            request_id,
        ),
        None => tracing::debug_span!(
            "request",
            otel.name = method,
            method = %request.method(),
            uri = %request.uri(),
            request_id,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use http::StatusCode;
    use jenny_rest::Routes;
    use tower::ServiceExt;

    fn server_with(address: &str) -> JennyServer {
        let args = ServerArgs {
            address: Some(address.to_string()),
            env_prefix: Some("JENNY_TEST_SERVER".into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();
        JennyServer::from_config(
            config,
            source,
            jenny_core::Service::new("test-service", "9.9.9"),
        )
        .unwrap()
    }

    fn notes() -> RestAdapter {
        RestAdapter::new("my-notes")
            .unwrap()
            .mount(Routes::new("notes").get("/notes", || async { "[]" }))
            .unwrap()
    }

    async fn call(router: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(http::Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    #[test]
    fn two_adapters_cannot_claim_the_same_mount_path() {
        let server = server_with("127.0.0.1:0")
            .register(RestAdapter::new("app-one").unwrap())
            .unwrap();
        let Err(err) = server.register(RestAdapter::new("app-two").unwrap()) else {
            panic!("mounting a second adapter at the default path should be rejected");
        };
        assert!(err.to_string().contains("already mounted"));
        assert!(err.to_string().contains("app-one"));
    }

    #[test]
    fn different_mount_paths_coexist() {
        let server = server_with("127.0.0.1:0")
            .register(RestAdapter::new("app-one").unwrap())
            .unwrap();
        assert!(
            server
                .register(RestAdapter::new("app-two").unwrap().at("/internal"))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_collision_created_by_configuration_is_caught_at_startup() {
        // `register` cannot see this one: at that point the defaulted adapter still
        // reads `/api`, and only the configured default makes the two collide.
        let mut server = server_with("127.0.0.1:0");
        server.config.server.api_path = "/internal".to_string();

        let server = server
            .register(RestAdapter::new("explicit").unwrap().at("/internal"))
            .unwrap()
            .register(RestAdapter::new("defaulted").unwrap())
            .unwrap();

        let Err(err) = server.bind().await else {
            panic!("a configured mount-path collision should fail at startup");
        };
        assert!(err.to_string().contains("both resolve to"), "{err}");
        assert!(err.to_string().contains("/internal"), "{err}");
    }

    #[tokio::test]
    async fn binding_to_port_zero_reports_the_real_address() {
        let parts = server_with("127.0.0.1:0").bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        assert_ne!(addr.port(), 0);
        assert!(parts.health.started());
    }

    #[tokio::test]
    async fn a_shutdown_reports_not_ready_while_it_still_serves() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.shutdown_delay_seconds = 1;
        let parts = server.bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let before = raw_get(&format!("http://{addr}/j/health/ready")).await;
        assert!(before.starts_with("HTTP/1.0 200"), "{before}");
        handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let during_delay = raw_get(&format!("http://{addr}/j/health/ready")).await;
        assert!(during_delay.starts_with("HTTP/1.0 503"), "{during_delay}");
        assert!(during_delay.contains("\"stopping\""), "{during_delay}");

        serving.await.unwrap().unwrap();
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "after the delay the listener is closed"
        );
    }

    #[tokio::test]
    async fn the_drain_is_bounded_by_the_shutdown_timeout() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.shutdown_timeout_seconds = 1;
        let server = server
            .register(
                RestAdapter::new("slow")
                    .unwrap()
                    .mount(Routes::new("slow").get("/slow", || async {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        "done"
                    }))
                    .unwrap(),
            )
            .unwrap();
        let parts = server.bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let stuck = tokio::spawn(async move { raw_get(&format!("http://{addr}/api/slow")).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        handle.shutdown();

        let started = std::time::Instant::now();
        serving.await.unwrap().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        stuck.abort();
    }

    #[tokio::test]
    async fn every_response_carries_the_request_id_and_problems_name_it() {
        let parts = server_with("127.0.0.1:0").bind().await.unwrap();
        let response = parts
            .router
            .clone()
            .oneshot(http::Request::get("/nowhere").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let id = response.headers()[jenny_rest::REQUEST_ID_HEADER]
            .to_str()
            .unwrap()
            .to_string();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(problem["instance"], format!("urn:uuid:{id}"));
    }

    /// A server with `server.management` on a free port.
    fn managed_server() -> JennyServer {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.management = Some(crate::config::ManagementConfig {
            address: "127.0.0.1:0".into(),
            tls: None,
        });
        server
    }

    #[tokio::test]
    async fn without_management_there_is_one_listener() {
        let parts = server_with("127.0.0.1:0").bind().await.unwrap();
        assert_eq!(parts.management_addr().unwrap(), None);
    }

    #[tokio::test]
    async fn with_management_the_framework_endpoints_move_to_their_own_listener() {
        let parts = managed_server()
            .register(notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let api = parts.local_addr().unwrap();
        let management = parts.management_addr().unwrap().expect("a second listener");
        assert_ne!(api, management);
        assert_ne!(management.port(), 0);
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        for path in ["/j/health/live", "/j/health/ready", "/j/health/status"] {
            let response = raw_get(&format!("http://{management}{path}")).await;
            assert!(response.starts_with("HTTP/1.0 200"), "{path}: {response}");
            let response = raw_get(&format!("http://{api}{path}")).await;
            assert!(response.starts_with("HTTP/1.0 404"), "{path}: {response}");
            assert!(
                response.contains("urn:jenny:problem:not-found"),
                "a problem document: {response}"
            );
        }
        let response = raw_get(&format!("http://{api}/api/notes")).await;
        assert!(response.starts_with("HTTP/1.0 200"), "{response}");
        let response = raw_get(&format!("http://{management}/api/notes")).await;
        assert!(response.starts_with("HTTP/1.0 404"), "{response}");
        assert!(
            response.contains("urn:jenny:problem:not-found"),
            "{response}"
        );
        assert!(
            response
                .to_lowercase()
                .contains(jenny_rest::REQUEST_ID_HEADER),
            "{response}"
        );

        handle.shutdown();
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_group_can_stay_on_the_api_listener_at_a_path_of_its_own() {
        use crate::config::Listener;

        let mut server = managed_server();
        let public = &mut server.config.server.endpoints.public_status;
        public.enabled = true;
        public.listener = Some(Listener::Api);
        public.path = Some("/status".into());
        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        let management = parts.management.as_ref().unwrap().1.clone();

        let (status, body) = call(parts.router.clone(), "/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"status": "up"}));
        assert_eq!(
            call(management.clone(), "/status").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(management.clone(), "/j/health/public").await.0,
            StatusCode::NOT_FOUND
        );
        // Everything else stayed on the management listener.
        assert_eq!(call(management, "/j/health/ready").await.0, StatusCode::OK);
        assert_eq!(
            call(parts.router.clone(), "/j/health/ready").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn naming_a_management_listener_that_is_not_configured_stops_the_service() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.endpoints.status.listener = Some(crate::config::Listener::Management);
        let Err(err) = server.bind().await else {
            panic!("there is no management listener");
        };
        assert!(
            err.to_string()
                .contains("`server.endpoints.status.listener`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_group_inside_an_adapters_mount_stops_the_service() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.endpoints.status.path = Some("/api/status".into());
        let Err(err) = server.register(notes()).unwrap().bind().await else {
            panic!("`/api/status` is inside `my-notes`, at `/api`");
        };
        let err = err.to_string();
        assert!(err.contains("`server.endpoints.status.path`"), "{err}");
        assert!(err.contains("`my-notes`"), "{err}");
    }

    #[tokio::test]
    async fn a_plain_listener_turns_nagle_off_on_what_it_accepts() {
        let Bound::Plain(mut listener) = Bound::bind("server.address", "127.0.0.1:0", None)
            .await
            .unwrap()
        else {
            panic!("no TLS configured");
        };
        let addr = axum::serve::Listener::local_addr(&listener).unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = tokio::time::timeout(
            Duration::from_secs(10),
            axum::serve::Listener::accept(&mut listener),
        )
        .await
        .expect("the connection is accepted");
        assert!(
            accepted.nodelay().unwrap(),
            "TCP_NODELAY on the accepted socket"
        );
    }

    #[tokio::test]
    async fn a_tls_listener_turns_nagle_off_on_what_it_accepts() {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
        use rustls::pki_types::{CertificateDer, ServerName};

        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let (cert_path, key_path) = (
            directory.path().join("tls.crt"),
            directory.path().join("tls.key"),
        );
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, key.serialize_pem()).unwrap();
        let tls = Tls::load(
            "server.tls",
            &crate::tls::TlsConfig::new(cert_path, key_path),
        )
        .await
        .unwrap();
        let Bound::Tls(mut listener) = Bound::bind("server.address", "127.0.0.1:0", Some(tls))
            .await
            .unwrap()
        else {
            panic!("TLS configured");
        };
        let addr = axum::serve::Listener::local_addr(&listener).unwrap();

        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(ca.der().to_vec())).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let client = tokio::spawn(async move {
            let tcp = TcpStream::connect(addr).await.unwrap();
            tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap()
        });
        // A handshake that fails never reaches `accept`: the client's panic says why.
        let accepted = tokio::time::timeout(
            Duration::from_secs(10),
            axum::serve::Listener::accept(&mut listener),
        );
        let ((accepted, _), _client) = tokio::try_join!(
            async { Ok(accepted.await.expect("the handshake finishes")) },
            client,
        )
        .unwrap();
        assert!(
            accepted.get_ref().0.nodelay().unwrap(),
            "TCP_NODELAY on the accepted socket"
        );
    }

    #[tokio::test]
    async fn a_taken_management_port_fails_bind_and_leaves_the_api_port_unbound() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut server = server_with(&free.to_string());
        server.config.server.management = Some(crate::config::ManagementConfig {
            address: taken.local_addr().unwrap().to_string(),
            tls: None,
        });
        let Err(err) = server.bind().await else {
            panic!("the management port is in use");
        };
        assert!(
            format!("{err:#}").contains("`server.management.address`"),
            "{err:#}"
        );
        assert!(
            std::net::TcpListener::bind(free).is_ok(),
            "the API listener was released"
        );
    }

    #[tokio::test]
    async fn the_management_listener_reports_stopping_while_the_api_drains_and_closes_last() {
        let mut server = managed_server();
        server.config.server.shutdown_delay_seconds = 1;
        let server = server
            .register(
                RestAdapter::new("slow")
                    .unwrap()
                    .mount(Routes::new("slow").get("/slow", || async {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        "done"
                    }))
                    .unwrap(),
            )
            .unwrap();
        let parts = server.bind().await.unwrap();
        let api = parts.local_addr().unwrap();
        let management = parts.management_addr().unwrap().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let ready = format!("http://{management}/j/health/ready");
        assert!(raw_get(&ready).await.starts_with("HTTP/1.0 200"));
        let slow = tokio::spawn(async move { raw_get(&format!("http://{api}/api/slow")).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // During the delay: not ready, and the API still answers.
        let during_delay = raw_get(&ready).await;
        assert!(during_delay.starts_with("HTTP/1.0 503"), "{during_delay}");
        assert!(during_delay.contains("\"stopping\""), "{during_delay}");

        // After it the API listener is closed and draining the slow request, while
        // the management listener still says why.
        tokio::time::sleep(Duration::from_millis(1_400)).await;
        assert!(
            tokio::net::TcpStream::connect(api).await.is_err(),
            "the API listener is closed"
        );
        let draining = raw_get(&ready).await;
        assert!(draining.starts_with("HTTP/1.0 503"), "{draining}");
        assert!(draining.contains("\"stopping\""), "{draining}");

        serving.await.unwrap().unwrap();
        assert!(
            slow.await.unwrap().contains("done"),
            "the drain finished it"
        );
        assert!(
            tokio::net::TcpStream::connect(management).await.is_err(),
            "the management listener closed last"
        );
    }

    #[tokio::test]
    async fn a_bound_server_serves_and_then_stops_on_request() {
        let parts = server_with("127.0.0.1:0").bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let body = raw_get(&format!("http://{addr}/j/health/live")).await;
        assert!(body.contains("\"up\""), "got {body}");

        handle.shutdown();
        serving.await.unwrap().unwrap();
    }

    /// Minimal GET so the runtime crate needs no HTTP client dependency.
    async fn raw_get(url: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let url = url.strip_prefix("http://").unwrap();
        let (authority, path) = url.split_once('/').unwrap();
        let mut stream = tokio::net::TcpStream::connect(authority).await.unwrap();
        stream
            .write_all(format!("GET /{path} HTTP/1.0\r\nHost: {authority}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn framework_endpoints_live_under_the_framework_path() {
        let parts = server_with("127.0.0.1:0")
            .register(notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let router = parts.router.clone();

        let (status, body) = call(router.clone(), "/j/health/live").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"status": "up"}));

        // ...and not at the root, where a service route might want to live.
        let (status, _) = call(router.clone(), "/health/live").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The API is where it always was.
        let (status, _) = call(router, "/api/notes").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_framework_path_is_configurable() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.framework_path = "/_internal".to_string();
        let parts = server.bind().await.unwrap();

        let (status, _) = call(parts.router.clone(), "/_internal/health/live").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(parts.router.clone(), "/j/health/live").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_api_path_is_configurable_but_an_explicit_one_wins() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.api_path = "/service".to_string();
        let parts = server
            .register(notes())
            .unwrap()
            .register(
                RestAdapter::new("pinned")
                    .unwrap()
                    .at("/v2")
                    .mount(Routes::new("ping").get("/ping", || async { "pong" }))
                    .unwrap(),
            )
            .unwrap()
            .bind()
            .await
            .unwrap();

        let (status, _) = call(parts.router.clone(), "/service/notes").await;
        assert_eq!(status, StatusCode::OK, "the default moved to /service");

        let (status, _) = call(parts.router.clone(), "/api/notes").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = call(parts.router.clone(), "/v2/ping").await;
        assert_eq!(status, StatusCode::OK, "an explicit `.at` is not relocated");
    }

    #[tokio::test]
    async fn status_reports_both_versions() {
        let parts = server_with("127.0.0.1:0")
            .register(notes())
            .unwrap()
            .bind()
            .await
            .unwrap();

        let (status, body) = call(parts.router.clone(), "/j/health/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["service_version"], "9.9.9");
        assert_eq!(body["framework_version"], crate::health::FRAMEWORK_VERSION);
    }

    #[tokio::test]
    async fn status_reports_the_top_level_identity_not_the_telemetry_one() {
        let mut server = server_with("127.0.0.1:0");
        server.config.telemetry.service_name = Some("renamed-in-traces".into());
        server.config.telemetry.service_version = Some("0.0.0-traces".into());
        let parts = server.bind().await.unwrap();
        let (_, body) = call(parts.router.clone(), "/j/health/status").await;
        assert_eq!(body["service"], "test-service");
        assert_eq!(body["service_version"], "9.9.9");
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_runs_as_the_system_principal_with_the_configured_roles() {
        use jenny_core::port::Context;
        use jenny_core::task::Task;
        use std::sync::Mutex;

        /// The principal, its roles, and whether an authorizer was attached, per run.
        type Runs = Vec<(String, Vec<String>, bool)>;
        struct Seen(Arc<Mutex<Runs>>);

        #[async_trait::async_trait]
        impl Task for Seen {
            async fn execute(&self, cx: &Context) -> anyhow::Result<()> {
                let principal = cx.require_principal()?;
                self.0.lock().unwrap().push((
                    principal.to_string(),
                    principal.roles(),
                    cx.authorizer().is_some(),
                ));
                Ok(())
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut server = server_with("127.0.0.1:0");
        server.config.system.roles = vec!["Maintenance".into()];
        server.with_authorizer(Arc::new(AllowAll)).unwrap();
        let parts = server
            .schedule(ScheduledTask::new("tidy", Seen(seen.clone()), "*/1 * * * * * *").unwrap())
            .bind()
            .await
            .unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        handle.shutdown();
        serving.await.unwrap().unwrap();

        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert_eq!(
            seen[0],
            (
                "System[test-service/tasks]".to_string(),
                vec!["Maintenance".to_string()],
                true
            )
        );
    }

    #[tokio::test]
    async fn a_disabled_group_is_not_served_and_the_others_are() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.endpoints.probes.enabled = false;
        let parts = server.bind().await.unwrap();

        let (status, body) = call(parts.router.clone(), "/j/health/live").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["type"], "urn:jenny:problem:not-found");
        let (status, _) = call(parts.router.clone(), "/j/health/status").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn unmatched_routes_answer_with_a_problem_document() {
        let parts = server_with("127.0.0.1:0")
            .register(notes())
            .unwrap()
            .bind()
            .await
            .unwrap();

        let response = parts
            .router
            .clone()
            .oneshot(http::Request::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(http::header::CONTENT_TYPE).unwrap(),
            jenny_rest::PROBLEM_CONTENT_TYPE
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["type"], "urn:jenny:problem:not-found");
    }

    #[tokio::test]
    async fn a_wrong_method_answers_with_a_problem_document() {
        let parts = server_with("127.0.0.1:0")
            .register(notes())
            .unwrap()
            .bind()
            .await
            .unwrap();

        let response = parts
            .router
            .clone()
            .oneshot(
                http::Request::post("/api/notes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["type"], "urn:jenny:problem:method-not-allowed");
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_rejected_when_a_handler_reads_it() {
        let mut server = server_with("127.0.0.1:0");
        server.config.server.body_limit = 16;
        let parts = server
            .register(
                RestAdapter::new("echo")
                    .unwrap()
                    .mount(Routes::new("echo").post("/echo", |body: String| async move { body }))
                    .unwrap(),
            )
            .unwrap()
            .bind()
            .await
            .unwrap();

        let router = parts.router.clone();

        let within = router
            .clone()
            .oneshot(
                http::Request::post("/api/echo")
                    .body(Body::from("small"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(within.status(), StatusCode::OK);

        let over = router
            .oneshot(
                http::Request::post("/api/echo")
                    .body(Body::from("x".repeat(128)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn status_lists_rest_and_messaging_adapters() {
        use jenny_messaging::{MessagingAdapter, SubjectBinding};

        let parts = server_with("127.0.0.1:0")
            .register(notes())
            .unwrap()
            .register_messaging(
                MessagingAdapter::new("my-notes-events", "notes")
                    .unwrap()
                    .subscribe(SubjectBinding::new("archived")),
            )
            .bind()
            .await
            .unwrap();

        let (_, body) = call(parts.router.clone(), "/j/health/status").await;
        assert_eq!(body["adapters"][0]["kind"], "rest");
        assert_eq!(body["adapters"][0]["resources"][0], "urn:my-notes:notes");
        assert_eq!(body["adapters"][1]["kind"], "messaging");
        assert_eq!(body["adapters"][1]["resources"][0], "notes.archived");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn the_event_bus_is_available_during_wiring_and_checked_for_health() {
        use jenny_core::port::outbound::EventEnvelope;

        let mut server = server_with("127.0.0.1:0");
        let events = server.events().unwrap();
        events
            .publisher()
            .publish(EventEnvelope::new("note.created", b"{}".to_vec()))
            .await
            .unwrap();

        let parts = server.bind().await.unwrap();
        let (status, body) = call(parts.router.clone(), "/j/health/ready").await;
        assert_eq!(status, StatusCode::OK);

        let bus = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "event-bus")
            .expect("the runtime should register a check for the bus it started");
        assert_eq!(bus["kind"], "eventbus");
        assert_eq!(bus["status"], "up");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn events_carry_the_configured_headers_first_then_those_main_adds() {
        use jenny_core::port::{Context, Headers};

        #[derive(serde::Serialize)]
        struct Created;
        impl jenny_core::domain::DomainEvent for Created {
            fn name(&self) -> &str {
                "note.created"
            }
        }
        let cx =
            Context::new().with_principal(jenny_core::domain::Principal::builder("u-7").build());

        // Off by default.
        let mut server = server_with("127.0.0.1:0");
        let seen = HeaderRecorder::subscribe(&mut server);
        server.events().unwrap().publish(&Created, &cx).await;
        let headers = seen.next().await;
        assert!(!headers.contains_key("caller-subject"), "{headers:?}");
        assert!(!headers.contains_key("source-service"), "{headers:?}");

        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.events.headers.caller = true;
        server.config.messaging.events.headers.source = true;
        let seen = HeaderRecorder::subscribe(&mut server);
        let events =
            server
                .events()
                .unwrap()
                .enriched_with(|_: &Context, headers: &mut Headers| {
                    // The configured ones have run already.
                    let after = headers
                        .get("caller-subject")
                        .unwrap_or("not yet")
                        .to_string();
                    headers.insert("ran-after", after);
                });
        events.publish(&Created, &cx).await;
        let headers = seen.next().await;
        assert_eq!(headers["caller-subject"], "User[u-7]");
        assert_eq!(headers["source-service"], "test-service");
        assert_eq!(headers["source-version"], "9.9.9");
        assert_eq!(headers["ran-after"], "User[u-7]");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_bus_handler_runs_as_the_service_with_the_events_context() {
        use jenny_core::domain::{DomainError, Principal};
        use jenny_core::port::{Context, EventCaller, InboundEvent};
        use std::sync::Mutex;

        #[derive(serde::Serialize, serde::Deserialize)]
        struct NoteArchived {
            id: u32,
        }
        impl jenny_core::domain::DomainEvent for NoteArchived {
            fn name(&self) -> &str {
                "note.archived"
            }
        }

        type Seen = Vec<(u32, String, uuid::Uuid, String, Option<EventCaller>, bool)>;
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let record = seen.clone();
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.events.headers.caller = true;
        server.config.system.roles = vec!["Maintenance".into()];
        server
            .handle(
                "test-service.note.*",
                move |event: NoteArchived, cx: Context| {
                    let record = record.clone();
                    async move {
                        let principal = cx.require_principal()?;
                        assert!(principal.has_role("Maintenance"));
                        record.lock().unwrap().push((
                            event.id,
                            principal.to_string(),
                            cx.request_id(),
                            cx.get::<InboundEvent>().unwrap().name.clone(),
                            cx.get::<EventCaller>().cloned(),
                            cx.authorizer().is_some(),
                        ));
                        Ok::<(), DomainError>(())
                    }
                },
            )
            .unwrap();
        let err = server
            .with_authorizer(Arc::new(AllowAll))
            .err()
            .expect("the handler was built without it");
        assert!(err.to_string().contains("before handle()"), "{err}");

        let cx = Context::new().with_principal(Principal::builder("u-7").build());
        server
            .events()
            .unwrap()
            .publish(&NoteArchived { id: 7 }, &cx)
            .await;
        for _ in 0..200 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (id, principal, request_id, name, caller, authorized) = &seen[0];
        assert_eq!(*id, 7);
        assert_eq!(principal, "System[test-service/events]");
        assert_eq!(*request_id, cx.request_id(), "correlated with the request");
        assert_eq!(name, "note.archived");
        assert_eq!(caller.as_ref().unwrap().subject, "User[u-7]");
        assert!(!authorized);
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_bus_retry_does_not_hold_the_shutdown_past_the_drain_deadline() {
        use jenny_core::domain::{DomainError, Principal};
        use jenny_core::port::Context;
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(serde::Serialize, serde::Deserialize)]
        struct NoteArchived {
            id: u32,
        }
        impl jenny_core::domain::DomainEvent for NoteArchived {
            fn name(&self) -> &str {
                "note.archived"
            }
        }

        let calls = Arc::new(AtomicU32::new(0));
        let counted = calls.clone();
        let mut server = server_with("127.0.0.1:0");
        server.config.server.shutdown_timeout_seconds = 1;
        server
            .handle("test-service.note.*", move |_: NoteArchived, _: Context| {
                counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    Err::<(), _>(DomainError::unavailable(
                        "scopes stale",
                        Duration::from_secs(60),
                    ))
                }
            })
            .unwrap();
        let events = server.events().unwrap();
        let parts = server.bind().await.unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        let cx = Context::new().with_principal(Principal::builder("u-7").build());
        events.publish(&NoteArchived { id: 7 }, &cx).await;
        for _ in 0..200 {
            if calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "waiting to retry");

        let started = std::time::Instant::now();
        handle.shutdown();
        serving.await.unwrap().unwrap();
        // The drain deadline (no delay, a 1 s timeout), not the 60 s retry.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "given up, not retried");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn the_envelope_policy_restores_the_caller_on_the_bus() {
        use jenny_core::domain::{DomainError, Principal};
        use jenny_core::port::{Context, RestoredCaller};
        use std::sync::Mutex;

        #[derive(serde::Serialize, serde::Deserialize)]
        struct NoteArchived {
            id: u32,
        }
        impl jenny_core::domain::DomainEvent for NoteArchived {
            fn name(&self) -> &str {
                "note.archived"
            }
        }

        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let record = seen.clone();
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.events.headers.caller = true;
        server.config.messaging.inbound = serde_json::from_value(serde_json::json!({
            "subscriptions": [{ "subject": "test-service.note.*", "principal": "envelope" }]
        }))
        .unwrap();
        server
            .handle(
                "test-service.note.*",
                move |_: NoteArchived, cx: Context| {
                    let record = record.clone();
                    async move {
                        record.lock().unwrap().push((
                            cx.require_principal()?.subject(),
                            cx.get::<RestoredCaller>().is_some(),
                        ));
                        Ok::<(), DomainError>(())
                    }
                },
            )
            .unwrap();

        let cx = Context::new().with_principal(Principal::builder("u-7").build());
        server
            .events()
            .unwrap()
            .publish(&NoteArchived { id: 7 }, &cx)
            .await;
        for _ in 0..200 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [("User[u-7]".to_string(), true)]
        );
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_jetstream_adapter_without_a_nats_url_stops_the_service() {
        use jenny_core::domain::DomainError;
        use jenny_messaging::{MessagingAdapter, SubjectBinding};

        let adapter = MessagingAdapter::new("orders", "shop")
            .unwrap()
            .stream("SHOP")
            .on(
                SubjectBinding::new("orders.created"),
                |_: serde_json::Value, _: jenny_core::port::Context| async {
                    Ok::<(), DomainError>(())
                },
            );
        let Err(err) = server_with("127.0.0.1:0")
            .register_messaging(adapter)
            .bind()
            .await
        else {
            panic!("there is no NATS to consume from");
        };
        assert!(err.to_string().contains("`messaging.nats.url`"), "{err}");
    }

    /// Allows everything, to tell an attached authorizer from none.
    struct AllowAll;

    #[async_trait::async_trait]
    impl jenny_core::port::outbound::Authorizer for AllowAll {
        async fn authorize(
            &self,
            _: &jenny_core::domain::Principal,
            _: &jenny_core::port::AccessRequest,
        ) -> Result<(), jenny_core::domain::AuthorizationError> {
            Ok(())
        }
    }

    /// A bus listener that keeps the headers of every message it gets.
    #[cfg(feature = "messaging")]
    #[derive(Clone, Debug, Default)]
    struct HeaderRecorder(
        Arc<
            std::sync::Mutex<
                std::collections::VecDeque<std::collections::BTreeMap<String, String>>,
            >,
        >,
    );

    #[cfg(feature = "messaging")]
    impl HeaderRecorder {
        fn subscribe(server: &mut JennyServer) -> Self {
            let recorder = Self::default();
            server.subscribe(recorder.clone()).unwrap();
            recorder
        }

        async fn next(&self) -> std::collections::BTreeMap<String, String> {
            for _ in 0..200 {
                if let Some(headers) = self.0.lock().unwrap().pop_front() {
                    return headers;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no message reached the listener");
        }
    }

    #[cfg(feature = "messaging")]
    #[async_trait::async_trait]
    impl topmesys::EventConsumer for HeaderRecorder {
        type Topic = ();

        fn subscriptions(&self) -> topmesys::Subscriptions<()> {
            "test-service.note.*".into()
        }

        async fn handle_event(
            &self,
            _: &(),
            delivery: &topmesys::Delivery,
        ) -> Result<(), topmesys::HandlerError> {
            let headers = delivery
                .message()
                .headers()
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            self.0.lock().unwrap().push_back(headers);
            Ok(())
        }
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_subscribed_listener_receives_what_the_port_publishes() {
        use jenny_core::port::outbound::EventEnvelope;
        use std::sync::Mutex;
        use topmesys::{Delivery, EventConsumer, HandlerError, Subscriptions};

        #[derive(Debug)]
        struct Recorder(Arc<Mutex<Vec<String>>>);

        #[async_trait::async_trait]
        impl EventConsumer for Recorder {
            type Topic = ();

            fn subscriptions(&self) -> Subscriptions<()> {
                "test-service.note.*".into()
            }

            async fn handle_event(&self, _: &(), delivery: &Delivery) -> Result<(), HandlerError> {
                self.0
                    .lock()
                    .unwrap()
                    .push(delivery.message().topic().text().to_string());
                Ok(())
            }
        }

        let mut server = server_with("127.0.0.1:0");
        assert_eq!(server.service().name, "test-service");

        let seen = Arc::new(Mutex::new(Vec::new()));
        server.subscribe(Recorder(seen.clone())).unwrap();

        let events = server.events().unwrap();
        events
            .publisher()
            .publish(EventEnvelope::new("note.created", b"{}".to_vec()))
            .await
            .unwrap();

        // Give the broker's event loop a turn.
        for _ in 0..50 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["test-service.note.created"]
        );
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn without_a_nats_url_there_are_no_buckets() {
        let mut server = server_with("127.0.0.1:0");
        assert!(server.nats().is_none());
    }

    /// Needs `JENNY_TEST_NATS_URL`.
    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_configured_nats_opens_its_buckets_before_serving_and_reports_ready() {
        use jenny_core::port::{Store, StoreExt};

        let url = match std::env::var("JENNY_TEST_NATS_URL") {
            Ok(url) => url,
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_NATS_URL must be set in CI")
            }
            Err(_) => return eprintln!("skipping: JENNY_TEST_NATS_URL is not set"),
        };

        #[derive(serde::Serialize, serde::Deserialize)]
        struct Session {
            id: u32,
        }
        impl jenny_core::domain::Aggregate for Session {
            type Id = u32;
            const KIND: &'static str = "session";
            fn id(&self) -> u32 {
                self.id
            }
        }

        let namespace = format!("servertest-{}", uuid::Uuid::new_v4().simple());
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.namespace = Some(namespace.clone());
        server.config.messaging.nats.url = Some(url.clone());
        let sessions = server.nats().expect("a URL is configured").kv::<Session>();

        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        sessions.insert(Session { id: 1 }).await.unwrap();
        assert_eq!(sessions.load(&1).await.unwrap().id, 1);

        let (status, ready) = call(parts.router.clone(), "/j/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        let check = ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "nats")
            .expect("the runtime registers the NATS readiness check");
        assert_eq!(check["status"], "up");

        let client = async_nats::connect(&url).await.unwrap();
        async_nats::jetstream::new(client)
            .delete_key_value(format!("{namespace}-session"))
            .await
            .unwrap();
    }

    #[cfg(feature = "messaging")]
    #[test]
    fn nats_options_must_come_before_nats() {
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.nats.url = Some("nats://127.0.0.1:1".into());
        server.nats_options(|options| options).unwrap();
        assert!(server.nats().is_some());

        let Err(err) = server.nats_options(|options| options) else {
            panic!("nats_options() after nats() should be refused");
        };
        assert!(err.to_string().contains("must come before nats()"), "{err}");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn the_nats_options_hook_decides_what_bind_connects_with() {
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.nats.url = Some("nats://127.0.0.1:1".into());
        // A replacement that cannot connect anywhere: TLS against a plain port.
        server
            .nats_options(|_| async_nats::ConnectOptions::new().tls_first())
            .unwrap();
        let Err(err) = server.bind().await else {
            panic!("nothing listens on port 1");
        };
        assert!(format!("{err:#}").contains("connecting to NATS"), "{err:#}");
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn bind_connects_whenever_a_nats_url_is_configured() {
        let mut server = server_with("127.0.0.1:0");
        // Nothing listens there, and nothing called `nats()`: binding still connects.
        server.config.messaging.nats.url = Some("nats://127.0.0.1:1".into());
        let Err(err) = server.bind().await else {
            panic!("a NATS that cannot be reached should stop the service at startup");
        };
        let err = format!("{err:#}");
        assert!(err.contains("messaging.nats"), "{err}");
        assert!(
            err.contains("connecting to NATS at `nats://127.0.0.1:1`"),
            "{err}"
        );
    }

    /// Needs `JENNY_TEST_NATS_URL`.
    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_configured_nats_is_connected_and_checked_even_if_nothing_asked_for_it() {
        let Some(url) = nats_url() else { return };
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.nats.url = Some(url);
        let parts = server.bind().await.unwrap();
        let check = nats_check(parts.router.clone()).await;
        assert_eq!(check["status"], "up", "{check}");
    }

    /// Needs `JENNY_TEST_NATS_TLS_URL` and `JENNY_TEST_NATS_TLS_DIR`.
    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn bind_connects_to_nats_with_mtls_and_refuses_what_the_server_refuses() {
        let (url, dir) = match (
            std::env::var("JENNY_TEST_NATS_TLS_URL"),
            std::env::var("JENNY_TEST_NATS_TLS_DIR"),
        ) {
            (Ok(url), Ok(dir)) => (url, std::path::PathBuf::from(dir)),
            _ if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_NATS_TLS_URL and JENNY_TEST_NATS_TLS_DIR must be set in CI")
            }
            _ => {
                return eprintln!(
                    "skipping: JENNY_TEST_NATS_TLS_URL / JENNY_TEST_NATS_TLS_DIR are not set"
                );
            }
        };
        let tls = |client: Option<&str>| jenny_messaging::connection::NatsTlsConfig {
            ca: Some(dir.join("ca.crt")),
            cert: client.map(|name| dir.join(format!("{name}.crt"))),
            key: client.map(|name| dir.join(format!("{name}.key"))),
            ..Default::default()
        };

        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.nats.url = Some(url.clone());
        server.config.messaging.nats.tls = Some(tls(Some("client-a")));
        let parts = server.bind().await.unwrap();
        let check = nats_check(parts.router.clone()).await;
        assert_eq!(check["status"], "up", "{check}");

        for (client, reason) in [(None, "CertificateRequired"), (Some("other"), "UnknownCA")] {
            let mut server = server_with("127.0.0.1:0");
            server.config.messaging.nats.url = Some(url.clone());
            server.config.messaging.nats.tls = Some(tls(client));
            let Err(err) = server.bind().await else {
                panic!("{client:?}: the server refuses this client");
            };
            let err = format!("{err:#}");
            assert!(err.contains("connecting to NATS"), "{err}");
            assert!(err.contains(reason), "{reason} in {err}");
        }
    }

    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_jetstream_handler_over_nats_consumes_and_is_listed_in_status() {
        use jenny_core::domain::DomainError;
        use jenny_core::port::Context;
        use jenny_messaging::{MessagingAdapter, SubjectBinding};

        let Some(url) = nats_url() else {
            return;
        };
        let prefix = format!("srv{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let stream = prefix.to_uppercase();
        let client = async_nats::connect(&url).await.unwrap();
        let jetstream = async_nats::jetstream::new(client);
        jetstream
            .create_stream(async_nats::jetstream::stream::Config {
                name: stream.clone(),
                subjects: vec![format!("{prefix}.>")],
                ..Default::default()
            })
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let adapter = MessagingAdapter::new("orders", &prefix)
            .unwrap()
            .stream(&stream)
            .on(
                SubjectBinding::new("orders.created"),
                move |order: serde_json::Value, cx: Context| {
                    let tx = tx.clone();
                    async move {
                        let _ = tx.send((order, cx.principal().map(ToString::to_string)));
                        Ok::<(), DomainError>(())
                    }
                },
            );
        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.nats.url = Some(url);
        let parts = server.register_messaging(adapter).bind().await.unwrap();
        let router = parts.router.clone();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        jetstream
            .publish(format!("{prefix}.orders.created"), r#"{"id":1}"#.into())
            .await
            .unwrap()
            .await
            .unwrap();
        let (order, principal) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(order, serde_json::json!({ "id": 1 }));
        assert_eq!(principal.as_deref(), Some("System[test-service/events]"));

        let (_, body) = call(router, "/j/health/status").await;
        let consumer = &body["consumers"][0];
        assert_eq!(consumer["name"], "test-service-orders");
        assert_eq!(consumer["stream"], stream);
        assert_eq!(
            consumer["filter_subjects"][0],
            format!("{prefix}.orders.created")
        );
        assert!(consumer["pending"].is_u64(), "{consumer}");

        handle.shutdown();
        serving.await.unwrap().unwrap();
        jetstream.delete_stream(&stream).await.unwrap();
    }

    #[cfg(feature = "messaging")]
    fn nats_url() -> Option<String> {
        match std::env::var("JENNY_TEST_NATS_URL") {
            Ok(url) => Some(url),
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_NATS_URL must be set in CI")
            }
            Err(_) => {
                eprintln!("skipping: JENNY_TEST_NATS_URL is not set");
                None
            }
        }
    }

    /// The `nats` entry of the readiness report.
    #[cfg(feature = "messaging")]
    async fn nats_check(router: Router) -> serde_json::Value {
        let (_, ready) = call(router, "/j/health/ready").await;
        ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "nats")
            .expect("the runtime registers the NATS readiness check")
            .clone()
    }

    #[cfg(feature = "objects")]
    #[tokio::test]
    async fn without_an_objects_url_there_is_no_object_store() {
        let mut server = server_with("127.0.0.1:0");
        assert!(server.objects().unwrap().is_none());
    }

    #[cfg(feature = "objects")]
    #[tokio::test]
    async fn a_configured_object_store_is_built_once_and_reports_ready() {
        use jenny_core::port::{Blob, Blobs};

        let directory = tempfile::tempdir().unwrap();
        let mut server = server_with("127.0.0.1:0");
        server.config.objects.url = Some(format!("file://{}", directory.path().display()));
        let blobs = server.objects().unwrap().expect("a URL is configured");
        let again = server.objects().unwrap().unwrap();
        assert!(
            Arc::ptr_eq(&blobs, &again),
            "one store, one readiness check"
        );
        blobs.put("a/b", Blob::new(b"x".to_vec())).await.unwrap();

        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        let (status, ready) = call(parts.router.clone(), "/j/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        let checks: Vec<_> = ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["name"] == "objects")
            .collect();
        assert_eq!(checks.len(), 1, "{ready}");
        assert_eq!(checks[0]["status"], "up");
    }

    #[cfg(feature = "objects")]
    #[tokio::test]
    async fn an_object_store_url_that_does_not_parse_is_a_wiring_error() {
        let mut server = server_with("127.0.0.1:0");
        server.config.objects.url = Some("ftp://elsewhere".into());
        let err = format!("{:#}", server.objects().unwrap_err());
        assert!(err.contains("objects"), "{err}");
    }

    #[cfg(all(feature = "persistence", not(feature = "messaging")))]
    #[tokio::test]
    async fn an_outbox_without_a_bus_to_forward_to_is_a_wiring_error() {
        let mut server = server_with("127.0.0.1:0");
        server.config.persistence.postgres.url = Some("postgres://nobody@127.0.0.1:1/x".into());
        server.config.persistence.postgres.outbox = true;
        let err = server.postgres().unwrap_err();
        assert!(err.to_string().contains("messaging"), "{err}");
    }

    /// Needs `JENNY_TEST_POSTGRES_URL`.
    #[cfg(all(feature = "persistence", feature = "messaging"))]
    #[tokio::test]
    async fn with_the_outbox_a_committed_event_reaches_the_bus_through_the_relay() {
        use jenny_core::port::{Context, StoreExt};
        use std::sync::Mutex;
        use topmesys::{Delivery, EventConsumer, HandlerError, Subscriptions};

        let url = match std::env::var("JENNY_TEST_POSTGRES_URL") {
            Ok(url) => url,
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_POSTGRES_URL must be set in CI")
            }
            Err(_) => return eprintln!("skipping: JENNY_TEST_POSTGRES_URL is not set"),
        };

        #[derive(Debug)]
        struct Recorder(Arc<Mutex<Vec<String>>>);

        #[async_trait::async_trait]
        impl EventConsumer for Recorder {
            type Topic = ();

            fn subscriptions(&self) -> Subscriptions<()> {
                "outbox-test.note.*".into()
            }

            async fn handle_event(&self, _: &(), delivery: &Delivery) -> Result<(), HandlerError> {
                self.0
                    .lock()
                    .unwrap()
                    .push(delivery.message().topic().text().to_string());
                Ok(())
            }
        }

        #[derive(serde::Serialize, serde::Deserialize)]
        struct Note {
            id: u32,
        }
        impl jenny_core::domain::Aggregate for Note {
            type Id = u32;
            const KIND: &'static str = "note";
            fn id(&self) -> u32 {
                self.id
            }
        }
        #[derive(serde::Serialize)]
        struct NoteCreated {
            id: u32,
        }
        impl jenny_core::domain::DomainEvent for NoteCreated {
            fn name(&self) -> &str {
                "note.created"
            }
        }

        let mut server = server_with("127.0.0.1:0");
        server.config.messaging.namespace = Some("outbox-test".to_string());
        server.config.persistence.postgres.url = Some(url);
        server.config.persistence.postgres.outbox = true;
        let seen = Arc::new(Mutex::new(Vec::new()));
        server.subscribe(Recorder(seen.clone())).unwrap();

        let postgres = server.postgres().unwrap().expect("a URL is configured");
        assert!(postgres.has_outbox());
        let table = format!("server_outbox_{}", uuid::Uuid::new_v4().simple());
        let store = postgres.documents_in::<Note>(&table);
        let events = server.events().unwrap();

        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());

        store
            .add(Note { id: 1 }, NoteCreated { id: 1 })
            .raising(&events, &Context::new())
            .await
            .unwrap();
        for _ in 0..100 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            seen.lock()
                .unwrap()
                .contains(&"outbox-test.note.created".to_string()),
            "the relay forwarded the committed event to the bus"
        );

        jenny_persistence::sqlx::query(jenny_persistence::sqlx::AssertSqlSafe(format!(
            "DROP TABLE \"{table}\""
        )))
        .execute(postgres.pool())
        .await
        .unwrap();
        handle.shutdown();
        serving.await.unwrap().unwrap();
    }

    /// What `from_args` gets from telemetry init, minus the global subscriber.
    #[cfg(feature = "telemetry-prometheus")]
    fn with_a_registry(mut server: JennyServer) -> JennyServer {
        server.telemetry = Some(TelemetryHandle {
            tracer_provider: None,
            logger_provider: None,
            prometheus_registry: Some(prometheus::Registry::new()),
        });
        server
    }

    #[cfg(feature = "telemetry-prometheus")]
    #[tokio::test]
    async fn the_metrics_endpoint_can_require_basic_auth() {
        use crate::config::BasicAuthConfig;

        let mut server = with_a_registry(server_with("127.0.0.1:0"));
        server.config.server.endpoints.metrics.auth = Some(BasicAuthConfig {
            username: "prometheus".into(),
            password: "s3cret".into(),
        });
        let metrics = server.bind().await.unwrap().router;

        let unauthorized = metrics
            .clone()
            .oneshot(
                http::Request::get("/j/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        use base64::Engine as _;
        let credential = base64::engine::general_purpose::STANDARD.encode("prometheus:s3cret");
        let authorized = metrics
            .clone()
            .oneshot(
                http::Request::get("/j/metrics")
                    .header(http::header::AUTHORIZATION, format!("Basic {credential}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::OK);

        // A wrong method is challenged too, rather than answered.
        let wrong_method = metrics
            .oneshot(
                http::Request::post("/j/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_method.status(), StatusCode::UNAUTHORIZED);
    }

    #[cfg(feature = "telemetry-prometheus")]
    #[tokio::test]
    async fn metrics_move_to_the_management_listener_at_a_path_of_their_own() {
        let mut server = with_a_registry(managed_server());
        server.config.server.endpoints.metrics.endpoint.path = Some("/scrape".into());
        let parts = server.bind().await.unwrap();
        let management = parts.management.as_ref().unwrap().1.clone();

        let (status, _) = call(management.clone(), "/scrape").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            call(management, "/j/metrics").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(parts.router.clone(), "/scrape").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[cfg(feature = "persistence")]
    #[tokio::test]
    async fn without_a_postgres_url_there_is_no_pool_and_no_check() {
        let mut server = server_with("127.0.0.1:0");
        assert!(server.postgres().unwrap().is_none());

        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        let (_, ready) = call(parts.router.clone(), "/j/health/ready").await;
        assert!(
            ready["checks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["name"] != "postgres")
        );
    }

    /// Needs `JENNY_TEST_POSTGRES_URL`, like jenny-persistence's own database tests.
    #[cfg(feature = "persistence")]
    #[tokio::test]
    async fn a_configured_pool_is_prepared_before_serving_and_reported_ready() {
        use jenny_core::port::{Store, StoreExt};

        let url = match std::env::var("JENNY_TEST_POSTGRES_URL") {
            Ok(url) => url,
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_POSTGRES_URL must be set in CI")
            }
            Err(_) => return eprintln!("skipping: JENNY_TEST_POSTGRES_URL is not set"),
        };

        #[derive(serde::Serialize, serde::Deserialize)]
        struct Note {
            id: u32,
        }
        impl jenny_core::domain::Aggregate for Note {
            type Id = u32;
            const KIND: &'static str = "note";
            fn id(&self) -> u32 {
                self.id
            }
        }

        let mut server = server_with("127.0.0.1:0");
        server.config.persistence.postgres.url = Some(url);
        let postgres = server.postgres().unwrap().expect("a URL is configured");
        let table = format!("server_test_{}", uuid::Uuid::new_v4().simple());
        let store = postgres.documents_in::<Note>(&table);

        // The table does not exist until `bind` prepares the schema.
        let parts = server.register(notes()).unwrap().bind().await.unwrap();
        store.insert(Note { id: 1 }).await.unwrap();
        assert_eq!(store.load(&1).await.unwrap().id, 1);

        let (status, ready) = call(parts.router.clone(), "/j/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        let check = ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "postgres")
            .expect("the runtime registers the pool's readiness");
        assert_eq!(check["status"], "up");

        jenny_persistence::sqlx::query(jenny_persistence::sqlx::AssertSqlSafe(format!(
            "DROP TABLE \"{table}\""
        )))
        .execute(postgres.pool())
        .await
        .unwrap();
    }

    #[cfg(feature = "openapi")]
    #[tokio::test]
    async fn the_openapi_document_is_served_under_the_framework_path() {
        use utoipa::OpenApi as _;

        #[derive(serde::Deserialize, utoipa::ToSchema)]
        #[allow(dead_code)]
        struct NoteRequest {
            title: String,
        }

        #[derive(utoipa::OpenApi)]
        #[openapi(components(schemas(NoteRequest)))]
        struct NotesApi;

        let parts = server_with("127.0.0.1:0")
            .register(
                RestAdapter::new("my-notes")
                    .unwrap()
                    .with_openapi(NotesApi::openapi())
                    .mount(Routes::new("notes").get("/notes", || async { "[]" }))
                    .unwrap(),
            )
            .unwrap()
            .bind()
            .await
            .unwrap();

        let (status, body) = call(parts.router.clone(), "/j/openapi.json").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["components"]["schemas"]["NoteRequest"].is_object());
    }

    #[cfg(feature = "openapi")]
    fn documented_notes() -> RestAdapter {
        use utoipa::OpenApi as _;

        #[derive(utoipa::OpenApi)]
        #[openapi(info(title = "notes"))]
        struct NotesApi;

        RestAdapter::new("my-notes")
            .unwrap()
            .with_openapi(NotesApi::openapi())
            .mount(Routes::new("notes").get("/notes", || async { "[]" }))
            .unwrap()
    }

    #[cfg(feature = "openapi")]
    #[tokio::test]
    async fn the_openapi_document_can_move_to_the_api_listener_or_be_switched_off() {
        use crate::config::Listener;

        let mut server = managed_server();
        let endpoints = &mut server.config.server.endpoints;
        endpoints.openapi.listener = Some(Listener::Api);
        endpoints.openapi.path = Some("/docs/openapi.json".into());
        endpoints.swagger.enabled = false;
        let parts = server
            .register(documented_notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let management = parts.management.as_ref().unwrap().1.clone();

        let (status, body) = call(parts.router.clone(), "/docs/openapi.json").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["info"]["title"], "notes");
        assert_eq!(
            call(management.clone(), "/j/openapi.json").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(management, "/j/swagger/").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(parts.router.clone(), "/j/swagger/").await.0,
            StatusCode::NOT_FOUND
        );

        let mut server = server_with("127.0.0.1:0");
        server.config.server.endpoints.openapi.enabled = false;
        server.config.server.endpoints.swagger.enabled = false;
        let parts = server
            .register(documented_notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        assert_eq!(
            call(parts.router.clone(), "/j/openapi.json").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[cfg(feature = "swagger-ui")]
    #[tokio::test]
    async fn swagger_ui_loads_the_document_from_the_openapi_group() {
        let mut server = server_with("127.0.0.1:0");
        let endpoints = &mut server.config.server.endpoints;
        endpoints.openapi.path = Some("/docs/openapi.json".into());
        endpoints.swagger.enabled = true;
        endpoints.swagger.path = Some("/docs/ui".into());
        let parts = server
            .register(documented_notes())
            .unwrap()
            .bind()
            .await
            .unwrap();

        let response = parts
            .router
            .clone()
            .oneshot(
                http::Request::get("/docs/ui/swagger-initializer.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let script = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(script.contains("\"/docs/openapi.json\""), "{script}");
        assert_eq!(
            call(parts.router.clone(), "/j/openapi.json").await.0,
            StatusCode::NOT_FOUND,
            "no copy at the old place"
        );

        // Off by default, and following `openapi` when that is off.
        let parts = server_with("127.0.0.1:0")
            .register(documented_notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        assert_eq!(
            call(parts.router.clone(), "/j/swagger/").await.0,
            StatusCode::NOT_FOUND
        );
        let mut server = server_with("127.0.0.1:0");
        server.config.server.endpoints.swagger.enabled = true;
        server.config.server.endpoints.openapi.enabled = false;
        let parts = server
            .register(documented_notes())
            .unwrap()
            .bind()
            .await
            .unwrap();
        assert_eq!(
            call(parts.router.clone(), "/j/swagger/").await.0,
            StatusCode::NOT_FOUND
        );
    }

    /// The lease every scheduled run carried.
    #[derive(Default)]
    struct LeasedRuns(std::sync::Mutex<Vec<Option<jenny_core::port::TaskLease>>>);

    struct Witness(Arc<LeasedRuns>);

    #[async_trait::async_trait]
    impl jenny_core::task::Task for Witness {
        async fn execute(&self, cx: &jenny_core::port::Context) -> anyhow::Result<()> {
            self.0
                .0
                .lock()
                .unwrap()
                .push(cx.get::<jenny_core::port::TaskLease>().cloned());
            Ok(())
        }
    }

    fn leasing(backend: crate::config::LeaseBackend, ttl: u64) -> JennyServer {
        let mut server = server_with("127.0.0.1:0");
        server.config.tasks.lease = Some(crate::config::LeaseConfig { backend, ttl });
        server
    }

    /// Bind with a `*/1` task, let it fire, and return what its runs carried.
    async fn leased_runs(server: JennyServer) -> Vec<Option<jenny_core::port::TaskLease>> {
        let runs = Arc::new(LeasedRuns::default());
        let task = ScheduledTask::new("tick", Witness(runs.clone()), "*/1 * * * * * *").unwrap();
        let parts = server.schedule(task).bind().await.unwrap();
        tokio::time::sleep(Duration::from_millis(2_200)).await;
        parts.scheduler.as_ref().unwrap().abort();
        std::mem::take(&mut *runs.0.lock().unwrap())
    }

    #[test]
    fn without_tasks_lease_there_is_no_lease() {
        assert!(server_with("127.0.0.1:0").lease().unwrap().is_none());
    }

    #[test]
    fn a_memory_lease_is_built_once_and_handed_out() {
        let mut server = leasing(crate::config::LeaseBackend::Memory, 30);
        let first = server.lease().unwrap().expect("configured");
        let second = server.lease().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "the same lease every time");
    }

    #[tokio::test]
    async fn a_lease_ttl_of_zero_stops_the_service() {
        let mut server = leasing(crate::config::LeaseBackend::Memory, 0);
        let err = server
            .lease()
            .err()
            .expect("a misconfigured lease is refused")
            .to_string();
        assert!(err.contains("tasks.lease.ttl"), "{err}");
        let Err(err) = leasing(crate::config::LeaseBackend::Memory, 0).bind().await else {
            panic!("bind should refuse a ttl of 0");
        };
        assert!(err.to_string().contains("tasks.lease.ttl"), "{err}");
    }

    #[tokio::test]
    async fn with_a_memory_lease_scheduled_runs_carry_their_slot() {
        let runs = leased_runs(leasing(crate::config::LeaseBackend::Memory, 30)).await;
        assert!(!runs.is_empty());
        for run in runs {
            let lease = run.expect("a leased run carries its TaskLease");
            assert!(
                lease.key.starts_with("test-service/tasks/tick/"),
                "{}",
                lease.key
            );
        }
    }

    #[test]
    fn a_postgres_lease_needs_a_postgres() {
        let err = leasing(crate::config::LeaseBackend::Postgres, 30)
            .lease()
            .err()
            .expect("a misconfigured lease is refused")
            .to_string();
        assert!(err.contains("tasks.lease.backend: postgres"), "{err}");
        if cfg!(feature = "persistence") {
            assert!(err.contains("persistence.postgres.url"), "{err}");
        } else {
            assert!(err.contains("`persistence` feature"), "{err}");
        }
    }

    #[test]
    fn a_nats_lease_needs_a_nats() {
        let err = leasing(crate::config::LeaseBackend::Nats, 30)
            .lease()
            .err()
            .expect("a misconfigured lease is refused")
            .to_string();
        assert!(err.contains("tasks.lease.backend: nats"), "{err}");
        if cfg!(feature = "messaging") {
            assert!(err.contains("messaging.nats.url"), "{err}");
        } else {
            assert!(err.contains("`messaging` feature"), "{err}");
        }
    }

    /// Needs `JENNY_TEST_POSTGRES_URL`. In a schema of its own, as `jenny_leases` is one
    /// table per database.
    #[cfg(feature = "persistence")]
    #[tokio::test]
    async fn a_postgres_lease_table_is_created_at_bind_and_holds_each_slot() {
        let url = match std::env::var("JENNY_TEST_POSTGRES_URL") {
            Ok(url) => url,
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("JENNY_TEST_POSTGRES_URL must be set in CI")
            }
            Err(_) => return eprintln!("skipping: JENNY_TEST_POSTGRES_URL is not set"),
        };
        let schema = format!("server_lease_{}", uuid::Uuid::new_v4().simple());
        let admin = jenny_persistence::sqlx::PgPool::connect(&url)
            .await
            .unwrap();
        jenny_persistence::sqlx::query(jenny_persistence::sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA \"{schema}\""
        )))
        .execute(&admin)
        .await
        .unwrap();
        let separator = if url.contains('?') { '&' } else { '?' };

        let mut server = leasing(crate::config::LeaseBackend::Postgres, 30);
        server.config.persistence.postgres.url =
            Some(format!("{url}{separator}options=-csearch_path%3D{schema}"));
        let runs = leased_runs(server).await;
        assert!(!runs.is_empty());
        assert!(runs.iter().all(Option::is_some));

        let held: i64 =
            jenny_persistence::sqlx::query_scalar(jenny_persistence::sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM \"{schema}\".jenny_leases"
            )))
            .fetch_one(&admin)
            .await
            .unwrap();
        // An abort can land between a slot's row and its run, never the other way.
        assert!(held as usize >= runs.len(), "a row per slot, none released");
        jenny_persistence::sqlx::query(jenny_persistence::sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA \"{schema}\" CASCADE"
        )))
        .execute(&admin)
        .await
        .unwrap();
    }

    /// Needs `JENNY_TEST_NATS_URL`. Uses the runtime's bucket, `<namespace>-leases`, in a
    /// namespace of its own, and
    /// deletes it.
    #[cfg(feature = "messaging")]
    #[tokio::test]
    async fn a_nats_lease_bucket_is_created_at_bind_with_the_ttl_as_max_age() {
        let Some(url) = nats_url() else { return };
        let namespace = format!("servertest-{}", uuid::Uuid::new_v4().simple());
        let name = format!("{namespace}-leases");
        let mut server = leasing(crate::config::LeaseBackend::Nats, 7);
        server.config.messaging.namespace = Some(namespace);
        server.config.messaging.nats.url = Some(url.clone());
        let runs = leased_runs(server).await;
        assert!(!runs.is_empty());
        assert!(runs.iter().all(Option::is_some));

        let jetstream = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
        let bucket = jetstream
            .get_key_value(&name)
            .await
            .expect("bind created the bucket");
        let status = bucket.status().await.unwrap();
        assert_eq!(status.info.config.max_age, Duration::from_secs(7));
        jetstream.delete_key_value(&name).await.unwrap();
    }
}
