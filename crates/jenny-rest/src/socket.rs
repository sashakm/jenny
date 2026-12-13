//! WebSocket routes (ADR-022), with the `websocket` feature:
//! [`Routes::socket`](crate::Routes::socket) serves a [`Socket`], whose handler receives
//! each client message, decoded, with the handshake's [`Context`], and which can stream
//! feed events to the client.
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::domain::DomainError;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::Context;
//! use jenny_core::port::outbound::Resource;
//! use jenny_core::streams::EventStream;
//! use jenny_rest::socket::{Socket, SocketSender};
//! use jenny_rest::{RestAdapter, Routes};
//!
//! #[derive(serde::Deserialize)]
//! struct Rename { title: String }
//!
//! # struct Notes; impl Notes { async fn rename(&self, _: &str, _: String, _: &Context) -> Result<(), DomainError> { Ok(()) } }
//! let notes = Arc::new(Notes);
//! let feed = Arc::new(MemoryFeed::new()); // in a service, `server.feed()?`
//! let routes: Routes = Routes::new("notes").socket(
//!     "/notes/{id}/socket",
//!     Socket::new()
//!         .events(
//!             EventStream::of(["note.updated"])
//!                 .for_resource("id", |id: String, _cx| async move {
//!                     Ok(Resource::new("Note", id).within(Resource::new("Scope", "acme")))
//!                 })
//!                 .feed(feed),
//!         )
//!         // The use case authorizes each message, with the handshake's context.
//!         .on_message(move |rename: Rename, cx: Arc<Context>, out: SocketSender| {
//!             let notes = notes.clone();
//!             async move {
//!                 notes.rename("n-1", rename.title, &cx).await?;
//!                 out.send(&serde_json::json!({ "renamed": true })).await
//!             }
//!         }),
//! );
//! let adapter = RestAdapter::new("my-notes")?.mount(routes)?;
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! ### The handshake
//!
//! A socket route is a `GET` on its template, so the adapter's layers apply to it like to
//! any route: authentication, then the gate (ADR-011). Then, in order, each step refusing
//! with problem JSON before the next:
//!
//! 1. the subprotocol: `Sec-WebSocket-Protocol: jenny.json` is accepted and echoed, a
//!    handshake naming none gets `jenny.json` without an echo, and one naming only others
//!    (the reserved `jenny.proto` included) is refused with `400`;
//! 2. with an [`EventStream`], its target and the `subscribe` check, exactly as an
//!    [events route](crate::events) has them (`404`, `400`, `403`, or `503` with
//!    `Retry-After` when the authorizer cannot decide now);
//! 3. an authenticated principal (`401`), and the
//!    [`StreamLimits`](jenny_core::streams::StreamLimits) (`429`), which count sockets
//!    and SSE streams together;
//! 4. the feed, for the kinds the stream declares.
//!
//! The handshake's [`Context`] (principal, request id, authorizer, credential expiry) is
//! kept for the whole connection, with the route's [`PathParams`] in it.
//!
//! ### Messages
//!
//! A message is a text frame holding JSON, decoded into the handler's `M`. The handler is
//! a driving adapter as thin as a REST handler: it never authorizes anything itself, and
//! the use case it calls does, with the handshake's `cx`, for each message. Messages are
//! handled one at a time, in order; the next frame is read once the handler returns.
//!
//! A handler failure is answered with a text frame `{ "error": <problem JSON> }` and the
//! connection stays open; so is a message that does not decode (`invalid`), or one sent
//! to a socket without a handler. A binary frame closes the connection with 1003. A frame
//! has no headers, so a problem a REST response would send with `Retry-After` (a `503`:
//! an authorizer or identity source that cannot answer now) adds it to the frame as
//! `"retry_after"`, in the same whole seconds (rounded up, at least 1):
//! `{ "error": <problem JSON>, "retry_after": 3 }`. The field is there exactly when the
//! problem has a `Retry-After`, and is the client's cue to send the message again after
//! that long.
//!
//! ### Events
//!
//! Each event is a text frame `{ "id", "event", "resource", "scopes", "occurred_at",
//! "data" }`. A handshake with `?last_event_id=<id>` (a browser cannot set headers on a
//! WebSocket) first gets `{ "event": "reset" }`, then new events only: there is no
//! replay, so the client re-reads.
//!
//! ### How it ends
//!
//! - 1001 (going away) when the listeners close at shutdown, after
//!   `server.shutdown_delay_seconds`: the drain does not wait for it;
//! - 1008 (policy violation) at the credential's expiry ([`until_expiry`]);
//! - 1011 (internal error) when the feed ends while the server is not stopping, which a
//!   working feed never does;
//! - 1013 (try again later) when the feed falls behind ([`FeedItem::Lagged`]) or the
//!   scope ancestry goes stale ([`FeedItem::ScopesStale`]);
//! - 1003 (unsupported data) on a binary frame.
//!
//! The server pings every `server.streams.heartbeat_seconds`, and drops a connection
//! that has sent nothing, not even a pong, for two intervals while it was being read.
//!
//! The limits, the heartbeat and the stop signal come from the
//! [`StreamRuntime`] `jenny-server` puts into every
//! request's extensions, as for SSE.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{FromRequestParts, RawPathParams, Request};
use axum::response::{IntoResponse, Response};
use futures::future::BoxFuture;
use futures::{FutureExt, SinkExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::Instrument;

use jenny_core::domain::{DomainError, DomainResult};
use jenny_core::port::{Context, Feed, FeedItem};
use jenny_core::streams::{
    Dropped, EventStream, OpenStream, StreamMetrics, StreamRuntime, StreamSlot, StreamTarget,
    until_expiry,
};

use crate::events::{admit, context, query, route, runtime};
use crate::problem::Problem;

/// `jenny.stream.protocol`'s value for these connections.
const PROTOCOL: &str = "websocket";

/// The subprotocol of JSON text frames, the only one built.
pub const SUBPROTOCOL: &str = "jenny.json";

/// The query parameter a resuming client names its last event id in.
pub const LAST_EVENT_ID: &str = "last_event_id";

/// How many frames a handler's [`SocketSender`] may queue before `send` waits.
const OUTGOING: usize = 64;

/// The most feed events written before one flush: the first, and those already waiting
/// behind it. Bounded, so a busy feed never keeps the client's frames unread for long.
const EVENT_BATCH: usize = 64;

/// The read buffer tungstenite keeps per connection, where axum's default is 128 KiB.
/// Before every read, also one that finds nothing to read, tungstenite 0.29 zero-fills
/// up to this many bytes past what it already holds. The loop polls the socket before
/// the feed, so the default meant a 128 KiB fill for every feed event (#240). A longer
/// message still arrives whole, through more reads.
const READ_BUFFER: usize = 4 * 1024;

/// What a socket route serves: an optional [`EventStream`] and an optional message
/// handler, at least one of the two. See the [module documentation](self).
#[derive(Default)]
pub struct Socket {
    stream: Option<EventStream>,
    handler: Option<MessageHandler>,
    handlers: usize,
}

impl Socket {
    pub fn new() -> Self {
        Self::default()
    }

    /// Send the events of `stream` to the client, after the `subscribe` check on its
    /// target at the handshake.
    pub fn events(mut self, stream: EventStream) -> Self {
        self.stream = Some(stream);
        self
    }

    /// Handle each client message, decoded from JSON into `M`, with a [`SocketHandler`]
    /// or a closure `Fn(M, Arc<Context>, SocketSender) -> impl Future<Output =
    /// Result<(), DomainError>>`. A socket takes one handler.
    pub fn on_message<M, K>(mut self, handler: impl IntoSocketHandler<M, K>) -> Self {
        self.handler = Some(handler.into_handler());
        self.handlers += 1;
        self
    }

    /// [`Invalid`](DomainError::Invalid) for a socket that cannot be served: neither a
    /// stream nor a handler, more than one handler, or a stream
    /// [`EventStream::validate`] refuses.
    pub fn validate(&self) -> DomainResult<()> {
        if self.stream.is_none() && self.handlers == 0 {
            return Err(DomainError::invalid(
                "a socket needs an event stream (events), a message handler (on_message) or both",
            ));
        }
        if self.handlers > 1 {
            return Err(DomainError::invalid("a socket takes one message handler"));
        }
        if let Some(stream) = &self.stream {
            stream.validate()?;
        }
        Ok(())
    }

    pub(crate) fn stream(&self) -> Option<&EventStream> {
        self.stream.as_ref()
    }
}

impl std::fmt::Debug for Socket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socket")
            .field("stream", &self.stream)
            .field("handler", &self.handler.is_some())
            .finish()
    }
}

