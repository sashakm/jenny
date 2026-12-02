//! Declaring a service's gRPC methods.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use futures::future::BoxFuture;
use futures::{Stream, StreamExt as _};
use jenny_core::domain::Validate;
use jenny_core::port::Context;
use jenny_core::proto::{MethodDescriptor, ProtoMessage, ServiceDescriptor};
use tokio::sync::watch;
use tonic::Status;
use tonic::server::Grpc;

use crate::codec::{DtoCodec, Limited};
use crate::status::{GrpcError, GrpcResult};

pub(crate) type GrpcRequest = http::Request<tonic::body::Body>;
pub(crate) type GrpcResponse = http::Response<tonic::body::Body>;
/// A service's methods by name, ready to call.
pub(crate) type Methods = Vec<(String, Arc<dyn Method<()>>)>;
/// A response stream, boxed.
pub(crate) type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// The state a [`GrpcRoutes`] service was given with
/// [`with_state`](GrpcRoutes::with_state), as each handler receives it: typically the
/// use cases. The counterpart of axum's `State` in REST handlers.
#[derive(Clone, Debug, Default)]
pub struct State<S>(pub S);

/// What one call hands its method: the request, the context the adapter built for it,
/// the message size limit and the shutdown signal.
pub(crate) struct Call {
    pub(crate) request: GrpcRequest,
    pub(crate) context: Context,
    pub(crate) limit: usize,
    pub(crate) stopping: watch::Receiver<bool>,
}

/// A method with its handler and codec, type-erased.
pub(crate) trait Method<S>: Send + Sync {
    fn call(&self, state: S, call: Call) -> BoxFuture<'static, GrpcResponse>;
}

/// The gRPC methods of one service, and what to call for each.
///
/// The gRPC counterpart of `jenny_rest::Routes`: a module under `adapter/inbound/grpc/`
/// exports a function returning one, and the composition root mounts it on a
/// [`GrpcAdapter`](crate::GrpcAdapter) under a resource name. Handlers are async
/// functions of the use cases as [`State`], the [`Context`] (request id, principal,
/// authorizer) and the request message, a `Dto`; they return a [`GrpcResult`] of the
/// response message, so `?` turns a `DomainError` into its status. There is no generated
/// code and no trait to implement: the service *is* this table (ADR-021).
///
/// ```
/// use jenny_core::domain::{DomainError, Validate, ValidationErrors};
/// use jenny_core::port::Context;
/// use jenny_grpc::{GrpcResult, GrpcRoutes, State};
/// # use jenny_core::proto::{MessageDescriptor, ProtoMessage};
/// # #[derive(Clone, PartialEq, prost::Message)] struct NoteId { #[prost(string, tag = "1")] id: String }
/// # #[derive(Clone, PartialEq, prost::Message)] struct Note { #[prost(string, tag = "1")] title: String }
/// # static ID: MessageDescriptor = MessageDescriptor { name: "NoteId", doc: &[], fields: &[], oneof: None, reserved_numbers: &[], reserved_names: &[] };
/// # static NOTE: MessageDescriptor = MessageDescriptor { name: "Note", doc: &[], fields: &[], oneof: None, reserved_numbers: &[], reserved_names: &[] };
/// # macro_rules! dto { ($t:ty, $d:ident) => {
/// #   impl ProtoMessage for $t {
/// #     fn descriptor() -> &'static MessageDescriptor { &$d }
/// #     fn __merge_field(&mut self, tag: u32, wt: prost::encoding::WireType, buf: &mut impl prost::bytes::Buf, ctx: prost::encoding::DecodeContext, _: &mut u64) -> Result<(), prost::DecodeError> { prost::Message::merge_field(self, tag, wt, buf, ctx) }
/// #     fn __finish(&self, _: u64) -> Result<(), prost::DecodeError> { Ok(()) }
/// #   }
/// #   impl Validate for $t { fn validate(&self) -> Result<(), ValidationErrors> { Ok(()) } }
/// # } }
/// # dto!(NoteId, ID); dto!(Note, NOTE);
/// # #[derive(Clone)] struct Notes;
/// # impl Notes { async fn fetch(&self, _: &str, _: &Context) -> Result<Note, DomainError> { Ok(Note::default()) } }
/// // With `#[derive(Dto)]` and its `protobuf` feature, the two messages are plain DTOs.
/// async fn get(State(notes): State<Notes>, cx: Context, request: NoteId) -> GrpcResult<Note> {
///     Ok(notes.fetch(&request.id, &cx).await?)
/// }
///
/// pub fn notes(notes: Notes) -> GrpcRoutes {
///     GrpcRoutes::service("notes.v1.Notes")
///         .unary("Get", get)
///         .with_state(notes)
/// }
/// ```
///
/// Each method registers its descriptor (name, request and response messages, whether
/// the response streams), so the rendered `.proto` contains the service once the
/// adapter adds it to the [`ProtoContract`](jenny_core::proto::ProtoContract). Request
/// messages are validated (`Validate`) before the handler runs; a failure is
/// `INVALID_ARGUMENT` with the issues. Client and bidirectional streaming are not
/// built.
pub struct GrpcRoutes<S = ()> {
    descriptor: ServiceDescriptor,
    methods: Vec<(String, Arc<dyn Method<S>>)>,
}

