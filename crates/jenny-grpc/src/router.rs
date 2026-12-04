//! One tower service answering every gRPC call of a listener: request ids, the call
//! span, metrics, authentication, authorization, then the method.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context as TaskContext, Poll};
use std::time::Instant;

use bytes::Bytes;
use futures::future::BoxFuture;
use http::{HeaderMap, HeaderValue};
use http_body::{Body as HttpBody, Frame, SizeHint};
use jenny_core::credentials::{self, Connection, ForwardedClientCertificates, MISSING};
use jenny_core::domain::{ClientCertificate, Urn};
use jenny_core::metrics::{Histogram, framework};
use jenny_core::port::Context;
use jenny_core::streams::StreamLimits;
use tokio::sync::watch;
use tonic::Status;
use tracing::{Instrument as _, Span};
use uuid::Uuid;

use crate::adapter::GrpcAdapter;
use crate::routes::{Call, Contexts, GrpcRequest, GrpcResponse, Method};
use crate::security::{Authentication, Authorization, Peer, access_request};
use crate::status::authentication_status;

/// The metadata key carrying the id that correlates a call across logs and traces, as
/// REST's header does.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// The label of a service or method no registered service declares.
pub const OTHER: &str = "other";

static DURATION: LazyLock<Histogram> = LazyLock::new(|| {
    framework::duration(
        "rpc.server.call.duration",
        "How long the server took to answer a gRPC call, by service, method and status",
    )
});

/// The methods of a service the framework serves itself (health, reflection).
pub(crate) struct FrameworkService {
    pub(crate) name: &'static str,
    pub(crate) methods: HashMap<&'static str, Arc<dyn Method<()>>>,
}

enum Target {
    /// A service of the application, mounted on a [`GrpcAdapter`].
    Application {
        resource: Urn,
        methods: HashMap<String, Arc<dyn Method<()>>>,
        authentication: Option<Authentication>,
        authorization: Option<Authorization>,
        limit: usize,
        stream_limits: Option<StreamLimits>,
    },
    /// Health or reflection: no credentials, not measured.
    Framework {
        methods: HashMap<&'static str, Arc<dyn Method<()>>>,
        traced: bool,
    },
}

/// Every gRPC service of one listener, dispatched by the call's path.
///
/// `jenny-server` builds one per listener that serves gRPC, from the registered
/// [`GrpcAdapter`]s and the `grpc_health` and `grpc_reflection` groups placed there, and
/// routes requests with `content-type: application/grpc…` to it ahead of REST. It is a
/// `tower::Service`, so a test calls it in-process with `tonic::client::Grpc`.
///
/// Per call it reads `x-request-id` (a UUID, minted otherwise) and echoes it in the
/// response metadata; traces the call in a `debug` span with `rpc.system`,
/// `rpc.service`, `rpc.method`, `rpc.grpc.status_code` and the request id, continued
/// from `traceparent`/`tracestate` through `jenny_core::trace`; records
/// `rpc.server.call.duration` for the application's services, a method no service
/// declares as `other`; authenticates and authorizes as the adapter says; and answers
/// `UNIMPLEMENTED` for a service or method no one declares.
#[derive(Clone)]
pub struct GrpcRouter {
    inner: Arc<Inner>,
}

struct Inner {
    services: HashMap<String, Target>,
    stopping: watch::Receiver<bool>,
}

impl GrpcRouter {
    /// An empty router. Server streams end with `UNAVAILABLE` once `stopping` turns
    /// true.
    pub fn new(stopping: watch::Receiver<bool>) -> Self {
        Self {
            inner: Arc::new(Inner {
                services: HashMap::new(),
                stopping,
            }),
        }
    }

    fn inner_mut(&mut self) -> &mut Inner {
        Arc::get_mut(&mut self.inner).expect("the router is built before it is cloned")
    }

