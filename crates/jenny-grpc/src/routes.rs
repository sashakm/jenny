//! Declaring a service's gRPC methods.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use futures::future::BoxFuture;
use futures::{Stream, StreamExt as _};
use jenny_core::domain::{Urn, Validate};
use jenny_core::port::Context;
use jenny_core::proto::{MethodDescriptor, ProtoMessage, ServiceDescriptor};
use jenny_core::streams::{
    Dropped, OpenStream, Refusal, StreamLimits, StreamMetrics, StreamSlot, until_expiry,
};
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
/// the message size limit and the shutdown signal; for a service of the application,
/// also the stream limits it shares, the resource it is mounted under and the method's
/// path.
pub(crate) struct Call {
    pub(crate) request: GrpcRequest,
    pub(crate) context: Context,
    pub(crate) limit: usize,
    pub(crate) stopping: watch::Receiver<bool>,
    /// `None` for the framework's services, and for an adapter given none: its plain
    /// server streams are then unlimited.
    pub(crate) limits: Option<StreamLimits>,
    /// The resource the service is mounted under; `None` for the framework's.
    #[cfg_attr(not(feature = "streams"), allow(dead_code))]
    pub(crate) resource: Option<Urn>,
    /// `/<service>/<method>`, a declared method's: the metrics' route.
    pub(crate) path: String,
    /// Another context like `context`, for a read that takes one by value.
    #[cfg_attr(not(feature = "streams"), allow(dead_code))]
    pub(crate) contexts: Contexts,
}

/// Makes contexts like the one the gate built for a call: its request id, principal
/// (with the credential's expiry) and authorizer. `Context` is not `Clone`; a stream's
/// read takes one by value and is authorized again with it, as REST's does with a
/// context of the same request.
#[derive(Clone, Default)]
pub(crate) struct Contexts {
    request_id: uuid::Uuid,
    principal: Option<jenny_core::domain::Principal>,
    authorizer: Option<Arc<dyn jenny_core::port::outbound::Authorizer>>,
}

impl Contexts {
    pub(crate) fn new(
        request_id: uuid::Uuid,
        principal: Option<jenny_core::domain::Principal>,
        authorizer: Option<Arc<dyn jenny_core::port::outbound::Authorizer>>,
    ) -> Self {
        Self {
            request_id,
            principal,
            authorizer,
        }
    }

    #[cfg_attr(not(feature = "streams"), allow(dead_code))]
    pub(crate) fn context(&self) -> Context {
        let mut cx = Context::new().with_request_id(self.request_id);
        if let Some(principal) = &self.principal {
            cx = cx.with_principal(principal.clone());
        }
        if let Some(authorizer) = &self.authorizer {
            cx = cx.with_authorizer(authorizer.clone());
        }
        cx
    }
}