impl<S> GrpcRoutes<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// A service named `name`, in full: `notes.v1.Notes`. Its package must be the one
    /// of the contract the adapter is given.
    pub fn service(name: impl Into<String>) -> Self {
        Self {
            descriptor: ServiceDescriptor::new(name),
            methods: Vec::new(),
        }
    }

    /// A doc comment for the service in the `.proto`, one line per call.
    pub fn describe(mut self, line: impl Into<String>) -> Self {
        self.descriptor.doc.push(line.into());
        self
    }

    /// A method answering one response per request.
    pub fn unary<Req, Resp, F, Fut>(self, name: &str, handler: F) -> Self
    where
        Req: ProtoMessage + Validate + Send + 'static,
        Resp: ProtoMessage + Send + 'static,
        F: Fn(State<S>, Context, Req) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = GrpcResult<Resp>> + Send + 'static,
    {
        self.method::<Req, Resp>(
            name,
            false,
            Arc::new(Unary { handler }.typed::<Req, Resp>()),
        )
    }

    /// A method answering a stream of responses to one request. The stream ends when
    /// the handler's stream does, at its first error, or with `UNAVAILABLE` when the
    /// server shuts down.
    pub fn server_streaming<Req, Resp, F, Fut, St>(self, name: &str, handler: F) -> Self
    where
        Req: ProtoMessage + Validate + Send + 'static,
        Resp: ProtoMessage + Send + 'static,
        F: Fn(State<S>, Context, Req) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = GrpcResult<St>> + Send + 'static,
        St: Stream<Item = GrpcResult<Resp>> + Send + 'static,
    {
        self.method::<Req, Resp>(
            name,
            true,
            Arc::new(ServerStreaming { handler }.typed::<Req, Resp, St>()),
        )
    }

    fn method<Req: ProtoMessage, Resp: ProtoMessage>(
        mut self,
        name: &str,
        server_streaming: bool,
        method: Arc<dyn Method<S>>,
    ) -> Self {
        self.descriptor.methods.push(MethodDescriptor {
            name: name.to_string(),
            input: Req::descriptor(),
            output: Resp::descriptor(),
            client_streaming: false,
            server_streaming,
        });
        self.methods.push((name.to_string(), method));
        self
    }

    /// Hand every handler `state`. A service must have its state before it can be
    /// mounted, as a `Routes` group must.
    pub fn with_state(self, state: S) -> GrpcRoutes<()> {
        GrpcRoutes {
            descriptor: self.descriptor,
            methods: self
                .methods
                .into_iter()
                .map(|(name, method)| {
                    let bound: Arc<dyn Method<()>> = Arc::new(WithState {
                        state: state.clone(),
                        method,
                    });
                    (name, bound)
                })
                .collect(),
        }
    }

    /// The service as the contract and reflection see it.
    pub fn descriptor(&self) -> &ServiceDescriptor {
        &self.descriptor
    }
}

impl GrpcRoutes<()> {
    pub(crate) fn into_parts(self) -> (ServiceDescriptor, Methods) {
        (self.descriptor, self.methods)
    }
}

struct WithState<S> {
    state: S,
    method: Arc<dyn Method<S>>,
}

impl<S: Clone + Send + Sync> Method<()> for WithState<S> {
    fn call(&self, (): (), call: Call) -> BoxFuture<'static, GrpcResponse> {
        self.method.call(self.state.clone(), call)
    }
}

struct Unary<F> {
    handler: F,
}

impl<S, Req, Resp, F, Fut> Method<S> for UnaryOf<F, Req, Resp>
where
    S: Send + 'static,
    Req: ProtoMessage + Validate + Send + 'static,
    Resp: ProtoMessage + Send + 'static,
    F: Fn(State<S>, Context, Req) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = GrpcResult<Resp>> + Send + 'static,
{
    fn call(&self, state: S, call: Call) -> BoxFuture<'static, GrpcResponse> {
        let handler = self.handler.clone();
        Box::pin(async move {
            let Call {
                request,
                context,
                limit,
                ..
            } = call;
            let once = Once::new((state, context));
            let service = tower::service_fn(move |request: tonic::Request<Req>| {
                let taken = once.take();
                let handler = handler.clone();
                async move {
                    let (state, context) = taken?;
                    let message = checked(request.into_inner())?;
                    handler(State(state), context, message)
                        .await
                        .map(tonic::Response::new)
                        .map_err(GrpcError::into_status)
                }
            });
            codec::<Req, Resp>(limit)
                .unary(service, limited(request, limit))
                .await
        })
    }
}

