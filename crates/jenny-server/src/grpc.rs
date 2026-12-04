//! gRPC beside REST (ADR-021): which listener answers which gRPC service, and the
//! content-type routing in front of the REST router.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::task::{Context as TaskContext, Poll};

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::response::Response;
use futures::future::BoxFuture;
use jenny_grpc::security::Peer;
use jenny_grpc::{GrpcAdapter, GrpcHealth, GrpcReflection, GrpcRouter};
use tokio::sync::watch;
use tower::{Service, ServiceExt as _};

use crate::config::{HttpConfig, Listener};
use crate::endpoints::{Group, Layout};
use crate::health::HealthRegistry;

/// The gRPC services of each listener, and the switch that ends server streams.
pub(crate) struct GrpcRouters {
    pub api: GrpcRouter,
    pub management: GrpcRouter,
    /// `server.grpc.address`'s, when it is set.
    pub grpc: Option<GrpcRouter>,
    pub stop: watch::Sender<bool>,
}

/// Place the adapters' services, `grpc_health` and `grpc_reflection` on their
/// listeners. Fails on a service served twice on one listener.
///
/// `stream_limits` are the ones every REST stream counts against (`server.streams`):
/// each adapter that has none of its own gets them, so its server streams share the
/// count (ADR-022, decision 8). `None` without the `streams` feature.
pub(crate) fn routers(
    adapters: Vec<GrpcAdapter>,
    server: &HttpConfig,
    layout: &Layout,
    health: &HealthRegistry,
    stream_limits: Option<jenny_core::streams::StreamLimits>,
) -> anyhow::Result<GrpcRouters> {
    let (stop, stopping) = watch::channel(false);
    let max_message_size = server.grpc.max_message_size.unwrap_or(server.body_limit);
    let contracts: Vec<_> = adapters
        .iter()
        .flat_map(|adapter| adapter.contracts().into_iter().cloned())
        .collect();
    let services: Vec<String> = adapters
        .iter()
        .flat_map(|adapter| adapter.services().map(|(_, service)| service.name.clone()))
        .collect();

    let mut api = GrpcRouter::new(stopping.clone());
    let mut management = GrpcRouter::new(stopping.clone());
    let mut grpc = server
        .grpc
        .address
        .as_ref()
        .map(|_| GrpcRouter::new(stopping.clone()));
    let mut on = |listener: Listener,
                  add: &mut dyn FnMut(GrpcRouter) -> anyhow::Result<GrpcRouter>|
     -> anyhow::Result<()> {
        let router = match (listener, grpc.as_mut()) {
            (Listener::Management, _) => &mut management,
            (Listener::Grpc, Some(grpc)) => grpc,
            _ => &mut api,
        };
        let taken = std::mem::replace(router, GrpcRouter::new(stopping.clone()));
        *router = add(taken)?;
        Ok(())
    };

    let services_on = if server.grpc.address.is_some() {
        Listener::Grpc
    } else {
        Listener::Api
    };
    for adapter in adapters {
        let adapter = match &stream_limits {
            Some(limits) if adapter.configured_stream_limits().is_none() => {
                adapter.stream_limits(limits.clone())
            }
            _ => adapter,
        };
        let mut adapter = Some(adapter);
        on(services_on, &mut |router| {
            router.adapter(adapter.take().expect("added once"), max_message_size)
        })?;
    }
    let health_served = layout.get(Group::GrpcHealth);
    if let Some(placement) = health_served {
        let readiness = CachedReadiness::new(health.clone());
        let mut service = Some(GrpcHealth::new(services.clone(), move || {
            let readiness = readiness.clone();
            Box::pin(async move { readiness.get().await })
        }));
        let log_requests = placement.log_requests;
        on(placement.listener, &mut |router| {
            router.health(service.take().expect("added once"), log_requests)
        })?;
    }
    if let Some(placement) = layout.get(Group::GrpcReflection) {
        let also = health_served
            .map(|_| jenny_grpc::health::HEALTH_SERVICE.to_string())
            .into_iter();
        let mut service = Some(GrpcReflection::new(&contracts, also));
        let log_requests = placement.log_requests;
        on(placement.listener, &mut |router| {
            router.reflection(service.take().expect("added once"), log_requests)
        })?;
    }
    drop(on);
    Ok(GrpcRouters {
        api,
        management,
        grpc,
        stop,
    })
}

