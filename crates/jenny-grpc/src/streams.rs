//! Event streams and live resources as server-streaming methods (ADR-022, decisions 9
//! and 11), with the `streams` feature: [`GrpcRoutes::events`](crate::GrpcRoutes::events)
//! serves a [`jenny_core::streams::EventStream`], and
//! [`GrpcRoutes::live`](crate::GrpcRoutes::live) a
//! [`jenny_core::streams::LiveResource`], from the same `EventFeed`, runtime and
//! `subscribe` check as their REST counterparts.
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::domain::Aggregate;
//! use jenny_core::memory::MemoryFeed;
//! use jenny_core::port::Version;
//! use jenny_core::port::outbound::Resource;
//! use jenny_core::proto::ProtoContract;
//! use jenny_core::streams::{EventStream, LiveResource};
//! use jenny_grpc::{GrpcAdapter, GrpcRoutes, streams};
//! # #[derive(serde::Serialize, serde::Deserialize)]
//! # struct Note { id: String }
//! # impl Aggregate for Note {
//! #     type Id = String;
//! #     const KIND: &'static str = "note";
//! #     fn id(&self) -> String { self.id.clone() }
//! # }
//!
//! let feed = Arc::new(MemoryFeed::new()); // in a service, `server.feed()?`
//! let notes = GrpcRoutes::service("notes.v1.Notes")
//!     .events(
//!         "WatchEvents",
//!         EventStream::of(["note.updated", "note.archived"])
//!             .for_resource("id", |id: String, _cx| async move {
//!                 // Usually the use case's read: authorized, and a missing note is NOT_FOUND.
//!                 Ok(Resource::new("Note", id).within(Resource::new("Scope", "acme")))
//!             })
//!             .feed(feed.clone()),
//!     )
//!     .live(
//!         "Watch",
//!         LiveResource::<Note>::of("id", |id, _cx| async move {
//!             Ok((Version::new(3), Resource::new("Note", id).within(Resource::new("Scope", "acme"))))
//!         })
//!         .feed(feed),
//!     );
//! let adapter = GrpcAdapter::new("my-notes")?
//!     // jenny's messages sit in the service's own package, beside its DTOs.
//!     .contract(streams::messages(ProtoContract::new("notes.v1")))
//!     .mount("notes", notes)?;
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! ### The messages
//!
//! A method's request and response are jenny's: [`Subscribe`] and [`StreamEvent`] for an
//! event stream, [`WatchRequest`] and [`Change`] for a live resource. They are
//! registered into the service's own [`ProtoContract`] with [`messages`], so its
//! committed `.proto` and reflection describe them in the service's package (ADR-021:
//! one package per contract). Their names (`Subscribe`, `StreamEvent`, `Event`, `Reset`,
//! `WatchRequest`, `Change`, `Patch`) are then taken in that package: a DTO of the
//! service's own with one of them makes registering panic. Event payloads stay JSON, as
//! `google.protobuf.Value` (ADR-021, Decisions 4 and 5).
//!
//! ### Opening
//!
//! The gate authorizes `/<service>/<method>` first, like any call (ADR-021). It runs
//! before the request message is decoded, so it cannot see what the stream asks for;
//! after decoding, in the method:
//!
//! 1. the target, from the request message: the loader's resource for
//!    [`for_resource`](jenny_core::streams::EventStream::for_resource)
//!    ([`Subscribe::resource`]; `NOT_FOUND` from the loader's `NotFound`), the scope
//!    for [`within_scope`](jenny_core::streams::EventStream::within_scope)
//!    ([`Subscribe::scope`]), or the adapter for
//!    [`unscoped`](jenny_core::streams::EventStream::unscoped). A missing or invalid
//!    field is `INVALID_ARGUMENT`. For a live resource, the read of
//!    [`WatchRequest::id`];
//! 2. [`authorize_subscription`] on it: `PERMISSION_DENIED` when refused, `UNAVAILABLE`
//!    with the retry pushback when the authorizer cannot decide now;
//! 3. the stream limits, shared with every other stream of the server:
//!    `RESOURCE_EXHAUSTED`;
//! 4. the feed, for the declared kinds only (a live resource's `<kind>.updated` about
//!    its resource); a live resource then reads again, for the version it starts from,
//!    as `Routes::changes` does.
//!
//! ### The stream
//!
//! An event stream sends a [`StreamEvent`] per event; a [`Subscribe`] with
//! `last_event_id` set gets a [`Reset`] first, and new events only: there is no replay.
//! A live resource sends a [`Change`] holding a [`Patch`] (the RFC 6902 operations
//! producing its version) or a [`Reset`] (the client re-reads), by the rules of
//! [`LiveVersions`]: a `Reset` first unless
//! [`WatchRequest::since`] is the current version, and whenever a patch is missing.
//!
//! Both end with `UNAVAILABLE` when the feed falls behind, the scope ancestry goes
//! stale or the feed ends, and when the server shuts down; with `UNAUTHENTICATED` at the credential's
//! expiry. Each is retried by reconnecting. There is no heartbeat: HTTP/2 keep-alive is
//! the transport's. A removed resource ends nothing, as over SSE.