struct ServerStreaming<F> {
    handler: F,
}

impl<S, Req, Resp, F, Fut, St> Method<S> for StreamingOf<F, Req, Resp, St>
where
    S: Send + 'static,
    Req: ProtoMessage + Validate + Send + 'static,
    Resp: ProtoMessage + Send + 'static,
    F: Fn(State<S>, Context, Req) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = GrpcResult<St>> + Send + 'static,
    St: Stream<Item = GrpcResult<Resp>> + Send + 'static,
{
    fn call(&self, state: S, call: Call) -> BoxFuture<'static, GrpcResponse> {
        let handler = self.handler.clone();
        Box::pin(async move {
            let Call {
                request,
                context,
                limit,
                stopping,
            } = call;
            let once = Once::new((state, context));
            let service = tower::service_fn(move |request: tonic::Request<Req>| {
                let taken = once.take();
                let handler = handler.clone();
                let stopping = stopping.clone();
                async move {
                    let (state, context) = taken?;
                    let message = checked(request.into_inner())?;
                    let stream = handler(State(state), context, message)
                        .await
                        .map_err(GrpcError::into_status)?;
                    let stream = stream.map(|item| item.map_err(GrpcError::into_status));
                    Ok::<_, Status>(tonic::Response::new(UntilStopped::new(
                        Box::pin(stream),
                        stopping,
                    )))
                }
            });
            codec::<Req, Resp>(limit)
                .server_streaming(service, limited(request, limit))
                .await
        })
    }
}

// The handler's request and response types, carried as phantom parameters so the
// `Method` impls are constrained. `Unary`/`ServerStreaming` are what the builder makes.
type UnaryOf<F, Req, Resp> = Typed<Unary<F>, (Req, Resp)>;
type StreamingOf<F, Req, Resp, St> = Typed<ServerStreaming<F>, (Req, Resp, St)>;

pub(crate) struct Typed<M, T> {
    method: M,
    _types: std::marker::PhantomData<fn() -> T>,
}

impl<M, T> std::ops::Deref for Typed<M, T> {
    type Target = M;

    fn deref(&self) -> &M {
        &self.method
    }
}

impl<F> Unary<F> {
    fn typed<Req, Resp>(self) -> UnaryOf<F, Req, Resp> {
        Typed {
            method: self,
            _types: std::marker::PhantomData,
        }
    }
}

impl<F> ServerStreaming<F> {
    fn typed<Req, Resp, St>(self) -> StreamingOf<F, Req, Resp, St> {
        Typed {
            method: self,
            _types: std::marker::PhantomData,
        }
    }
}

/// Decoded and validated, or `INVALID_ARGUMENT`.
fn checked<Req: Validate>(message: Req) -> Result<Req, Status> {
    message
        .validate()
        .map_err(|errors| GrpcError::from(errors).into_status())?;
    Ok(message)
}

fn codec<Req, Resp>(limit: usize) -> Grpc<DtoCodec<Resp, Req>>
where
    Req: prost::Message + Default + Send + 'static,
    Resp: prost::Message + Send + 'static,
{
    Grpc::new(DtoCodec::default())
        .max_decoding_message_size(limit)
        .max_encoding_message_size(usize::MAX)
}

pub(crate) fn limited(request: GrpcRequest, limit: usize) -> GrpcRequest {
    request.map(|body| tonic::body::Body::new(Limited::new(body, limit)))
}

/// A value a `tower::service_fn` hands out on its one call.
pub(crate) struct Once<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for Once<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Once<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    pub(crate) fn take(&self) -> Result<T, Status> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| Status::internal("the method was called twice"))
    }
}

/// A response stream that ends with `UNAVAILABLE` once the server shuts down, so a
/// stream that would never end does not hold the drain until its timeout.
pub(crate) struct UntilStopped<T> {
    inner: Option<BoxStream<T>>,
    stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl<T> UntilStopped<T> {
    pub(crate) fn new(
        inner: BoxStream<T>,
        mut stopping: watch::Receiver<bool>,
    ) -> Self {
        Self {
            inner: Some(inner),
            stopped: Box::pin(async move {
                // A dropped sender (no server) never stops a stream.
                if stopping.wait_for(|stopping| *stopping).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }),
        }
    }
}

impl<T> Stream for UntilStopped<T> {
    type Item = Result<T, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        if this.stopped.as_mut().poll(cx).is_ready() {
            this.inner = None;
            return Poll::Ready(Some(Err(Status::unavailable(
                "the server is shutting down",
            ))));
        }
        match inner.as_mut().poll_next(cx) {
            Poll::Ready(None) => {
                this.inner = None;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(status))) => {
                // The first error ends the stream, as gRPC's trailers can carry one.
                this.inner = None;
                Poll::Ready(Some(Err(status)))
            }
            other => other,
        }
    }
}