/// How long one answer of the health checks serves every gRPC health call. `Watch` looks
/// again each second per stream, and health needs no credentials: without this, each
/// open stream would run every check (a database ping, a NATS round trip) each second.
const READINESS_TTL: std::time::Duration = std::time::Duration::from_secs(1);

/// [`HealthRegistry::is_ready`], run at most once per [`READINESS_TTL`] however many
/// health calls ask; stopping is seen at once, since it needs no check.
#[derive(Clone)]
struct CachedReadiness {
    registry: HealthRegistry,
    last: std::sync::Arc<tokio::sync::Mutex<Option<(tokio::time::Instant, bool)>>>,
}

impl CachedReadiness {
    fn new(registry: HealthRegistry) -> Self {
        Self {
            registry,
            last: Default::default(),
        }
    }

    async fn get(&self) -> bool {
        if self.registry.stopping() || !self.registry.started() {
            return false;
        }
        // One caller runs the checks; the others wait for its answer.
        let mut last = self.last.lock().await;
        if let Some((at, ready)) = *last
            && at.elapsed() < READINESS_TTL
        {
            return ready;
        }
        let ready = self.registry.is_ready().await;
        *last = Some((tokio::time::Instant::now(), ready));
        ready
    }
}

/// `http` with requests whose `content-type` is `application/grpc…` taken out first and
/// answered by `grpc`, with the connection's peer as a [`Peer`].
///
/// The steer sits outside every REST layer, so a gRPC call gets the gRPC adapter's span,
/// request id and metrics instead of the HTTP ones, not both. `ConnectInfo`, the
/// connection's `ClientCertificate` and `ForwardedClientCertificates` are put into the
/// request outside it, so both sides see them.
pub(crate) fn steer(grpc: GrpcRouter, http: Router) -> Router {
    Router::new().fallback_service(Steer { grpc, http })
}

/// What a gRPC listener of its own answers anything but gRPC with.
pub(crate) fn grpc_only(grpc: GrpcRouter) -> Router {
    steer(
        grpc,
        Router::new().fallback(|| async { StatusCode::UNSUPPORTED_MEDIA_TYPE }),
    )
}

#[derive(Clone)]
struct Steer {
    grpc: GrpcRouter,
    http: Router,
}

impl Service<Request> for Steer {
    type Response = Response;
    type Error = Infallible;
    type Future = BoxFuture<'static, Result<Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        let grpc = request
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(jenny_grpc::is_grpc);
        if grpc {
            if let Some(ConnectInfo(peer)) = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .copied()
            {
                request.extensions_mut().insert(Peer(peer));
            }
            let call = self.grpc.call(request);
            Box::pin(async move {
                let response = call.await?;
                Ok(response.map(axum::body::Body::new))
            })
        } else {
            let http = self.http.clone();
            Box::pin(http.oneshot(request))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jenny_core::port::outbound::HealthCheck;

    use super::*;

    struct Counted(Arc<AtomicUsize>);

    #[async_trait]
    impl HealthCheck for Counted {
        fn name(&self) -> &str {
            "counted"
        }
        async fn check(&self) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn many_health_calls_run_the_checks_once_per_interval() {
        let runs = Arc::new(AtomicUsize::new(0));
        let registry = HealthRegistry::new(vec![Arc::new(Counted(runs.clone()))]);
        let readiness = CachedReadiness::new(registry.clone());
        assert!(!readiness.get().await, "not started yet");
        registry.mark_started();

        let answers = futures::future::join_all((0..50).map(|_| readiness.get())).await;
        assert!(answers.into_iter().all(|ready| ready));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        tokio::time::advance(READINESS_TTL).await;
        assert!(readiness.get().await);
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        registry.mark_stopping();
        assert!(!readiness.get().await, "stopping is seen at once");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }
}