use std::collections::BTreeMap;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use jenny_core::domain::{Aggregate, DomainError, ScopeId, Urn, Validate, ValidationErrors};
use jenny_core::port::outbound::Resource;
use jenny_core::port::{Context, ContextSeed, Feed, FeedFilter, FeedItem, Version};
use jenny_core::proto::{
    FieldDescriptor, FieldType, Label, MessageDescriptor, ProtoContract, ProtoMessage, Scalar,
    WellKnown,
};
use jenny_core::streams::{
    Dropped, EventStream, LiveResource, LiveUpdate, LiveVersions, Refusal, StreamMetrics,
    StreamRuntime, StreamSlot, StreamTarget, SubscriptionTarget, authorize_subscription,
};
use tonic::Status;

use crate::routes::{
    BoxStream, Call, GrpcResponse, Guards, Method, Once, PROTOCOL, UntilStopped, codec, limited,
};
use crate::status::domain_status;

/// Register jenny's stream messages into `contract`, the service's own: what a service
/// with [`GrpcRoutes::events`](crate::GrpcRoutes::events) or
/// [`live`](crate::GrpcRoutes::live) methods adds before mounting.
///
/// # Panics
///
/// When the contract holds a different type under one of their names, as
/// [`ProtoContract::message`] does.
pub fn messages(contract: ProtoContract) -> ProtoContract {
    contract
        .message::<Subscribe>()
        .message::<StreamEvent>()
        .message::<WatchRequest>()
        .message::<Change>()
}

/// What an event stream is asked for.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Subscribe {
    /// The resource's id, for a stream of one resource's events.
    #[prost(string, tag = "1")]
    pub resource: String,
    /// The scope's id, for a stream of the events within a scope and those below it.
    #[prost(string, tag = "2")]
    pub scope: String,
    /// The last event id the client saw, when it reconnects: a [`Reset`] comes first.
    #[prost(string, tag = "3")]
    pub last_event_id: String,
}

/// One message of an event stream.
#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamEvent {
    #[prost(oneof = "stream_event::Kind", tags = "1, 2")]
    pub kind: Option<stream_event::Kind>,
}

/// [`StreamEvent`]'s `oneof`.
pub mod stream_event {
    /// What a [`StreamEvent`](super::StreamEvent) holds.
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Event(super::Event),
        #[prost(message, tag = "2")]
        Reset(super::Reset),
    }
}

/// An event, as it was published.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Event {
    /// The envelope's id.
    #[prost(string, tag = "1")]
    pub id: String,
    /// Such as `note.updated`.
    #[prost(string, tag = "2")]
    pub name: String,
    /// The resource it is about, empty when none.
    #[prost(string, tag = "3")]
    pub resource: String,
    /// The scopes it is in.
    #[prost(string, repeated, tag = "4")]
    pub scopes: Vec<String>,
    #[prost(message, optional, tag = "5")]
    pub occurred_at: Option<prost_types::Timestamp>,
    /// The event's JSON payload.
    #[prost(message, optional, tag = "6")]
    pub payload: Option<prost_types::Value>,
}

