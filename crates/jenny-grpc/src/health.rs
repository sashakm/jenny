//! `grpc.health.v1.Health`, answered from the service's readiness (ADR-020's
//! `grpc_health` group).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{Stream, StreamExt as _};
use tonic::Status;
use tonic::server::Grpc;
use tonic_prost::ProstCodec;

use crate::router::FrameworkService;
use crate::routes::{Call, GrpcResponse, Method, Once, UntilStopped, limited};

/// The service's full name.
pub const HEALTH_SERVICE: &str = "grpc.health.v1.Health";

/// How often `Watch` looks at readiness again.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// `grpc.health.v1.HealthCheckRequest`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct HealthCheckRequest {
    #[prost(string, tag = "1")]
    pub service: String,
}

/// `grpc.health.v1.HealthCheckResponse`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct HealthCheckResponse {
    #[prost(enumeration = "ServingStatus", tag = "1")]
    pub status: i32,
}

/// `grpc.health.v1.HealthCheckResponse.ServingStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum ServingStatus {
    Unknown = 0,
    Serving = 1,
    NotServing = 2,
    ServiceUnknown = 3,
}

type Readiness = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// The standard health service over the readiness the `probes` group's `ready` reports:
/// the same `HealthCheck`s, and `NOT_SERVING` once shutdown has begun.
///
/// `Check` answers for the whole server (an empty `service`) and for each gRPC service
/// served, all alike; any other name is `NOT_FOUND`. `Watch` sends the status, then
/// every change, looking again each second, and `SERVICE_UNKNOWN` for an unknown name.
#[derive(Clone)]
pub struct GrpcHealth {
    services: Arc<BTreeSet<String>>,
    ready: Readiness,
}

impl GrpcHealth {
    /// Health for `services` (full names), serving while `ready` answers `true`.
    pub fn new(
        services: impl IntoIterator<Item = String>,
        ready: impl Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
    ) -> Self {
        Self {
            services: Arc::new(services.into_iter().collect()),
            ready: Arc::new(ready),
        }
    }

    fn knows(&self, service: &str) -> bool {
        service.is_empty() || service == HEALTH_SERVICE || self.services.contains(service)
    }

    async fn status(&self) -> ServingStatus {
        if (self.ready)().await {
            ServingStatus::Serving
        } else {
            ServingStatus::NotServing
        }
    }

    pub(crate) fn into_service(self) -> FrameworkService {
        let mut methods: HashMap<&'static str, Arc<dyn Method<()>>> = HashMap::new();
        methods.insert("Check", Arc::new(CheckMethod(self.clone())));
        methods.insert("Watch", Arc::new(WatchMethod(self)));
        FrameworkService {
            name: HEALTH_SERVICE,
            methods,
        }
    }
}

struct CheckMethod(GrpcHealth);

impl Method<()> for CheckMethod {
    fn call(&self, (): (), call: Call) -> BoxFuture<'static, GrpcResponse> {
        let health = self.0.clone();
        Box::pin(async move {
            let once = Once::new(health);
            let service = tower::service_fn(move |request: tonic::Request<HealthCheckRequest>| {
                let taken = once.take();
                async move {
                    let health = taken?;
                    let name = request.into_inner().service;
                    if !health.knows(&name) {
                        return Err(Status::not_found(format!("no service `{name}`")));
                    }
                    Ok(tonic::Response::new(HealthCheckResponse {
                        status: health.status().await as i32,
                    }))
                }
            });
            Grpc::new(ProstCodec::<HealthCheckResponse, HealthCheckRequest>::default())
                .max_decoding_message_size(call.limit)
                .unary(service, limited(call.request, call.limit))
                .await
        })
    }
}

struct WatchMethod(GrpcHealth);

impl Method<()> for WatchMethod {
    fn call(&self, (): (), call: Call) -> BoxFuture<'static, GrpcResponse> {
        let health = self.0.clone();
        Box::pin(async move {
            let once = Once::new(health);
            let stopping = call.stopping.clone();
            let service = tower::service_fn(move |request: tonic::Request<HealthCheckRequest>| {
                let taken = once.take();
                let stopping = stopping.clone();
                async move {
                    let health = taken?;
                    let name = request.into_inner().service;
                    let stream: std::pin::Pin<
                        Box<dyn Stream<Item = Result<HealthCheckResponse, Status>> + Send>,
                    > = if health.knows(&name) {
                        Box::pin(watch(health))
                    } else {
                        Box::pin(
                            futures::stream::once(async {
                                Ok(HealthCheckResponse {
                                    status: ServingStatus::ServiceUnknown as i32,
                                })
                            })
                            .chain(futures::stream::pending()),
                        )
                    };
                    Ok(tonic::Response::new(UntilStopped::new(stream, stopping)))
                }
            });
            Grpc::new(ProstCodec::<HealthCheckResponse, HealthCheckRequest>::default())
                .max_decoding_message_size(call.limit)
                .server_streaming(service, limited(call.request, call.limit))
                .await
        })
    }
}

/// The status now, then each change.
fn watch(health: GrpcHealth) -> impl Stream<Item = Result<HealthCheckResponse, Status>> + Send {
    futures::stream::unfold((health, None), |(health, last)| async move {
        loop {
            if last.is_some() {
                tokio::time::sleep(WATCH_INTERVAL).await;
            }
            let status = health.status().await;
            if last != Some(status) {
                let response = HealthCheckResponse {
                    status: status as i32,
                };
                return Some((Ok(response), (health, Some(status))));
            }
        }
    })
}