/// `jenny.stream.protocol`'s value for gRPC streams.
pub(crate) const PROTOCOL: &str = "grpc";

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
    /// Why a method was declared wrong (an event stream without a target, say):
    /// mounting fails with it.
    refused: Option<String>,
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
            refused: None,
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
    /// the handler's stream does, at its first error, with `UNAVAILABLE` when the
    /// server shuts down, and with `UNAUTHENTICATED` (`credential expired`) at the
    /// expiry of the credential it was opened with (ADR-022, decision 7).
    ///
    /// It counts against the stream limits the adapter shares with every other stream
    /// of the server ([`GrpcAdapter::stream_limits`](crate::GrpcAdapter::stream_limits),
    /// which `jenny-server` hands over from `server.streams`), holding a slot until it
    /// ends; past a limit the call is `RESOURCE_EXHAUSTED` before the handler runs. A
    /// call without a principal counts against the instance's limit only. Without
    /// limits, its streams are unlimited. Each is recorded in the stream metrics
    /// (`jenny.streams.*`, ADR-026) with `jenny.stream.protocol` = `grpc` and the
    /// method's path as `jenny.stream.route`; every message sent is an event there.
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

    pub(crate) fn method<Req: ProtoMessage, Resp: ProtoMessage>(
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

    /// An event stream as a server-streaming method `name`: request
    /// [`Subscribe`](crate::streams::Subscribe), responses
    /// [`StreamEvent`](crate::streams::StreamEvent), with the `streams` feature.
    ///
    /// The kinds, the target and the feed are the [`EventStream`](jenny_core::streams::EventStream)'s;
    /// the target is read from the request message, after the gate: `resource` for
    /// `for_resource` (the loader's id), `scope` for `within_scope`, neither for
    /// `unscoped`. Then the `subscribe` check, the limits and the feed, as
    /// [`streams`](crate::streams) describes. A stream declared wrong (no kinds, no
    /// target or two, no feed) makes [`GrpcAdapter::mount`](crate::GrpcAdapter::mount)
    /// fail. Register the messages with [`streams::messages`](crate::streams::messages).
    #[cfg(feature = "streams")]
    pub fn events(self, name: &str, stream: jenny_core::streams::EventStream) -> Self {
        let refused = stream.validate().err();
        let routes = self.method::<crate::streams::Subscribe, crate::streams::StreamEvent>(
            name,
            true,
            Arc::new(crate::streams::Events { stream }),
        );
        match refused {
            Some(why) => routes.refuse(name, why),
            None => routes,
        }
    }

    /// A live resource as a server-streaming method `name`: request
    /// [`WatchRequest`](crate::streams::WatchRequest), responses
    /// [`Change`](crate::streams::Change), with the `streams` feature.
    ///
    /// The resource is the request's `id`, read with the
    /// [`LiveResource`](jenny_core::streams::LiveResource)'s read (its parameter name is
    /// REST's and unused here); `since` is the version the client has. Then, as
    /// `jenny_rest`'s `Routes::changes`: the `subscribe` check, the limits, the feed,
    /// and the read again for the version the stream starts from. A live resource
    /// declared wrong makes [`GrpcAdapter::mount`](crate::GrpcAdapter::mount) fail.
    #[cfg(feature = "streams")]
    pub fn live<A>(self, name: &str, live: jenny_core::streams::LiveResource<A>) -> Self
    where
        A: jenny_core::domain::Aggregate + 'static,
    {
        let refused = live.validate().err();
        let routes = self.method::<crate::streams::WatchRequest, crate::streams::Change>(
            name,
            true,
            Arc::new(crate::streams::Live { live }),
        );
        match refused {
            Some(why) => routes.refuse(name, why),
            None => routes,
        }
    }

    /// Remember why `name` cannot be served, for [`GrpcAdapter::mount`](crate::GrpcAdapter::mount)
    /// to report; the first reason wins.
    #[cfg_attr(not(feature = "streams"), allow(dead_code))]
    pub(crate) fn refuse(mut self, name: &str, why: impl std::fmt::Display) -> Self {
        self.refused
            .get_or_insert_with(|| format!("the method `{name}` cannot be served: {why}"));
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
            refused: self.refused,
        }
    }

    /// The service as the contract and reflection see it.
    pub fn descriptor(&self) -> &ServiceDescriptor {
        &self.descriptor
    }
}