/// The client's copy cannot be brought up to date: it re-reads.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Reset {
    /// For a live resource, the version to re-read at least; 0 on an event stream.
    #[prost(uint64, tag = "1")]
    pub version: u64,
}

/// What a live resource is asked for.
#[derive(Clone, PartialEq, prost::Message)]
pub struct WatchRequest {
    /// The resource's id.
    #[prost(string, tag = "1")]
    pub id: String,
    /// The version the client read, 0 for none: anything else than the current one gets
    /// a [`Reset`] first.
    #[prost(uint64, tag = "2")]
    pub since: u64,
}

/// One message of a live resource.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Change {
    #[prost(oneof = "change::Kind", tags = "1, 2")]
    pub kind: Option<change::Kind>,
}

/// [`Change`]'s `oneof`.
pub mod change {
    /// What a [`Change`](super::Change) holds.
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Patch(super::Patch),
        #[prost(message, tag = "2")]
        Reset(super::Reset),
    }
}

/// The RFC 6902 operations that turn the previous version into `version`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Patch {
    #[prost(uint64, tag = "1")]
    pub version: u64,
    /// Each a JSON object, `{ "op", "path", … }`, applied in order.
    #[prost(message, repeated, tag = "2")]
    pub operations: Vec<prost_types::Value>,
}

/// `value` as JSON: what a client of [`Event::payload`] or [`Patch::operations`] reads.
/// A number is a double, as in every `google.protobuf.Value`.
pub fn to_json(value: &prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind;
    match &value.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(flag)) => serde_json::Value::Bool(*flag),
        Some(Kind::NumberValue(number)) => serde_json::Number::from_f64(*number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(Kind::StringValue(text)) => serde_json::Value::String(text.clone()),
        Some(Kind::ListValue(list)) => {
            serde_json::Value::Array(list.values.iter().map(to_json).collect())
        }
        Some(Kind::StructValue(fields)) => serde_json::Value::Object(
            fields
                .fields
                .iter()
                .map(|(key, value)| (key.clone(), to_json(value)))
                .collect(),
        ),
    }
}

/// `value` as a `google.protobuf.Value`, as ADR-021 maps `serde_json::Value`.
pub fn from_json(value: &serde_json::Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match value {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(flag) => Kind::BoolValue(*flag),
        serde_json::Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(text) => Kind::StringValue(text.clone()),
        serde_json::Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items.iter().map(from_json).collect(),
        }),
        serde_json::Value::Object(fields) => Kind::StructValue(prost_types::Struct {
            fields: fields
                .iter()
                .map(|(key, value)| (key.clone(), from_json(value)))
                .collect::<BTreeMap<_, _>>(),
        }),
    };
    prost_types::Value { kind: Some(kind) }
}

// The descriptors the contract renders, written by hand as the derive would write them.

const fn field(
    name: &'static str,
    number: u32,
    label: Label,
    ty: FieldType,
    doc: &'static [&'static str],
) -> FieldDescriptor {
    FieldDescriptor {
        name,
        json_name: name,
        number,
        label,
        ty,
        doc,
    }
}

const STRING: FieldType = FieldType::Scalar(Scalar::String);
const UINT64: FieldType = FieldType::Scalar(Scalar::Uint64);

static SUBSCRIBE: MessageDescriptor = MessageDescriptor {
    name: "Subscribe",
    doc: &["What an event stream is asked for."],
    fields: &[
        field(
            "resource",
            1,
            Label::Singular,
            STRING,
            &["The resource's id, for a stream of one resource's events."],
        ),
        field(
            "scope",
            2,
            Label::Singular,
            STRING,
            &["The scope's id, for a stream of the events within a scope and those below it."],
        ),
        field(
            "last_event_id",
            3,
            Label::Singular,
            STRING,
            &["The last event id the client saw, when it reconnects: a Reset comes first."],
        ),
    ],
    oneof: None,
    reserved_numbers: &[],
    reserved_names: &[],
};