/// Handles the messages of one socket, decoded into `M`, with the handshake's context.
/// Whatever `out` sends goes to the same client.
///
/// ```
/// use std::sync::Arc;
/// use async_trait::async_trait;
/// use jenny_core::domain::DomainError;
/// use jenny_core::port::Context;
/// use jenny_rest::socket::{SocketHandler, SocketSender};
///
/// # struct Notes; impl Notes { async fn rename(&self, _: &str, _: String, _: &Context) -> Result<(), DomainError> { Ok(()) } }
/// #[derive(serde::Deserialize)]
/// struct Rename { note: String, title: String }
///
/// struct Renames(Arc<Notes>);
///
/// #[async_trait]
/// impl SocketHandler<Rename> for Renames {
///     async fn handle(&self, m: Rename, cx: &Context, out: &SocketSender) -> Result<(), DomainError> {
///         self.0.rename(&m.note, m.title, cx).await?;
///         out.send(&serde_json::json!({ "renamed": m.note })).await
///     }
/// }
/// ```
#[async_trait]
pub trait SocketHandler<M>: Send + Sync + 'static {
    async fn handle(&self, message: M, cx: &Context, out: &SocketSender) -> DomainResult<()>;
}

/// What can handle a socket's messages: a [`SocketHandler`] (`K` = [`ByRef`]) or a
/// closure taking the handshake's context as an `Arc` and the sender by value (`K` =
/// [`ByValue`]), since stable Rust cannot prove a closure's future that borrows them
/// `Send`. `&cx` still reads as a `&Context` where a use case takes one. `K` is inferred.
pub trait IntoSocketHandler<M, K>: sealed::Sealed<M, K> + Send + Sync + 'static {
    fn into_handler(self) -> MessageHandler;
}