    /// Serve `adapter`'s services, with messages up to `max_message_size` bytes unless
    /// the adapter set its own limit. Fails when a service is served already.
    pub fn adapter(
        mut self,
        adapter: GrpcAdapter,
        max_message_size: usize,
    ) -> anyhow::Result<Self> {
        let limit = adapter
            .configured_max_message_size()
            .unwrap_or(max_message_size);
        let crate::adapter::Parts {
            services,
            authentication,
            authorization,
            stream_limits,
        } = adapter.into_parts();
        for service in services {
            self.claim(&service.descriptor.name)?;
            self.inner_mut().services.insert(
                service.descriptor.name.clone(),
                Target::Application {
                    resource: service.resource,
                    methods: service.methods,
                    authentication: authentication.clone(),
                    authorization: authorization.clone(),
                    limit,
                    stream_limits: stream_limits.clone(),
                },
            );
        }
        Ok(self)
    }

    /// Answer `grpc.health.v1.Health`, traced only when `log_requests`.
    pub fn health(self, health: crate::GrpcHealth, log_requests: bool) -> anyhow::Result<Self> {
        self.framework(health.into_service(), log_requests)
    }

    /// Answer `grpc.reflection.v1` and `v1alpha`, traced only when `log_requests`.
    pub fn reflection(
        mut self,
        reflection: crate::GrpcReflection,
        log_requests: bool,
    ) -> anyhow::Result<Self> {
        for service in reflection.into_services() {
            self = self.framework(service, log_requests)?;
        }
        Ok(self)
    }

    fn framework(mut self, service: FrameworkService, traced: bool) -> anyhow::Result<Self> {
        self.claim(service.name)?;
        self.inner_mut().services.insert(
            service.name.to_string(),
            Target::Framework {
                methods: service.methods,
                traced,
            },
        );
        Ok(self)
    }

    fn claim(&self, name: &str) -> anyhow::Result<()> {
        if self.inner.services.contains_key(name) {
            anyhow::bail!("the gRPC service `{name}` is served twice on one listener");
        }
        Ok(())
    }

    /// Whether any service is served.
    pub fn is_empty(&self) -> bool {
        self.inner.services.is_empty()
    }

    /// The full names of the services served, sorted.
    pub fn service_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.services.keys().cloned().collect();
        names.sort();
        names
    }
}

impl<B> tower::Service<http::Request<B>> for GrpcRouter
where
    B: HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    type Response = GrpcResponse;
    type Error = Infallible;
    type Future = BoxFuture<'static, Result<GrpcResponse, Infallible>>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let inner = self.inner.clone();
        let request = request.map(tonic::body::Body::new);
        Box::pin(async move { Ok(inner.dispatch(request).await) })
    }
}

impl Inner {
    async fn dispatch(self: Arc<Self>, request: GrpcRequest) -> GrpcResponse {
        let started = Instant::now();
        let path = request.uri().path().to_string();
        let (service, method) = split(&path);
        let target = self.services.get(service);
        let known = |methods: bool| if methods { method } else { OTHER };
        let (service_label, method_label, measured, traced) = match target {
            Some(Target::Application { methods, .. }) => {
                (service, known(methods.contains_key(method)), true, true)
            }
            Some(Target::Framework { methods, traced }) => {
                (service, known(methods.contains_key(method)), false, *traced)
            }
            None => (OTHER, OTHER, true, true),
        };
        let (service_label, method_label) = (service_label.to_string(), method_label.to_string());

        let request_id = request
            .headers()
            .get(REQUEST_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok())
            .unwrap_or_else(Uuid::new_v4);

        let span = if traced {
            let span = tracing::debug_span!(
                "call",
                otel.name = %format_args!("{service_label}/{method_label}"),
                rpc.system = "grpc",
                rpc.service = %service_label,
                rpc.method = %method_label,
                rpc.grpc.status_code = tracing::field::Empty,
                request_id = %request_id,
            );
            // Right after creating it: a started span cannot change parent.
            jenny_core::trace::continue_from(&span, |name| {
                request.headers().get(name)?.to_str().ok()
            });
            span
        } else {
            Span::none()
        };

        let mut response = self
            .answer(request, target, method, &path, request_id)
            .instrument(span.clone())
            .await;
        if let Ok(value) = HeaderValue::from_str(&request_id.to_string()) {
            response.headers_mut().insert(REQUEST_ID_HEADER, value);
        }
        let status = grpc_status(response.headers());
        let observer = Observer {
            started,
            service: service_label,
            method: method_label,
            measured,
            traced,
            span,
            done: false,
        };
        response.map(|body| {
            tonic::body::Body::new(Observed {
                inner: body,
                status,
                observer,
            })
        })
    }