static STREAM_EVENT: MessageDescriptor = MessageDescriptor {
    name: "StreamEvent",
    doc: &["One message of an event stream."],
    fields: &[
        field(
            "event",
            1,
            Label::Singular,
            FieldType::Message(|| &EVENT),
            &[],
        ),
        field(
            "reset",
            2,
            Label::Singular,
            FieldType::Message(|| &RESET),
            &[],
        ),
    ],
    oneof: Some("kind"),
    reserved_numbers: &[],
    reserved_names: &[],
};

static EVENT: MessageDescriptor = MessageDescriptor {
    name: "Event",
    doc: &["An event, as it was published."],
    fields: &[
        field("id", 1, Label::Singular, STRING, &["The envelope's id."]),
        field(
            "name",
            2,
            Label::Singular,
            STRING,
            &["Such as `note.updated`."],
        ),
        field(
            "resource",
            3,
            Label::Singular,
            STRING,
            &["The resource it is about, empty when none."],
        ),
        field(
            "scopes",
            4,
            Label::Repeated,
            STRING,
            &["The scopes it is in."],
        ),
        field(
            "occurred_at",
            5,
            Label::Singular,
            FieldType::WellKnown(WellKnown::Timestamp),
            &[],
        ),
        field(
            "payload",
            6,
            Label::Singular,
            FieldType::WellKnown(WellKnown::Value),
            &["The event's JSON payload."],
        ),
    ],
    oneof: None,
    reserved_numbers: &[],
    reserved_names: &[],
};

static RESET: MessageDescriptor = MessageDescriptor {
    name: "Reset",
    doc: &["The client's copy cannot be brought up to date: it re-reads."],
    fields: &[field(
        "version",
        1,
        Label::Singular,
        UINT64,
        &["For a live resource, the version to re-read at least; 0 on an event stream."],
    )],
    oneof: None,
    reserved_numbers: &[],
    reserved_names: &[],
};

static WATCH_REQUEST: MessageDescriptor = MessageDescriptor {
    name: "WatchRequest",
    doc: &["What a live resource is asked for."],
    fields: &[
        field("id", 1, Label::Singular, STRING, &["The resource's id."]),
        field(
            "since",
            2,
            Label::Singular,
            UINT64,
            &[
                "The version the client read, 0 for none: anything else than the current one",
                "gets a Reset first.",
            ],
        ),
    ],
    oneof: None,
    reserved_numbers: &[],
    reserved_names: &[],
};

static CHANGE: MessageDescriptor = MessageDescriptor {
    name: "Change",
    doc: &["One message of a live resource."],
    fields: &[
        field(
            "patch",
            1,
            Label::Singular,
            FieldType::Message(|| &PATCH),
            &[],
        ),
        field(
            "reset",
            2,
            Label::Singular,
            FieldType::Message(|| &RESET),
            &[],
        ),
    ],
    oneof: Some("kind"),
    reserved_numbers: &[],
    reserved_names: &[],
};

static PATCH: MessageDescriptor = MessageDescriptor {
    name: "Patch",
    doc: &["The RFC 6902 operations that turn the previous version into `version`."],
    fields: &[
        field("version", 1, Label::Singular, UINT64, &[]),
        field(
            "operations",
            2,
            Label::Repeated,
            FieldType::WellKnown(WellKnown::Value),
            &["Each a JSON object, `{ \"op\", \"path\", … }`, applied in order."],
        ),
    ],
    oneof: None,
    reserved_numbers: &[],
    reserved_names: &[],
};

macro_rules! message {
    ($ty:ty, $descriptor:ident) => {
        impl ProtoMessage for $ty {
            fn descriptor() -> &'static MessageDescriptor {
                &$descriptor
            }

            fn __merge_field(
                &mut self,
                tag: u32,
                wire_type: prost::encoding::WireType,
                buf: &mut impl prost::bytes::Buf,
                ctx: prost::encoding::DecodeContext,
                _seen: &mut u64,
            ) -> Result<(), prost::DecodeError> {
                prost::Message::merge_field(self, tag, wire_type, buf, ctx)
            }

            fn __finish(&self, _seen: u64) -> Result<(), prost::DecodeError> {
                Ok(())
            }
        }

        /// Its fields are checked by the method, which knows which it needs.
        impl Validate for $ty {
            fn validate(&self) -> Result<(), ValidationErrors> {
                Ok(())
            }
        }
    };
}