mod sealed {
    /// Only the two kinds of handler above: the erasure may change without a break.
    pub trait Sealed<M, K> {}
}

impl<M, H: SocketHandler<M>> sealed::Sealed<M, ByRef> for H {}

impl<M, F, Fut> sealed::Sealed<M, ByValue> for F
where
    F: Fn(M, Arc<Context>, SocketSender) -> Fut,
    Fut: Future<Output = DomainResult<()>>,
{
}

/// Marks a [`SocketHandler`] implementation for [`IntoSocketHandler`].
pub enum ByRef {}
/// Marks a closure for [`IntoSocketHandler`].
pub enum ByValue {}

/// A socket's message handler, its message type erased: see [`Socket::on_message`].
#[derive(Clone)]
pub struct MessageHandler(Arc<dyn Erased>);

impl std::fmt::Debug for MessageHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageHandler").finish_non_exhaustive()
    }
}

/// A message's handling, or why it never started: the text did not decode.
type Handling = Result<BoxFuture<'static, DomainResult<()>>, DomainError>;

trait Erased: Send + Sync + 'static {
    fn call(&self, text: &str, cx: Arc<Context>, out: SocketSender) -> Handling;
}

fn decode<M: DeserializeOwned>(text: &str) -> Result<M, DomainError> {
    serde_json::from_str(text)
        .map_err(|e| DomainError::invalid(format!("the message does not decode: {e}")))
}

struct Typed<M, H>(Arc<H>, PhantomData<fn(M)>);

impl<M, H> Erased for Typed<M, H>
where
    M: DeserializeOwned + Send + 'static,
    H: SocketHandler<M>,
{
    fn call(&self, text: &str, cx: Arc<Context>, out: SocketSender) -> Handling {
        let message = decode::<M>(text)?;
        let handler = self.0.clone();
        Ok(Box::pin(
            async move { handler.handle(message, &cx, &out).await },
        ))
    }
}