impl GrpcRoutes<()> {
    pub(crate) fn into_parts(self) -> (ServiceDescriptor, Methods, Option<String>) {
        (self.descriptor, self.methods, self.refused)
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
                limits,
                path,
                ..
            } = call;
            let once = Once::new((state, context));
            let service = tower::service_fn(move |request: tonic::Request<Req>| {
                let taken = once.take();
                let handler = handler.clone();
                let stopping = stopping.clone();
                let limits = limits.clone();
                let path = path.clone();
                async move {
                    let (state, context) = taken?;
                    let message = checked(request.into_inner())?;
                    let metrics = StreamMetrics::new(PROTOCOL, path);
                    // Before the handler: a refused stream never starts its work.
                    let slot = acquire(limits.as_ref(), &context, &metrics)?;
                    // Taken now: the handler consumes the context.
                    let expiry = until_expiry(&context);
                    // A handler that refuses (and so frees the slot) opened no stream.
                    let stream = handler(State(state), context, message)
                        .await
                        .map_err(GrpcError::into_status)?;
                    let guards = Guards::new(expiry, metrics, slot);
                    let stream = stream.map(|item| item.map_err(GrpcError::into_status));
                    Ok::<_, Status>(tonic::Response::new(
                        UntilStopped::new(Box::pin(stream), stopping).guarded(guards),
                    ))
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
pub(crate) fn checked<Req: Validate>(message: Req) -> Result<Req, Status> {
    message
        .validate()
        .map_err(|errors| GrpcError::from(errors).into_status())?;
    Ok(message)
}

pub(crate) fn codec<Req, Resp>(limit: usize) -> Grpc<DtoCodec<Resp, Req>>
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

/// A slot within `limits` for a stream `cx` opens, `None` without limits: per
/// principal, or against the instance's limit only for an anonymous call.
/// `RESOURCE_EXHAUSTED` past either, counted as refused.
pub(crate) fn acquire(
    limits: Option<&StreamLimits>,
    cx: &Context,
    metrics: &StreamMetrics,
) -> Result<Option<StreamSlot>, Status> {
    let Some(limits) = limits else {
        return Ok(None);
    };
    let slot = match cx.principal() {
        Some(principal) => limits.acquire(principal),
        None => limits.acquire_anonymous(),
    };
    match slot {
        Ok(slot) => Ok(Some(slot)),
        Err(limit) => {
            metrics.refused(Refusal::Limit);
            Err(Status::resource_exhausted(limit.to_string()))
        }
    }
}

type Pending = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What an open service stream holds until it ends: its credential's expiry, its slot
/// within the limits, and its count in the metrics.
pub(crate) struct Guards {
    expiry: Pending,
    metrics: StreamMetrics,
    _open: OpenStream,
    _slot: Option<StreamSlot>,
}

impl Guards {
    /// The stream `cx` opened is open from here on: counted, until its expiry.
    #[cfg_attr(not(feature = "streams"), allow(dead_code))]
    pub(crate) fn open(cx: &Context, metrics: StreamMetrics, slot: Option<StreamSlot>) -> Self {
        Self::new(until_expiry(cx), metrics, slot)
    }

    /// As [`open`](Self::open), with the credential's expiry taken earlier.
    pub(crate) fn new(
        expiry: impl Future<Output = ()> + Send + 'static,
        metrics: StreamMetrics,
        slot: Option<StreamSlot>,
    ) -> Self {
        Self {
            expiry: Box::pin(expiry),
            _open: metrics.opened(),
            metrics,
            _slot: slot,
        }
    }
}

/// A response stream that ends with `UNAVAILABLE` once the server shuts down, so a
/// stream that would never end does not hold the drain until its timeout.
///
/// A service's stream is also [`guarded`](Self::guarded): it ends with
/// `UNAUTHENTICATED` at its credential's expiry, and frees its slot and its count when it
/// ends. The framework's own streams (health's `Watch`, reflection) are not.
pub(crate) struct UntilStopped<T> {
    inner: Option<BoxStream<T>>,
    stopped: Pending,
    guards: Option<Guards>,
}

impl<T> UntilStopped<T> {
    pub(crate) fn new(inner: BoxStream<T>, mut stopping: watch::Receiver<bool>) -> Self {
        Self {
            inner: Some(inner),
            stopped: Box::pin(async move {
                // A dropped sender (no server) never stops a stream.
                if stopping.wait_for(|stopping| *stopping).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }),
            guards: None,
        }
    }

    /// End at the credential's expiry too, and hold `guards` until the end.
    pub(crate) fn guarded(mut self, guards: Guards) -> Self {
        self.guards = Some(guards);
        self
    }

    /// Nothing more is sent: the slot and the count are freed now, not when tonic drops
    /// the response body.
    fn end(&mut self) {
        self.inner = None;
        self.guards = None;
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
            this.end();
            return Poll::Ready(Some(Err(Status::unavailable(
                "the server is shutting down",
            ))));
        }
        if let Some(guards) = this.guards.as_mut()
            && guards.expiry.as_mut().poll(cx).is_ready()
        {
            guards.metrics.dropped(Dropped::Expired);
            this.end();
            // The client reconnects with a fresh credential.
            return Poll::Ready(Some(Err(Status::unauthenticated("credential expired"))));
        }
        match inner.as_mut().poll_next(cx) {
            Poll::Ready(None) => {
                this.end();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(status))) => {
                // The first error ends the stream, as gRPC's trailers can carry one.
                this.end();
                Poll::Ready(Some(Err(status)))
            }
            Poll::Ready(Some(Ok(message))) => {
                if let Some(guards) = &this.guards {
                    guards.metrics.event();
                }
                Poll::Ready(Some(Ok(message)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}