message!(Subscribe, SUBSCRIBE);
message!(StreamEvent, STREAM_EVENT);
message!(Event, EVENT);
message!(Reset, RESET);
message!(WatchRequest, WATCH_REQUEST);
message!(Change, CHANGE);
message!(Patch, PATCH);

/// The steps between a stream's target and its feed: the `subscribe` check
/// (`PERMISSION_DENIED`, counted as refused; `UNAVAILABLE` when the authorizer cannot
/// decide now), then a slot within the limits
/// (`RESOURCE_EXHAUSTED`); the limits the adapter was given, else the process's default
/// runtime's, as REST's streams without a server's.
async fn hold(
    target: SubscriptionTarget,
    cx: &Context,
    limits: Option<&jenny_core::streams::StreamLimits>,
    metrics: &StreamMetrics,
) -> Result<StreamSlot, Status> {
    if let Err(e) = authorize_subscription(cx, target).await {
        // A refusal by the policies; a call without a principal is not one.
        if matches!(e, DomainError::Forbidden { .. }) {
            metrics.refused(Refusal::Forbidden);
        }
        return Err(domain_status(e));
    }
    let Some(principal) = cx.principal() else {
        return Err(Status::unauthenticated("no authenticated principal"));
    };
    let default;
    let limits = match limits {
        Some(limits) => limits,
        None => {
            default = StreamRuntime::shared_default();
            default.limits()
        }
    };
    limits.acquire(principal).map_err(|limit| {
        metrics.refused(Refusal::Limit);
        Status::resource_exhausted(limit.to_string())
    })
}

/// The feed's items as messages: `first`, then each item `convert` makes one of; ended
/// with `UNAVAILABLE` (retryable) when the feed falls behind or its scopes go stale.
fn follow<M: Send + 'static>(
    feed: Feed,
    first: Option<M>,
    metrics: StreamMetrics,
    convert: impl FnMut(FeedItem) -> Option<M> + Send + 'static,
) -> BoxStream<M> {
    let first = futures::stream::iter(first.map(Ok));
    let rest = futures::stream::unfold(
        (Some(feed), metrics, convert),
        |(feed, metrics, mut convert)| async move {
            let mut feed = feed?;
            loop {
                let Some(item) = feed.next().await else {
                    // The feed ended while the server runs (at shutdown the stop signal
                    // ends the stream first): retryable, as WebSocket's 1011 is.
                    let status = Status::unavailable("the feed ended; reconnect");
                    return Some((Err(status), (None, metrics, convert)));
                };
                if let Some(reason) = Dropped::of(&item) {
                    metrics.dropped(reason);
                    let status = Status::unavailable(match reason {
                        Dropped::ScopesStale => "the scopes went stale; reconnect",
                        _ => "the stream fell behind; reconnect",
                    });
                    return Some((Err(status), (None, metrics, convert)));
                }
                if let Some(message) = convert(item) {
                    return Some((Ok(message), (Some(feed), metrics, convert)));
                }
            }
        },
    );
    Box::pin(first.chain(rest))
}

/// What an event stream sends for an item, `None` for one it does not know.
fn event(item: FeedItem) -> Option<StreamEvent> {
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
    Some(StreamEvent {
        kind: Some(stream_event::Kind::Event(Event {
            id: id.to_string(),
            name,
            resource: resource.unwrap_or_default(),
            scopes: scopes.iter().map(ToString::to_string).collect(),
            occurred_at: Some(prost_types::Timestamp {
                seconds: occurred_at.timestamp(),
                nanos: occurred_at.timestamp_subsec_nanos() as i32,
            }),
            payload: Some(from_json(&payload)),
        })),
    })
}