impl<M, H> IntoSocketHandler<M, ByRef> for H
where
    M: DeserializeOwned + Send + 'static,
    H: SocketHandler<M>,
{
    fn into_handler(self) -> MessageHandler {
        MessageHandler(Arc::new(Typed::<M, H>(Arc::new(self), PhantomData)))
    }
}

struct Closure<M, F>(Arc<F>, PhantomData<fn(M)>);

impl<M, F, Fut> Erased for Closure<M, F>
where
    M: DeserializeOwned + Send + 'static,
    F: Fn(M, Arc<Context>, SocketSender) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = DomainResult<()>> + Send + 'static,
{
    fn call(&self, text: &str, cx: Arc<Context>, out: SocketSender) -> Handling {
        let message = decode::<M>(text)?;
        Ok(Box::pin((self.0)(message, cx, out)))
    }
}

impl<M, F, Fut> IntoSocketHandler<M, ByValue> for F
where
    M: DeserializeOwned + Send + 'static,
    F: Fn(M, Arc<Context>, SocketSender) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = DomainResult<()>> + Send + 'static,
{
    fn into_handler(self) -> MessageHandler {
        MessageHandler(Arc::new(Closure::<M, F>(Arc::new(self), PhantomData)))
    }
}

/// Sends text frames to the client of one connection, from its handler (or a task the
/// handler started). Cloning shares the connection.
#[derive(Clone, Debug)]
pub struct SocketSender {
    frames: mpsc::Sender<String>,
}

impl SocketSender {
    /// Send `message` as a JSON text frame. Waits while the connection's queue is full;
    /// [`Internal`](DomainError::Internal) once the connection has closed.
    pub async fn send<T: Serialize + ?Sized>(&self, message: &T) -> DomainResult<()> {
        let text = serde_json::to_string(message)
            .map_err(|e| DomainError::internal(format!("a socket message does not encode: {e}")))?;
        self.frames
            .send(text)
            .await
            .map_err(|_| DomainError::internal("the socket's connection has closed"))
    }

    /// Whether the connection has closed, so nothing sent arrives any more.
    pub fn is_closed(&self) -> bool {
        self.frames.is_closed()
    }
}

/// The path parameters of a socket route's handshake (`{id}` in `/notes/{id}/socket`),
/// in the connection's [`Context`] for every message: `cx.get::<PathParams>()`.
///
/// ```
/// # use jenny_core::port::Context;
/// # use jenny_rest::socket::PathParams;
/// fn note(cx: &Context) -> Option<&str> {
///     cx.get::<PathParams>()?.get("id")
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathParams(Vec<(String, String)>);