    async fn answer(
        &self,
        request: GrpcRequest,
        target: Option<&Target>,
        method: &str,
        path: &str,
        request_id: Uuid,
    ) -> GrpcResponse {
        let context = Context::new().with_request_id(request_id);
        match target {
            None => Status::unimplemented(format!("no service answers `{path}`")).into_http(),
            Some(Target::Framework { methods, .. }) => match methods.get(method) {
                Some(handler) => {
                    handler
                        .call(
                            (),
                            Call {
                                request,
                                context,
                                limit: 64 * 1024,
                                stopping: self.stopping.clone(),
                                limits: None,
                                resource: None,
                                path: path.to_string(),
                                contexts: Contexts::default(),
                            },
                        )
                        .await
                }
                None => Status::unimplemented(format!("no method answers `{path}`")).into_http(),
            },
            Some(Target::Application {
                resource,
                methods,
                authentication,
                authorization,
                limit,
                stream_limits,
            }) => {
                let handler = methods.get(method);
                let (parts, body) = request.into_parts();
                let context = match gate(
                    &parts,
                    context,
                    authentication.as_ref(),
                    authorization.as_ref(),
                    resource,
                    handler.map(|_| path),
                )
                .await
                {
                    Ok(context) => context,
                    Err(status) => return status.into_http(),
                };
                let request = GrpcRequest::from_parts(parts, body);
                let contexts = Contexts::new(
                    request_id,
                    context.principal().cloned(),
                    authorization
                        .as_ref()
                        .filter(|_| context.authorizer().is_some())
                        .map(|authorization| authorization.authorizer.clone()),
                );
                let Some(handler) = handler else {
                    return Status::unimplemented(format!("no method answers `{path}`"))
                        .into_http();
                };
                handler
                    .call(
                        (),
                        Call {
                            request,
                            context,
                            limit: *limit,
                            stopping: self.stopping.clone(),
                            limits: stream_limits.clone(),
                            resource: Some(resource.clone()),
                            path: path.to_string(),
                            contexts,
                        },
                    )
                    .await
            }
        }
    }
}