fn reset(version: u64) -> Reset {
    Reset { version }
}

/// What a live resource sends for an update.
fn change(update: LiveUpdate, at: Version) -> Change {
    let kind = match update {
        LiveUpdate::Patch { version, changes } => match changes {
            serde_json::Value::Array(operations) => change::Kind::Patch(Patch {
                version: version.get(),
                operations: operations.iter().map(from_json).collect(),
            }),
            // Not RFC 6902 operations: nothing to apply, so the client re-reads.
            _ => change::Kind::Reset(reset(version.get())),
        },
        LiveUpdate::Reset { version } => change::Kind::Reset(reset(version.get())),
        // A kind of update this adapter does not know yet: the client re-reads.
        _ => change::Kind::Reset(reset(at.get())),
    };
    Change { kind: Some(kind) }
}

/// An [`EventStream`] as a method.
pub(crate) struct Events {
    pub(crate) stream: EventStream,
}

impl<S: Send + 'static> Method<S> for Events {
    fn call(&self, _state: S, call: Call) -> BoxFuture<'static, GrpcResponse> {
        let stream = self.stream.clone();
        Box::pin(async move {
            let Call {
                request,
                context,
                limit,
                stopping,
                limits,
                resource,
                path,
                seed,
            } = call;
            let once = Once::new(context);
            let service = tower::service_fn(move |request: tonic::Request<Subscribe>| {
                let taken = once.take();
                let stream = stream.clone();
                let stopping = stopping.clone();
                let limits = limits.clone();
                let resource = resource.clone();
                let seed = seed.clone();
                let metrics = StreamMetrics::new(PROTOCOL, path.clone());
                async move {
                    let cx = taken?;
                    let subscribe = request.into_inner();
                    let (target, filter) =
                        events_target(&stream, &subscribe, &seed, resource.as_ref()).await?;
                    let slot = hold(target, &cx, limits.as_ref(), &metrics).await?;
                    let feed = stream.subscribe(filter, &cx).await.map_err(domain_status)?;
                    let first = (!subscribe.last_event_id.is_empty()).then(|| StreamEvent {
                        kind: Some(stream_event::Kind::Reset(reset(0))),
                    });
                    let guards = Guards::open(&cx, metrics.clone(), Some(slot));
                    let messages = follow(feed, first, metrics, event);
                    Ok::<_, Status>(tonic::Response::new(
                        UntilStopped::new(messages, stopping).guarded(guards),
                    ))
                }
            });
            codec::<Subscribe, StreamEvent>(limit)
                .server_streaming(service, limited(request, limit))
                .await
        })
    }
}

/// What an event stream is about for this request, as Cedar is asked and the feed
/// filtered.
async fn events_target(
    stream: &EventStream,
    subscribe: &Subscribe,
    seed: &ContextSeed,
    mounted: Option<&Urn>,
) -> Result<(SubscriptionTarget, FeedFilter), Status> {
    match stream.target() {
        Some(StreamTarget::Resource { loader, .. }) => {
            let id = subscribe.resource.trim();
            if id.is_empty() {
                return Err(Status::invalid_argument(
                    "`resource` names the resource to stream",
                ));
            }
            let resource: Resource = loader(id.to_string(), seed.context())
                .await
                .map_err(domain_status)?;
            let filter = FeedFilter::Resource(resource.id().to_string());
            Ok((SubscriptionTarget::Resource(resource), filter))
        }
        Some(StreamTarget::Scope) => {
            if subscribe.scope.trim().is_empty() {
                return Err(Status::invalid_argument(
                    "`scope` names the scope to stream",
                ));
            }
            let scope = ScopeId::new(subscribe.scope.as_str()).map_err(domain_status)?;
            Ok((
                SubscriptionTarget::Scope(scope.clone()),
                FeedFilter::Scope(scope),
            ))
        }
        Some(StreamTarget::Unscoped) => {
            let adapter = mounted
                .and_then(|urn| Urn::root(urn.name()).ok())
                .ok_or_else(|| Status::internal("an unscoped stream outside an adapter"))?;
            Ok((
                SubscriptionTarget::Unscoped(adapter),
                FeedFilter::Unfiltered,
            ))
        }
        _ => Err(Status::internal("an event stream of an unknown kind")),
    }
}