impl PathParams {
    async fn of(parts: &mut http::request::Parts) -> Self {
        let params = RawPathParams::from_request_parts(parts, &()).await;
        Self(
            params
                .map(|params| {
                    params
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
        )
    }

    /// The value of the parameter `name`, percent-decoded.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every parameter, in the order of the template.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// What one socket route serves.
pub(crate) struct Served {
    socket: Socket,
    /// The template as declared, for the metrics when no `MatchedPath` is there.
    path: String,
}

impl Served {
    pub(crate) fn new(socket: Socket, path: String) -> Arc<Self> {
        Arc::new(Self { socket, path })
    }
}

/// The handler of every socket route: the handshake.
pub(crate) async fn serve(served: Arc<Served>, request: Request) -> Response {
    let (mut parts, _) = request.into_parts();
    let metrics = StreamMetrics::new(PROTOCOL, route(&parts, &served.path));
    let runtime = runtime(&parts);
    let mut cx = context(&mut parts).await;
    // The route's path parameters, for the handler: it sees a message and this context.
    cx.insert(PathParams::of(&mut parts).await);

    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => {
            return Problem::from_status(rejection.status())
                .with_detail(rejection.body_text())
                .into_response();
        }
    };
    let upgrade = match negotiate(upgrade.read_buffer_size(READ_BUFFER)) {
        Ok(upgrade) => upgrade,
        Err(refused) => return refused,
    };

    let stream = served.socket.stream();
    let (feed, slot) = match admit(stream, &mut parts, &cx, &runtime, &metrics).await {
        Ok(admitted) => admitted,
        Err(refused) => return refused,
    };
    let reset = feed.is_some() && query(&mut parts).await.contains_key(LAST_EVENT_ID);
    let open = metrics.opened();
    let connection = Connection {
        expiry: Box::pin(until_expiry(&cx)),
        stopped: Box::pin(runtime.stopped()),
        runtime: runtime.clone(),
        heartbeat: runtime.heartbeat(),
        handler: served.socket.handler.clone(),
        cx: Arc::new(cx),
        feed,
        reset,
        metrics,
        _open: open,
        _slot: slot,
    };
    // The connection outlives the request, so it carries the request's span along.
    let span = tracing::Span::current();
    upgrade
        .on_failed_upgrade(|e| tracing::debug!("a WebSocket upgrade failed: {e}"))
        .on_upgrade(move |socket| connection.run(socket).instrument(span))
}

/// Accept `jenny.json`, or no subprotocol at all; refuse a handshake naming only others.
#[allow(clippy::result_large_err)] // the refusal is the response itself
fn negotiate(upgrade: WebSocketUpgrade) -> Result<WebSocketUpgrade, Response> {
    let (named, json) = upgrade
        .requested_protocols()
        .fold((false, false), |(_, json), protocol| {
            (true, json || protocol.as_bytes() == SUBPROTOCOL.as_bytes())
        });
    if !named {
        return Ok(upgrade);
    }
    if json {
        return Ok(upgrade.protocols([SUBPROTOCOL]));
    }
    Err(Problem::invalid(format!(
        "`Sec-WebSocket-Protocol` names no subprotocol this socket speaks; it speaks \
         `{SUBPROTOCOL}`"
    ))
    .into_response())
}

type Pending = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One open connection, and everything that ends with it: the slot and the open count
/// are freed when it is dropped, whoever ends it.
struct Connection {
    /// The handshake's, for every message.
    cx: Arc<Context>,
    feed: Option<Feed>,
    reset: bool,
    handler: Option<MessageHandler>,
    heartbeat: Duration,
    expiry: Pending,
    stopped: Pending,
    /// Whether the server is stopping, when the feed ends.
    runtime: StreamRuntime,
    metrics: StreamMetrics,
    _open: OpenStream,
    _slot: StreamSlot,
}

/// What the connection does next.
enum Step {
    /// Send a text frame.
    Send(String),
    /// Send a feed event's text frame, with the events ready behind it, and flush once.
    Event(String),
    /// Send a ping, the heartbeat.
    Ping,
    /// A text frame from the client.
    Received(String),
    /// The handler returned.
    Handled(DomainResult<()>),
    /// Close with this code and reason, and end.
    Close(u16, &'static str),
    /// The client closed: complete the close handshake, and end.
    Left,
    /// End without a close frame: the connection broke or the client stopped answering.
    Gone,
    Nothing,
}

impl Connection {
    async fn run(mut self, mut socket: WebSocket) {
        let (frames, mut outgoing) = mpsc::channel::<String>(OUTGOING);
        let out = SocketSender { frames };
        let start = Instant::now();
        let mut ping = tokio::time::interval_at(start + self.heartbeat, self.heartbeat);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut heard = start;
        let mut handling: Option<BoxFuture<'static, DomainResult<()>>> = None;
        // What a batch of events ended on that was not an event (a close), next. It
        // goes before the `select!`, so a shutdown or an expiry at that very moment
        // closes with this close's code instead: the connection ends either way.
        let mut after_batch: Option<Step> = None;

        if self.reset {
            let reset = serde_json::json!({ "event": "reset" }).to_string();
            if send(self.heartbeat, &mut socket, Message::text(reset))
                .await
                .is_err()
            {
                return;
            }
        }
        loop {
            let step = if let Some(step) = after_batch.take() {
                step
            } else {
                tokio::select! {
                biased;
                () = &mut self.stopped => Step::Close(close_code::AWAY, "the server is shutting down"),
                () = &mut self.expiry => {
                    self.metrics.dropped(Dropped::Expired);
                    Step::Close(close_code::POLICY, "the credential expired")
                }
                // What the client sent comes first, so a busy feed never keeps its
                // pongs (and messages) unread.
                frame = socket.recv(), if handling.is_none() => {
                    heard = Instant::now();
                    match frame {
                        Some(Ok(Message::Text(text))) => Step::Received(text.to_string()),
                        Some(Ok(Message::Binary(_))) => Step::Close(
                            close_code::UNSUPPORTED,
                            "binary frames are not jenny.json",
                        ),
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => Step::Nothing,
                        Some(Ok(Message::Close(_))) => Step::Left,
                        Some(Err(_)) | None => Step::Gone,
                    }
                }
                Some(text) = outgoing.recv() => Step::Send(text),
                result = handled(&mut handling) => Step::Handled(result),
                item = next(&mut self.feed) => self.feed_item(item),
                _ = ping.tick() => {
                    // Liveness is judged only while frames are read: a handler at work
                    // holds the next frame back, pongs included.
                    if handling.is_none() && heard.elapsed() >= 2 * self.heartbeat {
                        Step::Gone
                    } else {
                        Step::Ping
                    }
                }
                }
            };
            match step {
                Step::Nothing => {}
                Step::Gone => return,
                Step::Left => {
                    // tungstenite queued the reply to the client's close; write it, so the
                    // close is a clean one.
                    let _ = tokio::time::timeout(2 * self.heartbeat, socket.flush()).await;
                    return;
                }
                Step::Ping => {
                    if send(
                        self.heartbeat,
                        &mut socket,
                        Message::Ping(Default::default()),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                }
                Step::Send(text) => {
                    if send(self.heartbeat, &mut socket, Message::text(text))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Step::Event(text) => match self.send_events(&mut socket, text).await {
                    Ok(then) => after_batch = then,
                    Err(()) => return,
                },
                Step::Close(code, reason) => {
                    let frame = CloseFrame {
                        code,
                        reason: reason.into(),
                    };
                    let _ = send(self.heartbeat, &mut socket, Message::Close(Some(frame))).await;
                    return;
                }
                Step::Received(text) => {
                    self.metrics.message();
                    let started = match &self.handler {
                        Some(handler) => handler.0.call(&text, self.cx.clone(), out.clone()),
                        None => Err(DomainError::invalid("this socket takes no messages")),
                    };
                    match started {
                        Ok(running) => handling = Some(running),
                        Err(e) => {
                            let frame = Message::text(self.error(e));
                            if send(self.heartbeat, &mut socket, frame).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Step::Handled(result) => {
                    handling = None;
                    // Nothing was read while it ran; the client is not to blame for that.
                    heard = Instant::now();
                    // What the handler sent before it returned goes out first.
                    while let Ok(text) = outgoing.try_recv() {
                        if send(self.heartbeat, &mut socket, Message::text(text))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if let Err(e) = result {
                        let frame = Message::text(self.error(e));
                        if send(self.heartbeat, &mut socket, frame).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn feed_item(&self, item: Option<FeedItem>) -> Step {
        let Some(item) = item else {
            // The feed ends at shutdown, once the listeners have closed: going away.
            // Ending while the server runs is a failure of its own (the hub or its
            // source gone), as RFC 6455 has 1011 for.
            return if self.runtime.is_stopped() {
                Step::Close(close_code::AWAY, "the server is shutting down")
            } else {
                Step::Close(close_code::ERROR, "the event feed ended unexpectedly")
            };
        };
        if let Some(reason) = Dropped::of(&item) {
            self.metrics.dropped(reason);
            return Step::Close(
                close_code::AGAIN,
                match reason {
                    Dropped::Lagged => "the stream fell behind",
                    _ => "the scopes went stale",
                },
            );
        }
        match event(item) {
            Some(text) => {
                self.metrics.event();
                Step::Event(text)
            }
            // An item of a kind this adapter does not know is skipped.
            None => Step::Nothing,
        }
    }

    /// Write `first` and the feed events already waiting behind it (at most
    /// [`EVENT_BATCH`]), then flush once: one write for what a burst made ready, where a
    /// flush per frame costs a write each. A slow client is given two heartbeats for the
    /// whole batch, the budget [`send`] gives one frame. An event is counted in the
    /// metrics when it is taken from the feed, so a batch that fails was counted whole.
    /// The item the batch stopped at when it is not an event (a close: the feed fell
    /// behind or ended) is returned, to come next, after the events before it.
    async fn send_events(
        &mut self,
        socket: &mut WebSocket,
        first: String,
    ) -> Result<Option<Step>, ()> {
        let heartbeat = self.heartbeat;
        let sending = async {
            socket.feed(Message::text(first)).await?;
            let mut then = None;
            for _ in 1..EVENT_BATCH {
                // Only what is ready now: the batch never waits for the feed.
                let Some(item) = next(&mut self.feed).now_or_never() else {
                    break;
                };
                match self.feed_item(item) {
                    Step::Event(text) => socket.feed(Message::text(text)).await?,
                    Step::Nothing => {}
                    other => {
                        then = Some(other);
                        break;
                    }
                }
            }
            socket.flush().await?;
            Ok::<_, axum::Error>(then)
        };
        match tokio::time::timeout(2 * heartbeat, sending).await {
            Ok(Ok(then)) => Ok(then),
            _ => Err(()),
        }
    }

    /// `{ "error": <problem JSON> }`, as a REST response would have the problem: the
    /// handshake's request id as its instance, a 5xx's detail withheld. A problem sent
    /// with `Retry-After` (a 503) adds `"retry_after"`, the same whole seconds, since a
    /// frame has no headers.
    fn error(&self, error: DomainError) -> String {
        let problem = Problem::from(error)
            .with_instance(self.cx.request_id())
            .withheld();
        error_frame(&problem)
    }
}

/// `{ "error": <problem JSON> }`, plus `"retry_after": <seconds>` exactly when the
/// problem has a `Retry-After`.
fn error_frame(problem: &Problem) -> String {
    let mut frame = serde_json::json!({ "error": problem });
    if let Some(retry_after) = problem.retry_after() {
        frame["retry_after"] = retry_after.as_secs().into();
    }
    frame.to_string()
}

/// Send one frame, giving up on a client that takes longer than two heartbeats to
/// accept it: a slow client is disconnected, never buffered without bound.
async fn send(heartbeat: Duration, socket: &mut WebSocket, message: Message) -> Result<(), ()> {
    match tokio::time::timeout(2 * heartbeat, socket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// The running handler's result; never, while none runs.
async fn handled(handling: &mut Option<BoxFuture<'static, DomainResult<()>>>) -> DomainResult<()> {
    match handling {
        Some(running) => running.as_mut().await,
        None => std::future::pending().await,
    }
}

/// The feed's next item; never, for a socket without an event stream.
async fn next(feed: &mut Option<Feed>) -> Option<FeedItem> {
    match feed {
        Some(feed) => feed.next().await,
        None => std::future::pending().await,
    }
}

fn event(item: FeedItem) -> Option<String> {
    let FeedItem::Event {
        id,
        name,
        resource,
        scopes,
        occurred_at,
        payload,
        ..
    } = item
    else {
        return None;
    };
    Some(
        serde_json::json!({
            "id": id,
            "event": name,
            "resource": resource,
            "scopes": scopes,
            "occurred_at": occurred_at,
            "data": payload,
        })
        .to_string(),
    )
}

/// Whether `socket`'s resource stream names a parameter `path` does not have.
pub(crate) fn missing_param<'a>(socket: &'a Socket, path: &str) -> Option<&'a str> {
    match socket.stream()?.target()? {
        StreamTarget::Resource { param, .. } if !path.contains(&format!("{{{param}}}")) => {
            Some(param)
        }
        _ => None,
    }
}