/// Authenticate, then authorize, as REST's two layers do in that order. `path` is the
/// declared method's path, `None` for a method the service does not declare.
async fn gate(
    request: &http::request::Parts,
    mut context: Context,
    authentication: Option<&Authentication>,
    authorization: Option<&Authorization>,
    resource: &Urn,
    path: Option<&str>,
) -> Result<Context, Status> {
    if let Some(authentication) = authentication {
        let extensions = &request.extensions;
        let connection = Connection {
            peer: extensions.get::<Peer>().map(|Peer(address)| address.ip()),
            certificate: extensions.get::<ClientCertificate>(),
            forwarded: extensions.get::<ForwardedClientCertificates>(),
        };
        let headers = &request.headers;
        let lifted = credentials::lift(
            |name| {
                headers
                    .get_all(name)
                    .iter()
                    .map(HeaderValue::as_bytes)
                    .collect()
            },
            connection,
        );
        // What is refused here is counted here; what the authenticator refuses, by the
        // authenticator, as REST does.
        match lifted {
            Ok(Some(credentials)) => {
                match authentication
                    .authenticator
                    .authenticate(&credentials)
                    .await
                {
                    Ok(principal) => {
                        tracing::debug!(scheme = %credentials, principal = %principal, "authenticated");
                        context = context.with_principal(principal);
                    }
                    Err(error) => return Err(authentication_status(&error)),
                }
            }
            Ok(None) if !authentication.required => {}
            Ok(None) => {
                framework::auth_failure(MISSING);
                return Err(Status::unauthenticated("credentials required"));
            }
            Err(refusal) => {
                framework::auth_failure(refusal.reason());
                return Err(Status::unauthenticated(refusal.to_string()));
            }
        }
    }
    if let Some(authorization) = authorization {
        let Some(principal) = context.principal().cloned() else {
            return Err(Status::unauthenticated("no authenticated principal"));
        };
        // Never the raw path: a method the service does not declare has nothing to
        // write a rule against, and is denied.
        let Some(path) = path else {
            return Err(Status::permission_denied(
                "the call names no method of the service",
            ));
        };
        let (service, _) = split(path);
        let request = access_request(resource, service, path);
        match authorization
            .authorizer
            .authorize(&principal, &request)
            .await
        {
            Ok(()) => context = context.with_authorizer(authorization.authorizer.clone()),
            Err(error) => return Err(Status::permission_denied(error.to_string())),
        }
    }
    Ok(context)
}

/// `("notes.v1.Notes", "Get")` of `/notes.v1.Notes/Get`; empty parts when it is not one.
fn split(path: &str) -> (&str, &str) {
    path.strip_prefix('/')
        .and_then(|rest| rest.split_once('/'))
        .unwrap_or(("", ""))
}

fn grpc_status(headers: &HeaderMap) -> Option<String> {
    headers
        .get("grpc-status")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// What is recorded once the call's response has been sent, or abandoned.
struct Observer {
    started: Instant,
    service: String,
    method: String,
    measured: bool,
    traced: bool,
    span: Span,
    done: bool,
}

impl Observer {
    fn finish(&mut self, status: &str) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        let elapsed = self.started.elapsed();
        if self.traced {
            self.span.record("rpc.grpc.status_code", status);
            tracing::debug!(
                parent: &self.span,
                latency_ms = elapsed.as_millis() as u64,
                status,
                "finished processing call"
            );
        }
        if self.measured && framework::enabled() {
            DURATION.record(
                elapsed.as_secs_f64(),
                &[
                    ("rpc.system", "grpc".to_string()),
                    ("rpc.service", std::mem::take(&mut self.service)),
                    ("rpc.method", std::mem::take(&mut self.method)),
                    ("rpc.grpc.status_code", status.to_string()),
                ],
            );
        }
    }
}

/// The response body, watched for the status its trailers carry.
struct Observed {
    inner: tonic::body::Body,
    /// From a trailers-only response's headers, or the trailers once they pass.
    status: Option<String>,
    observer: Observer,
}

impl HttpBody for Observed {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(trailers) = frame.trailers_ref()
                    && let Some(status) = grpc_status(trailers)
                {
                    this.status = Some(status);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(status))) => {
                this.observer.finish(&(status.code() as i32).to_string());
                Poll::Ready(Some(Err(status)))
            }
            Poll::Ready(None) => {
                let status = this.status.take().unwrap_or_else(|| "0".to_string());
                this.observer.finish(&status);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for Observed {
    fn drop(&mut self) {
        // Never read to the end: the client went away (CANCELLED), unless a
        // trailers-only response already said how the call ended.
        let status = self
            .status
            .take()
            .unwrap_or_else(|| (tonic::Code::Cancelled as i32).to_string());
        self.observer.finish(&status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split_into_service_and_method() {
        assert_eq!(split("/notes.v1.Notes/Get"), ("notes.v1.Notes", "Get"));
        assert_eq!(split("/nothing"), ("", ""));
        assert_eq!(split(""), ("", ""));
    }
}