/// A [`LiveResource`] as a method.
pub(crate) struct Live<A> {
    pub(crate) live: LiveResource<A>,
}

impl<S: Send + 'static, A: Aggregate + 'static> Method<S> for Live<A> {
    fn call(&self, _state: S, call: Call) -> BoxFuture<'static, GrpcResponse> {
        let live = self.live.clone();
        Box::pin(async move {
            let Call {
                request,
                context,
                limit,
                stopping,
                limits,
                path,
                seed,
                ..
            } = call;
            let once = Once::new(context);
            let service = tower::service_fn(move |request: tonic::Request<WatchRequest>| {
                let taken = once.take();
                let seed = seed.clone();
                let live = live.clone();
                let stopping = stopping.clone();
                let limits = limits.clone();
                let metrics = StreamMetrics::new(PROTOCOL, path.clone());
                async move {
                    let cx = taken?;
                    let WatchRequest { id, since } = request.into_inner();
                    let id = id.trim().to_string();
                    if id.is_empty() {
                        return Err(Status::invalid_argument("`id` names the resource to watch"));
                    }
                    let client = (since > 0).then(|| Version::new(since));
                    let (_, resource) = live
                        .read(&id, seed.context())
                        .await
                        .map_err(domain_status)?;
                    let slot = hold(
                        SubscriptionTarget::Resource(resource.clone()),
                        &cx,
                        limits.as_ref(),
                        &metrics,
                    )
                    .await?;
                    let feed = live
                        .subscribe(&resource, &cx)
                        .await
                        .map_err(domain_status)?;
                    // Subscribed: whatever changes from here on is in the feed, at or
                    // above this version.
                    let (current, _) = live
                        .read(&id, seed.context())
                        .await
                        .map_err(domain_status)?;
                    let (mut versions, first) = LiveVersions::start(client, current);
                    let first = first.map(|update| change(update, current));
                    let guards = Guards::open(&cx, metrics.clone(), Some(slot));
                    let messages = follow(feed, first, metrics, move |item| {
                        let update = versions.next(&item)?;
                        Some(change(update, versions.at()))
                    });
                    Ok::<_, Status>(tonic::Response::new(
                        UntilStopped::new(messages, stopping).guarded(guards),
                    ))
                }
            });
            codec::<WatchRequest, Change>(limit)
                .server_streaming(service, limited(request, limit))
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn json_survives_the_round_trip_through_a_value() {
        let payload = json!({
            "id": "n-1",
            "title": "groceries",
            "tags": ["a", "b"],
            "done": false,
            "version": 3.0,
            "nothing": null,
        });
        assert_eq!(to_json(&from_json(&payload)), payload);
    }

    #[test]
    fn a_patch_that_is_no_list_of_operations_resets() {
        let at = Version::new(4);
        let patch = LiveUpdate::Patch {
            version: at,
            changes: json!([{ "op": "replace", "path": "/title", "value": "x" }]),
        };
        assert!(matches!(
            change(patch, at).kind,
            Some(change::Kind::Patch(Patch { version: 4, ref operations })) if operations.len() == 1
        ));
        let odd = LiveUpdate::Patch {
            version: at,
            changes: json!({ "op": "replace" }),
        };
        assert_eq!(
            change(odd, at).kind,
            Some(change::Kind::Reset(Reset { version: 4 }))
        );
    }

    #[test]
    fn the_messages_render_in_the_services_package() {
        let proto = messages(ProtoContract::new("notes.v1")).render();
        for expected in [
            "package notes.v1;",
            "import \"google/protobuf/struct.proto\";",
            "import \"google/protobuf/timestamp.proto\";",
            "message StreamEvent {",
            "  oneof kind {",
            "message Patch {",
            "repeated google.protobuf.Value operations = 2",
        ] {
            assert!(proto.contains(expected), "{expected}\n{proto}");
        }
    }
}
