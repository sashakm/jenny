//! Inbound dispatch: one received event in, a [`Context`] and a typed handler call out.
//!
//! Both sources a service consumes from use this core: the in-process bus
//! (`JennyServer::handle`) and JetStream ([`MessagingAdapter::on`](crate::MessagingAdapter::on)).
//! What differs between them is what they do with the [`Outcome`]: the bus retries an
//! `Unavailable` failure in place and logs any other, JetStream acks, naks or terminates
//! the message.
//!
//! ### The handler
//!
//! A handler is a driving adapter, as thin as a REST handler: it gets the message
//! decoded into the adapter's own DTO `M`, converts it into the domain command a REST DTO
//! would become, and calls the use case (ADR-001, ADR-006).
//!
//! ```
//! use std::sync::Arc;
//! use async_trait::async_trait;
//! use jenny_core::domain::DomainError;
//! use jenny_core::port::Context;
//! use jenny_messaging::inbound::Handler;
//!
//! # struct Notes; impl Notes { async fn archive(&self, _: u32, _: &Context) -> Result<(), DomainError> { Ok(()) } }
//! #[derive(serde::Deserialize)]
//! struct OrderCancelled { note: u32 }
//!
//! struct ArchiveOnCancel(Arc<Notes>);
//!
//! #[async_trait]
//! impl Handler<OrderCancelled> for ArchiveOnCancel {
//!     async fn handle(&self, event: OrderCancelled, cx: &Context) -> Result<(), DomainError> {
//!         self.0.archive(event.note, cx).await
//!     }
//! }
//! ```
//!
//! A closure works too. It gets the [`Context`] by value, because stable Rust cannot
//! prove that a closure's future borrowing it is `Send`:
//!
//! ```
//! # use std::sync::Arc;
//! # use jenny_core::domain::DomainError;
//! # use jenny_core::port::Context;
//! # struct Notes; impl Notes { async fn archive(&self, _: u32, _: &Context) -> Result<(), DomainError> { Ok(()) } }
//! # #[derive(serde::Deserialize)] struct OrderCancelled { note: u32 }
//! # fn wire(notes: Arc<Notes>) {
//! let handler = move |event: OrderCancelled, cx: Context| {
//!     let notes = notes.clone();
//!     async move { notes.archive(event.note, &cx).await }
//! };
//! # let _ = jenny_messaging::inbound::Dispatch::new(handler);
//! # }
//! ```
//!
//! ### The context
//!
//! - the request id is the event's `correlation-id` when that is a UUID, so what a
//!   handler raises is correlated with the request that started it all;
//! - the server's authorizer;
//! - an [`InboundEvent`] (id, name, occurred-at, attempt), for idempotency;
//! - an [`EventCaller`] from `caller-subject` / `caller-actor`, only when the transport is
//!   trusted;
//! - the principal, per [`PrincipalPolicy`]: the service itself by default.

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use jenny_core::domain::{DomainError, Principal};
use jenny_core::port::outbound::Authorizer;
use jenny_core::port::{
    CALLER_ACTOR, CALLER_SUBJECT, Context, EventCaller, InboundEvent, RestoredCaller,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::watch;

use crate::consumer::{DEFAULT_MAX_DELIVER, MIN_UNAVAILABLE_DELAY};
use crate::headers;

/// Handles one kind of inbound message, decoded into `M`.
#[async_trait]
pub trait Handler<M>: Send + Sync + 'static {
    async fn handle(&self, message: M, cx: &Context) -> Result<(), DomainError>;
}

/// Who an inbound handler runs as.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PrincipalPolicy {
    /// The service itself, `System[<service_name>/events]`. The event's caller is still
    /// in the context as an [`EventCaller`] when the transport is trusted.
    #[default]
    System,
    /// The event's caller, restored from `caller-subject` (and
    /// `act: { sub: caller-actor }`), marked [`RestoredCaller`], so the service's policies
    /// apply to whoever the event was raised for. It carries no roles or claims. A
    /// `User[<id>]` subject is restored as the user `<id>` ([`EventCaller::user`]), a
    /// `Certificate[<id>]` one as the machine certificate `<id>`
    /// ([`EventCaller::certificate`]), never as the user `<id>`.
    ///
    /// Falls back to the system principal when there is no `caller-subject`, or when it
    /// names a system principal (`System[<id>]`): the service itself is never restored
    /// from a header. Any other subject (an untagged id, an unknown tag, an empty id) is
    /// refused as `Forbidden` before the handler runs: its kind cannot be read, so it is
    /// neither guessed nor run as the service (ADR-023 Decisions 5). Needs a trusted
    /// transport.
    Envelope,
}

/// What became of one message.
#[derive(Debug)]
pub enum Outcome {
    /// The handler succeeded.
    Handled,
    /// The payload did not decode into the handler's type: retrying cannot help.
    Undecodable(String),
    /// The handler failed.
    Failed(DomainError),
}

impl Outcome {
    /// Whether a redelivery could succeed: a failure that depends on the moment
    /// (`Internal`, `Stale`, `Conflict`, `Unavailable`) rather than on the message;
    /// `Unprocessable`, like `Invalid`, is the message itself, and final.
    pub fn is_retryable(&self) -> bool {
        match self {
            Outcome::Handled | Outcome::Undecodable(_) => false,
            Outcome::Failed(error) => match error {
                DomainError::Internal { .. }
                | DomainError::Stale { .. }
                | DomainError::Conflict { .. }
                | DomainError::Unavailable { .. } => true,
                DomainError::NotFound
                | DomainError::Invalid { .. }
                | DomainError::Forbidden { .. }
                | DomainError::Unauthenticated { .. }
                | DomainError::Unprocessable { .. } => false,
            },
        }
    }

    /// Why it did not succeed, for logs and the `dead-letter-reason` header.
    pub fn reason(&self) -> Option<String> {
        match self {
            Outcome::Handled => None,
            Outcome::Undecodable(reason) => Some(format!("undecodable: {reason}")),
            Outcome::Failed(error) => Some(error.to_string()),
        }
    }
}

/// A handler, its message type erased: decodes a payload and calls it.
#[derive(Clone)]
pub struct Dispatch(Arc<dyn Erased>);

trait Erased: Send + Sync + 'static {
    fn call(&self, payload: &[u8], cx: Context) -> BoxFuture<'static, Outcome>;
}

impl std::fmt::Debug for Dispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dispatch").finish_non_exhaustive()
    }
}

impl Dispatch {
    /// Wrap a [`Handler`] or a closure `Fn(M, Context) -> impl Future<Output =
    /// Result<(), DomainError>>`.
    pub fn new<M, K>(handler: impl IntoHandler<M, K>) -> Self {
        handler.into_dispatch()
    }

    /// Decode `payload` as JSON and run the handler with `cx`.
    pub async fn call(&self, payload: &[u8], cx: Context) -> Outcome {
        self.0.call(payload, cx).await
    }
}

/// What can be a handler: a [`Handler`] (`K` = [`ByRef`]) or a closure taking the
/// context by value (`K` = [`ByValue`]). `K` is inferred.
pub trait IntoHandler<M, K>: Send + Sync + 'static {
    fn into_dispatch(self) -> Dispatch;
}

/// Marks a [`Handler`] implementation for [`IntoHandler`].
pub enum ByRef {}
/// Marks a closure for [`IntoHandler`].
pub enum ByValue {}

struct Typed<M, H>(Arc<H>, PhantomData<fn(M)>);

fn decode<M: DeserializeOwned>(payload: &[u8]) -> Result<M, Outcome> {
    serde_json::from_slice(payload).map_err(|e| Outcome::Undecodable(e.to_string()))
}

impl<M, H> Erased for Typed<M, H>
where
    M: DeserializeOwned + Send + 'static,
    H: Handler<M>,
{
    fn call(&self, payload: &[u8], cx: Context) -> BoxFuture<'static, Outcome> {
        let handler = self.0.clone();
        let message = decode::<M>(payload);
        Box::pin(async move {
            match message {
                Ok(message) => match handler.handle(message, &cx).await {
                    Ok(()) => Outcome::Handled,
                    Err(error) => Outcome::Failed(error),
                },
                Err(outcome) => outcome,
            }
        })
    }
}

impl<M, H> IntoHandler<M, ByRef> for H
where
    M: DeserializeOwned + Send + 'static,
    H: Handler<M>,
{
    fn into_dispatch(self) -> Dispatch {
        Dispatch(Arc::new(Typed::<M, H>(Arc::new(self), PhantomData)))
    }
}

struct Closure<M, F>(Arc<F>, PhantomData<fn(M)>);

impl<M, F, Fut> Erased for Closure<M, F>
where
    M: DeserializeOwned + Send + 'static,
    F: Fn(M, Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), DomainError>> + Send + 'static,
{
    fn call(&self, payload: &[u8], cx: Context) -> BoxFuture<'static, Outcome> {
        match decode::<M>(payload) {
            Ok(message) => {
                let running = (self.0)(message, cx);
                Box::pin(async move {
                    match running.await {
                        Ok(()) => Outcome::Handled,
                        Err(error) => Outcome::Failed(error),
                    }
                })
            }
            Err(outcome) => Box::pin(async move { outcome }),
        }
    }
}

impl<M, F, Fut> IntoHandler<M, ByValue> for F
where
    M: DeserializeOwned + Send + 'static,
    F: Fn(M, Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), DomainError>> + Send + 'static,
{
    fn into_dispatch(self) -> Dispatch {
        Dispatch(Arc::new(Closure::<M, F>(Arc::new(self), PhantomData)))
    }
}

/// One received event, whatever it came over.
#[derive(Clone, Debug, Default)]
pub struct Received {
    /// The message's headers: the reserved ones the bus writes and the envelope's own.
    pub headers: BTreeMap<String, String>,
    pub payload: Vec<u8>,
    /// Which delivery this is, from 1.
    pub attempt: u64,
    /// Where it arrived, for the event name when the message carries none.
    pub subject: String,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }
}

/// Turns a [`Received`] event into a [`Context`] and runs a [`Dispatch`] with it.
#[derive(Clone)]
pub struct Dispatcher {
    system: Principal,
    authorizer: Option<Arc<dyn Authorizer>>,
    policy: PrincipalPolicy,
    trusted: bool,
}

impl std::fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dispatcher")
            .field("system", &self.system)
            .field("authorizer", &self.authorizer.is_some())
            .field("policy", &self.policy)
            .field("trusted", &self.trusted)
            .finish()
    }
}

impl Dispatcher {
    /// Handlers run as `system`, usually `Principal::system(service, "events")`, over a
    /// transport whose caller headers are `trusted` or not.
    pub fn new(system: Principal, trusted: bool) -> Self {
        Self {
            system,
            authorizer: None,
            policy: PrincipalPolicy::System,
            trusted,
        }
    }

    pub fn with_authorizer(mut self, authorizer: Option<Arc<dyn Authorizer>>) -> Self {
        self.authorizer = authorizer;
        self
    }

    /// Fails for [`PrincipalPolicy::Envelope`] over an untrusted transport: anyone could
    /// have written the headers it would restore.
    pub fn with_policy(mut self, policy: PrincipalPolicy) -> anyhow::Result<Self> {
        if policy == PrincipalPolicy::Envelope && !self.trusted {
            anyhow::bail!(
                "`principal: envelope` restores the caller from the event's headers, which \
                 an unauthenticated NATS connection cannot trust"
            );
        }
        self.policy = policy;
        Ok(self)
    }

    pub fn policy(&self) -> PrincipalPolicy {
        self.policy
    }

    pub fn is_trusted(&self) -> bool {
        self.trusted
    }

    /// The context a handler of `received` runs with.
    ///
    /// Under [`PrincipalPolicy::Envelope`], `Forbidden` when the event's `caller-subject`
    /// is not `User[<id>]`, `Certificate[<id>]` or `System[<id>]`: a subject whose kind
    /// cannot be read is never restored as anyone, nor run as the service.
    pub fn context(&self, received: &Received) -> Result<Context, DomainError> {
        let request_id = received
            .header(headers::CORRELATION_ID)
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .unwrap_or_else(uuid::Uuid::new_v4);
        let event = InboundEvent {
            id: received
                .header(headers::EVENT_ID)
                .and_then(|id| uuid::Uuid::parse_str(id).ok()),
            name: received
                .header(headers::EVENT_NAME)
                .unwrap_or(&received.subject)
                .to_string(),
            occurred_at: received
                .header(headers::OCCURRED_AT)
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&chrono::Utc)),
            attempt: received.attempt.max(1),
        };
        let caller = self
            .trusted
            .then(|| received.header(CALLER_SUBJECT))
            .flatten()
            .map(|subject| EventCaller {
                subject: subject.to_string(),
                actor: received.header(CALLER_ACTOR).map(str::to_string),
            });

        let mut cx = Context::new().with_request_id(request_id).with(event);
        if let Some(authorizer) = &self.authorizer {
            cx = cx.with_authorizer(authorizer.clone());
        }
        let restored = match (&self.policy, &caller) {
            (PrincipalPolicy::Envelope, Some(caller)) => match restore(caller) {
                Restored::Caller(principal) => Some(*principal),
                Restored::Service => {
                    tracing::debug!(
                        subject = caller.subject,
                        "not restoring a system principal from an event header; running as the service"
                    );
                    None
                }
                Restored::Refused => {
                    let event = cx.get::<InboundEvent>();
                    tracing::warn!(
                        event.id = ?event.and_then(|e| e.id),
                        event.name = event.map(|e| e.name.as_str()).unwrap_or_default(),
                        "refusing an event whose caller-subject names no known principal kind"
                    );
                    tracing::debug!(subject = caller.subject, "refused caller-subject");
                    return Err(DomainError::forbidden(
                        "the event's caller-subject is not User[…], Certificate[…] or System[…]",
                    ));
                }
            },
            (PrincipalPolicy::Envelope, None) => {
                tracing::debug!(
                    event = %cx.get::<InboundEvent>().map(|e| e.name.as_str()).unwrap_or_default(),
                    "no caller-subject to restore; running as the service"
                );
                None
            }
            (PrincipalPolicy::System, _) => None,
        };
        cx = match restored {
            Some(principal) => cx.with_principal(principal).with(RestoredCaller),
            None => cx.with_principal(self.system.clone()),
        };
        if let Some(caller) = caller {
            cx = cx.with(caller);
        }
        Ok(cx)
    }

    /// Build the context for `received` and run `handler` with it; a context refused
    /// (see [`context`](Self::context)) fails without calling the handler.
    pub async fn dispatch(&self, handler: &Dispatch, received: &Received) -> Outcome {
        match self.context(received) {
            Ok(cx) => handler.call(&received.payload, cx).await,
            Err(error) => Outcome::Failed(error),
        }
    }
}

/// A typed handler on the in-process bus, for a topic pattern.
///
/// The bus's headers are written by this process, so they are always trusted and the
/// `envelope` policy is allowed.
///
/// An `Unavailable` failure (an authorizer that cannot decide while its stored scopes are
/// stale, an identity source that is down) says nothing about the event, so the handler
/// is called again with it after the error's `retry_after` (at least 1 s), up to
/// [`max_deliver`](Self::with_max_deliver) calls in all, the first included
/// (`messaging.inbound.max_deliver`, default 5). The wait and the retries run as a task
/// of the handler's [`BusRetries`], not in the broker's delivery: the delivery returns at
/// once, so neither the publisher nor other events wait for a retry. The [`InboundEvent`]'s
/// `attempt` counts the calls. The event is dropped, logged at `warn` and counted in
/// `jenny.events.dropped`, once the budget is spent (reason `retries_exhausted`), when
/// [`BusRetries`] already holds its maximum of pending retries (`retries_full`), or when
/// it was told to [give up](BusRetries::give_up) (`shutdown`).
///
/// Any other failure or an undecodable payload is logged with the event's id and name
/// and not retried, as before: the event is lost to that handler. A handler that must not
/// lose one consumes from JetStream, which redelivers.
#[derive(Debug)]
pub struct BusHandler {
    pattern: String,
    dispatch: Dispatch,
    dispatcher: Dispatcher,
    max_deliver: u32,
    retries: BusRetries,
}

impl BusHandler {
    /// `dispatcher` must have been made trusted (`Dispatcher::new(system, true)`).
    pub fn new(pattern: impl Into<String>, dispatch: Dispatch, dispatcher: Dispatcher) -> Self {
        Self {
            pattern: pattern.into(),
            dispatch,
            dispatcher,
            max_deliver: DEFAULT_MAX_DELIVER,
            retries: BusRetries::default(),
        }
    }

    /// How many times in all, the first call included, the handler is called with an
    /// event it keeps answering `Unavailable`, as JetStream's `max_deliver` counts
    /// deliveries. At least 1, which retries nothing.
    pub fn with_max_deliver(mut self, max_deliver: u32) -> Self {
        self.max_deliver = max_deliver.max(1);
        self
    }

    /// Run retries on `retries`, shared with the server's other bus handlers so that
    /// shutdown can give them up and wait for them. Without it the handler has a
    /// [`BusRetries`] of its own.
    pub fn with_retries(mut self, retries: BusRetries) -> Self {
        self.retries = retries;
        self
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

/// The retries the in-process bus's handlers have pending, at most a fixed number at a
/// time, and the switch that gives them up. Cheap to clone; clones share both.
///
/// A server shares one between its [`BusHandler`]s: at shutdown it waits for the pending
/// retries ([`finish`](Self::finish)) until its drain deadline, then
/// [gives them up](Self::give_up).
#[derive(Clone, Debug)]
pub struct BusRetries {
    slots: Arc<tokio::sync::Semaphore>,
    max_pending: u32,
    give_up: Arc<watch::Sender<bool>>,
}

/// Default for [`BusRetries::new`]: pending retries across the handlers sharing it.
pub const DEFAULT_MAX_PENDING_RETRIES: u32 = 1024;

impl Default for BusRetries {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PENDING_RETRIES)
    }
}

impl BusRetries {
    /// At most `max_pending` events waiting to be retried at once (at least 1); past
    /// that, an event that would be retried is dropped (`retries_full`).
    pub fn new(max_pending: u32) -> Self {
        let max_pending = max_pending.max(1);
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(max_pending as usize)),
            max_pending,
            give_up: Arc::new(watch::channel(false).0),
        }
    }

    /// Give up every pending retry, and every one that would start from now on: each
    /// event is dropped (`shutdown`) instead of waiting. A handler call in progress
    /// finishes first.
    pub fn give_up(&self) {
        self.give_up.send_replace(true);
    }

    /// How many events are waiting to be retried, or being retried, now.
    pub fn pending(&self) -> usize {
        self.max_pending as usize - self.slots.available_permits()
    }

    /// Wait until no retry is pending. Bounded only by the retries' budgets, unless
    /// [`give_up`](Self::give_up) is called.
    pub async fn finish(&self) {
        // Every slot free means no retry holds one.
        if let Ok(all) = self.slots.acquire_many(self.max_pending).await {
            drop(all);
        }
    }

    /// Wait `delay` before a retry; `false` when told to give up first.
    async fn wait(&self, delay: Duration) -> bool {
        let mut given_up = self.give_up.subscribe();
        tokio::select! {
            biased;
            _ = given_up.wait_for(|given_up| *given_up) => false,
            () = tokio::time::sleep(delay) => true,
        }
    }
}

/// What one bus delivery needs, owned, so a retry can run as a task of its own.
struct BusDelivery {
    pattern: String,
    dispatch: Dispatch,
    dispatcher: Dispatcher,
    max_deliver: u32,
    received: Received,
    event: String,
}

impl BusDelivery {
    /// Call the handler once, and log or count the outcome; the delay before the next
    /// call when it was `Unavailable` and the budget is not spent.
    async fn attempt(&self) -> Option<Duration> {
        let outcome = crate::metrics::delivery(
            crate::metrics::BUS,
            &self.event,
            &self.received.headers,
            self.dispatcher.dispatch(&self.dispatch, &self.received),
        )
        .await;
        let reason = outcome.reason()?;
        let retry_after = match &outcome {
            Outcome::Failed(error @ DomainError::Unavailable { .. }) => error.retry_after(),
            _ => None,
        };
        let Some(retry_after) = retry_after else {
            tracing::warn!(
                pattern = self.pattern,
                event_id = self.received.header(headers::EVENT_ID),
                event = self.event,
                "bus handler failed, not retried: {reason}"
            );
            return None;
        };
        if self.received.attempt >= u64::from(self.max_deliver) {
            self.drop_it(crate::metrics::RETRIES_EXHAUSTED, &reason);
            return None;
        }
        // At least a second, so a handler that says "now" cannot spin the event.
        let delay = retry_after.max(MIN_UNAVAILABLE_DELAY);
        tracing::info!(
            pattern = self.pattern,
            event_id = self.received.header(headers::EVENT_ID),
            event = self.event,
            attempt = self.received.attempt,
            ?delay,
            "bus handler unavailable, retrying: {reason}"
        );
        Some(delay)
    }

    /// Log and count an event given up on while its handler was unavailable.
    fn drop_it(&self, why: &'static str, reason: &str) {
        tracing::warn!(
            pattern = self.pattern,
            event_id = self.received.header(headers::EVENT_ID),
            event = self.event,
            attempts = self.received.attempt,
            why,
            "bus handler unavailable, event dropped: {reason}"
        );
        crate::metrics::dropped(crate::metrics::BUS, &self.event, why);
    }

    /// Wait out `delay` and call the handler again, until it no longer asks for a retry.
    async fn retry(mut self, retries: BusRetries, mut delay: Duration) {
        loop {
            if !retries.wait(delay).await {
                self.drop_it(crate::metrics::SHUTDOWN, "the bus is shutting down");
                return;
            }
            self.received.attempt += 1;
            match self.attempt().await {
                Some(next) => delay = next,
                None => return,
            }
        }
    }
}

#[async_trait]
impl topmesys::EventConsumer for BusHandler {
    type Topic = ();

    fn subscriptions(&self) -> topmesys::Subscriptions<()> {
        // No broker retries: topmesys hands a bus handler each event once, and
        // `handle_event` retries an `Unavailable` failure itself, outside the delivery.
        topmesys::Subscription::new(self.pattern.clone())
            .with_retry_policy(topmesys::RetryPolicy::none())
            .into()
    }

    async fn handle_event(
        &self,
        _: &(),
        delivery: &topmesys::Delivery,
    ) -> Result<(), topmesys::HandlerError> {
        let message = delivery.message();
        let received = Received {
            headers: message.headers().clone(),
            payload: message.content().to_vec(),
            attempt: u64::from(delivery.attempt()).max(1),
            subject: message.topic().text().to_string(),
        };
        // The bus carries only this process's events, so their names are its own.
        let event = received
            .header(headers::EVENT_NAME)
            .unwrap_or(&self.pattern)
            .to_string();
        let delivery = BusDelivery {
            pattern: self.pattern.clone(),
            dispatch: self.dispatch.clone(),
            dispatcher: self.dispatcher.clone(),
            max_deliver: self.max_deliver,
            received,
            event,
        };
        let Some(delay) = delivery.attempt().await else {
            return Ok(());
        };
        // The retry holds a slot of `BusRetries`, never the broker's delivery: a lasting
        // outage fills those slots and drops events rather than stalling the broker.
        let Ok(slot) = self.retries.slots.clone().try_acquire_owned() else {
            delivery.drop_it(
                crate::metrics::RETRIES_FULL,
                "too many bus events already wait for a retry",
            );
            return Ok(());
        };
        let retries = self.retries.clone();
        tokio::spawn(async move {
            delivery.retry(retries, delay).await;
            drop(slot);
        });
        Ok(())
    }
}

/// Who an `envelope` handler runs as, read from the subject's tag alone.
enum Restored {
    /// A thin user with the `User[<id>]` subject's id, or for a `Certificate[<id>]`
    /// subject the machine certificate `<id>`, never the user `<id>` (ADR-023); with `act` when
    /// someone acted for them.
    Caller(Box<Principal>),
    /// A `System[<id>]` subject: the service itself, never restored from a header.
    Service,
    /// Any other subject: no kind can be read from it.
    Refused,
}

fn restore(caller: &EventCaller) -> Restored {
    let (id, certificate) = match (caller.user(), caller.certificate(), caller.system()) {
        (Some(user), _, _) => (user, false),
        (_, Some(certificate), _) => (certificate, true),
        (_, _, Some(_)) => return Restored::Service,
        _ => return Restored::Refused,
    };
    let builder = Principal::builder(id);
    let builder = match &caller.actor {
        Some(actor) => builder.with_attribute("act", serde_json::json!({ "sub": actor })),
        None => builder,
    };
    Restored::Caller(Box::new(if certificate {
        builder.build_certificate()
    } else {
        builder.build()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::domain::{CredentialDescriptor, CredentialKind, PrincipalKind};
    use jenny_core::port::{Caller, Enrich, Events};
    use jenny_core::testing::RecordedEvents;
    use std::sync::Mutex;

    fn received(headers: &[(&str, &str)]) -> Received {
        Received {
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            payload: br#"{"id":7}"#.to_vec(),
            attempt: 2,
            subject: "SHOP.shop.order.created".into(),
        }
    }

    fn system() -> Principal {
        Principal::system("my-notes", "events")
    }

    #[test]
    fn the_request_id_is_the_correlation_id_when_it_is_a_uuid() {
        let id = uuid::Uuid::new_v4();
        let dispatcher = Dispatcher::new(system(), true);
        let cx = dispatcher
            .context(&received(&[(headers::CORRELATION_ID, &id.to_string())]))
            .unwrap();
        assert_eq!(cx.request_id(), id);

        let cx = dispatcher
            .context(&received(&[(headers::CORRELATION_ID, "not-a-uuid")]))
            .unwrap();
        assert_ne!(cx.request_id(), uuid::Uuid::nil());
        assert_ne!(cx.request_id().to_string(), "not-a-uuid");
    }

    #[test]
    fn the_inbound_event_describes_the_delivery() {
        let id = uuid::Uuid::new_v4();
        let cx = Dispatcher::new(system(), true)
            .context(&received(&[
                (headers::EVENT_ID, &id.to_string()),
                (headers::EVENT_NAME, "order.created"),
                (headers::OCCURRED_AT, "2026-11-28T10:00:00+00:00"),
            ]))
            .unwrap();
        let event = cx.get::<InboundEvent>().unwrap();
        assert_eq!(event.id, Some(id));
        assert_eq!(event.name, "order.created");
        assert_eq!(
            event.occurred_at.unwrap().to_rfc3339(),
            "2026-11-28T10:00:00+00:00"
        );
        assert_eq!(event.attempt, 2);

        let bare = Dispatcher::new(system(), true)
            .context(&received(&[]))
            .unwrap();
        assert_eq!(
            bare.get::<InboundEvent>().unwrap().name,
            "SHOP.shop.order.created"
        );
    }

    #[test]
    fn by_default_the_service_handles_it_and_the_caller_is_only_noted() {
        let cx = Dispatcher::new(system(), true)
            .context(&received(&[
                (CALLER_SUBJECT, "User[u-7]"),
                (CALLER_ACTOR, "bff"),
            ]))
            .unwrap();
        assert_eq!(cx.principal().unwrap().subject(), "System[my-notes/events]");
        assert!(cx.get::<RestoredCaller>().is_none());
        assert_eq!(
            cx.get::<EventCaller>(),
            Some(&EventCaller {
                subject: "User[u-7]".into(),
                actor: Some("bff".into())
            })
        );
    }

    #[test]
    fn untrusted_caller_headers_are_dropped() {
        let cx = Dispatcher::new(system(), false)
            .context(&received(&[(CALLER_SUBJECT, "User[u-7]")]))
            .unwrap();
        assert!(cx.get::<EventCaller>().is_none());
        assert!(cx.principal().unwrap().is_system());
    }

    #[test]
    fn envelope_needs_a_trusted_transport() {
        let err = Dispatcher::new(system(), false)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap_err();
        assert!(err.to_string().contains("unauthenticated"), "{err}");
        assert!(
            Dispatcher::new(system(), true)
                .with_policy(PrincipalPolicy::Envelope)
                .is_ok()
        );
    }

    #[test]
    fn envelope_restores_a_thin_user_and_marks_it() {
        let dispatcher = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        let cx = dispatcher
            .context(&received(&[
                (CALLER_SUBJECT, "User[u-7]"),
                (CALLER_ACTOR, "bff"),
            ]))
            .unwrap();
        let principal = cx.principal().unwrap();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert_eq!(principal.id(), "u-7");
        assert_eq!(
            principal.raw_attribute("act"),
            Some(&serde_json::json!({ "sub": "bff" }))
        );
        assert_eq!(principal.attributes().len(), 1, "nothing but act");
        assert!(principal.roles().is_empty());
        assert!(cx.get::<RestoredCaller>().is_some());

        let without_actor = dispatcher
            .context(&received(&[(CALLER_SUBJECT, "User[u-7]")]))
            .unwrap();
        assert!(without_actor.principal().unwrap().attributes().is_empty());
    }

    #[test]
    fn envelope_restores_a_certificate_caller_as_a_certificate_not_the_user_of_its_id() {
        let dispatcher = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        // What a certificate caller's event carries, written by `Caller`.
        let raised = Context::new().with_principal(
            Principal::builder("admin")
                .build_certificate()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
        );
        let mut written = jenny_core::port::Headers::new();
        Caller.enrich(&raised, &mut written);
        let subject = written.get(CALLER_SUBJECT).unwrap().to_string();
        assert_eq!(subject, "Certificate[admin]");

        let cx = dispatcher
            .context(&received(&[
                (CALLER_SUBJECT, &subject),
                (CALLER_ACTOR, "bff"),
            ]))
            .unwrap();
        let principal = cx.principal().unwrap();
        assert_eq!(principal.id(), "admin");
        assert!(principal.is_certificate());
        assert_eq!(principal.kind(), PrincipalKind::Certificate);
        assert_eq!(principal.credential(), None, "the kind alone says it");
        assert_eq!(principal.subject(), "Certificate[admin]");
        assert_eq!(
            principal.raw_attribute("act"),
            Some(&serde_json::json!({ "sub": "bff" }))
        );
        assert!(principal.roles().is_empty());
        assert!(cx.get::<RestoredCaller>().is_some());
        assert_eq!(
            cx.get::<EventCaller>().unwrap().certificate(),
            Some("admin")
        );

        // The user admin is restored as a user, and the two never meet.
        let user = dispatcher
            .context(&received(&[(CALLER_SUBJECT, "User[admin]")]))
            .unwrap();
        let user = user.principal().unwrap();
        assert!(!user.is_certificate());
        assert_eq!(user.subject(), "User[admin]");
        assert_eq!(
            jenny_core::domain::scope::Member::of(user),
            jenny_core::domain::scope::Member::user("admin")
        );
        assert_eq!(
            jenny_core::domain::scope::Member::of(principal),
            jenny_core::domain::scope::Member::certificate("admin")
        );
    }

    #[test]
    fn envelope_falls_back_to_the_service_without_a_subject_or_for_a_system_one() {
        let dispatcher = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        for headers in [
            vec![],
            vec![(CALLER_SUBJECT, "")],
            vec![(CALLER_SUBJECT, "System[other/tasks]")],
        ] {
            let cx = dispatcher.context(&received(&headers)).unwrap();
            assert!(cx.principal().unwrap().is_system(), "{headers:?}");
            assert_eq!(cx.principal().unwrap().id(), "my-notes/events");
            assert!(cx.get::<RestoredCaller>().is_none());
        }
    }

    /// What `Caller` writes for `principal`'s events, then what `envelope` restores.
    fn round_trip(principal: Principal) -> (String, Principal) {
        let mut written = jenny_core::port::Headers::new();
        Caller.enrich(&Context::new().with_principal(principal), &mut written);
        let subject = written.get(CALLER_SUBJECT).unwrap().to_string();
        let cx = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap()
            .context(&received(&[(CALLER_SUBJECT, &subject)]))
            .unwrap();
        assert!(cx.get::<RestoredCaller>().is_some(), "{subject}");
        (subject, cx.principal().unwrap().clone())
    }

    #[test]
    fn a_user_whose_id_names_a_system_principal_is_restored_as_that_user_not_the_service() {
        let (subject, restored) = round_trip(Principal::builder("System[my-notes/tasks]").build());
        assert_eq!(subject, "User[System[my-notes/tasks]]");
        assert!(!restored.is_system());
        assert_eq!(restored.kind(), PrincipalKind::User);
        assert_eq!(restored.id(), "System[my-notes/tasks]");

        // An unclosed one too.
        let (_, restored) = round_trip(Principal::builder("System[my-notes").build());
        assert!(!restored.is_system());
        assert_eq!(restored.id(), "System[my-notes");
    }

    #[test]
    fn a_user_whose_id_names_a_certificate_is_restored_as_that_user_not_the_certificate() {
        let (subject, restored) = round_trip(Principal::builder("Certificate[ops]").build());
        assert_eq!(subject, "User[Certificate[ops]]");
        assert!(!restored.is_certificate());
        assert_eq!(restored.id(), "Certificate[ops]");
        assert_eq!(
            jenny_core::domain::scope::Member::of(&restored),
            jenny_core::domain::scope::Member::user("Certificate[ops]")
        );

        // A user whose id is itself tagged as a user keeps its whole id.
        let (subject, restored) = round_trip(Principal::builder("User[x]").build());
        assert_eq!(subject, "User[User[x]]");
        assert_eq!(restored.id(), "User[x]");

        // And a certificate whose id looks tagged is still that certificate.
        let (subject, restored) = round_trip(
            Principal::builder("User[x]")
                .build_certificate()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
        );
        assert_eq!(subject, "Certificate[User[x]]");
        assert!(restored.is_certificate());
        assert_eq!(restored.id(), "User[x]");
    }

    #[test]
    fn a_user_who_authenticated_with_a_certificate_is_restored_as_that_user() {
        // A listed CA's certificate is a user's credential (ADR-023 Decisions 6).
        let (subject, restored) = round_trip(
            Principal::builder("ada")
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
        );
        assert_eq!(subject, "User[ada]");
        assert_eq!(restored.kind(), PrincipalKind::User);
        assert_eq!(
            jenny_core::domain::scope::Member::of(&restored),
            jenny_core::domain::scope::Member::user("ada")
        );
    }

    #[tokio::test]
    async fn envelope_refuses_a_subject_without_a_known_kind_before_the_handler_runs() {
        let dispatcher = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let handler = Dispatch::new(move |_: serde_json::Value, _: Context| {
            *counted.lock().unwrap() += 1;
            async { Ok(()) }
        });
        for subject in [
            "u-7",
            "Foo[x]",
            "User[]",
            "User[u-7",
            "Certificate[]",
            "System[]",
            "System[my-notes",
            "user[u-7]",
        ] {
            let mut event = received(&[(CALLER_SUBJECT, subject)]);
            event.payload = b"{}".to_vec();
            assert!(
                matches!(
                    dispatcher.context(&event),
                    Err(DomainError::Forbidden { .. })
                ),
                "{subject}"
            );
            let outcome = dispatcher.dispatch(&handler, &event).await;
            assert!(
                matches!(outcome, Outcome::Failed(DomainError::Forbidden { .. })),
                "{subject}: {outcome:?}"
            );
            assert!(!outcome.is_retryable());
        }
        assert_eq!(*calls.lock().unwrap(), 0, "the handler never ran");

        // Under the `system` policy the subject is only noted, whatever it is.
        let cx = Dispatcher::new(system(), true)
            .context(&received(&[(CALLER_SUBJECT, "Foo[x]")]))
            .unwrap();
        assert!(cx.principal().unwrap().is_system());
        assert_eq!(cx.get::<EventCaller>().unwrap().subject, "Foo[x]");
    }

    #[test]
    fn retryable_failures_are_the_ones_of_the_moment() {
        for retryable in [
            DomainError::internal("db down"),
            DomainError::stale("moved on"),
            DomainError::conflict("raced"),
            DomainError::unavailable("scopes stale", std::time::Duration::from_secs(10)),
        ] {
            assert!(Outcome::Failed(retryable).is_retryable());
        }
        for permanent in [
            DomainError::not_found(),
            DomainError::invalid("bad"),
            DomainError::forbidden("no"),
            DomainError::unauthenticated("who"),
            DomainError::unprocessable("refused by a rule"),
        ] {
            assert!(!Outcome::Failed(permanent).is_retryable());
        }
        assert!(!Outcome::Undecodable("x".into()).is_retryable());
        assert!(!Outcome::Handled.is_retryable());
    }

    #[derive(Deserialize)]
    struct Order {
        id: u32,
    }

    struct Recording(Mutex<Vec<(u32, String)>>);

    #[async_trait]
    impl Handler<Order> for Arc<Recording> {
        async fn handle(&self, order: Order, cx: &Context) -> Result<(), DomainError> {
            self.0
                .lock()
                .unwrap()
                .push((order.id, cx.principal().unwrap().subject()));
            if order.id == 0 {
                return Err(DomainError::invalid("zero"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_handler_gets_the_decoded_message_and_the_context() {
        let recording = Arc::new(Recording(Mutex::default()));
        let dispatch = Dispatch::new::<Order, _>(recording.clone());
        let dispatcher = Dispatcher::new(system(), true);

        assert!(matches!(
            dispatcher.dispatch(&dispatch, &received(&[])).await,
            Outcome::Handled
        ));
        assert_eq!(
            recording.0.lock().unwrap().as_slice(),
            [(7, "System[my-notes/events]".to_string())]
        );

        let mut zero = received(&[]);
        zero.payload = br#"{"id":0}"#.to_vec();
        assert!(matches!(
            dispatcher.dispatch(&dispatch, &zero).await,
            Outcome::Failed(DomainError::Invalid { .. })
        ));

        let mut garbage = received(&[]);
        garbage.payload = b"not json".to_vec();
        assert!(matches!(
            dispatcher.dispatch(&dispatch, &garbage).await,
            Outcome::Undecodable(_)
        ));
    }

    #[tokio::test]
    async fn a_closure_is_a_handler() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let dispatch = Dispatch::new(move |order: Order, cx: Context| {
            let record = record.clone();
            async move {
                record.lock().unwrap().push((order.id, cx.request_id()));
                Ok(())
            }
        });
        let id = uuid::Uuid::new_v4();
        let outcome = Dispatcher::new(system(), true)
            .dispatch(
                &dispatch,
                &received(&[(headers::CORRELATION_ID, &id.to_string())]),
            )
            .await;
        assert!(matches!(outcome, Outcome::Handled));
        assert_eq!(seen.lock().unwrap().as_slice(), [(7, id)]);
    }

    #[derive(serde::Serialize)]
    struct Shipped;

    impl jenny_core::domain::DomainEvent for Shipped {
        fn name(&self) -> &str {
            "order.shipped"
        }
    }

    /// Raises `order.shipped` with the context it was handed.
    fn raising(events: Events) -> Dispatch {
        Dispatch::new(move |_: Order, cx: Context| {
            let events = events.clone();
            async move {
                events.publish(&Shipped, &cx).await;
                Ok(())
            }
        })
    }

    #[tokio::test]
    async fn what_a_handler_raises_is_correlated_and_names_its_principal() {
        let recorded = Arc::new(RecordedEvents::default());
        let dispatch = raising(Events::new(recorded.clone()).enriched_with(Caller));
        let id = uuid::Uuid::new_v4();
        Dispatcher::new(system(), true)
            .dispatch(
                &dispatch,
                &received(&[
                    (headers::CORRELATION_ID, &id.to_string()),
                    (CALLER_SUBJECT, "User[u-7]"),
                ]),
            )
            .await;
        let raised = &recorded.envelopes()[0];
        assert_eq!(raised.correlation_id(), Some(id));
        assert_eq!(raised.headers()[CALLER_SUBJECT], "System[my-notes/events]");
    }

    #[tokio::test]
    async fn a_delegated_chain_keeps_its_subject_and_actor_across_services() {
        // Service A: user u-7, acting through a token exchanged by service-a.
        let recorded_a = Arc::new(RecordedEvents::default());
        let events_a = Events::new(recorded_a.clone()).enriched_with(Caller);
        let cx_a = Context::new().with_principal(
            Principal::builder("u-7")
                .with_attribute("act", serde_json::json!({ "sub": "service-a" }))
                .build(),
        );
        events_a.publish(&Shipped, &cx_a).await;
        let first = &recorded_a.envelopes()[0];
        assert_eq!(first.headers()[CALLER_SUBJECT], "User[u-7]");
        assert_eq!(first.headers()[CALLER_ACTOR], "service-a");

        // Service B, in `envelope` mode, raises another event from it.
        let recorded_b = Arc::new(RecordedEvents::default());
        let dispatch = raising(Events::new(recorded_b.clone()).enriched_with(Caller));
        let dispatcher = Dispatcher::new(Principal::system("service-b", "events"), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        let mut message = received(&[]);
        message.headers = first.headers().clone();
        assert!(matches!(
            dispatcher.dispatch(&dispatch, &message).await,
            Outcome::Handled
        ));
        let second = &recorded_b.envelopes()[0];
        assert_eq!(second.headers()[CALLER_SUBJECT], "User[u-7]");
        assert_eq!(second.headers()[CALLER_ACTOR], "service-a");
    }

    /// Answers each call from a script (the last answer repeating) and records the
    /// attempt it was called with.
    fn scripted(answers: Vec<Option<DomainError>>) -> (Dispatch, Arc<Mutex<Vec<u64>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let answers = Arc::new(answers);
        let dispatch = Dispatch::new(move |_: Order, cx: Context| {
            let seen = seen.clone();
            let answers = answers.clone();
            async move {
                let attempt = cx.get::<InboundEvent>().unwrap().attempt;
                let call = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(attempt);
                    seen.len()
                };
                let answer = answers.get(call - 1).or(answers.last()).unwrap();
                match answer {
                    None => Ok(()),
                    Some(DomainError::Unavailable {
                        detail,
                        retry_after,
                    }) => Err(DomainError::unavailable(detail.clone(), *retry_after)),
                    Some(DomainError::Forbidden { detail }) => {
                        Err(DomainError::forbidden(detail.clone()))
                    }
                    Some(other) => panic!("not scripted: {other:?}"),
                }
            }
        });
        (dispatch, calls)
    }

    fn unavailable(seconds: u64) -> Option<DomainError> {
        Some(DomainError::unavailable(
            "scopes stale",
            Duration::from_secs(seconds),
        ))
    }

    /// The recording is installed first: a drop counted before it exists is lost, and
    /// [`dropped`] would see nothing however the tests are ordered or filtered.
    fn bus_handler(dispatch: Dispatch, retries: &BusRetries) -> BusHandler {
        jenny_core::testing::metrics::recording();
        BusHandler::new("shop.order.*", dispatch, Dispatcher::new(system(), true))
            .with_retries(retries.clone())
    }

    fn delivery(event: &str) -> topmesys::Delivery {
        let message = topmesys::EventMessage::new("shop.order.created", br#"{"id":7}"#.to_vec())
            .unwrap()
            .with_header(headers::EVENT_NAME, event)
            .with_header(headers::EVENT_ID, uuid::Uuid::new_v4().to_string());
        let pattern = topmesys::EventTopic::new("shop.order.*")
            .as_subscription()
            .unwrap();
        topmesys::Delivery::new(message, pattern)
    }

    /// Handle one event; return once its delivery returned, and how long that took.
    async fn deliver(handler: &BusHandler, event: &str) -> Duration {
        use topmesys::EventConsumer as _;
        let started = tokio::time::Instant::now();
        handler.handle_event(&(), &delivery(event)).await.unwrap();
        started.elapsed()
    }

    fn dropped(event: &str) -> Vec<String> {
        jenny_core::testing::metrics::recording()
            .points("jenny.events.dropped")
            .into_iter()
            .filter(|p| p.attribute("jenny.event.name") == Some(event))
            .map(|p| {
                assert_eq!(
                    p.keys(),
                    ["jenny.event.name", "jenny.events.source", "reason"]
                );
                assert_eq!(p.attribute("jenny.events.source"), Some("bus"));
                p.attribute("reason").unwrap().to_string()
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn the_bus_retries_an_unavailable_handler_after_its_retry_after() {
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![unavailable(2), unavailable(2), None]);
        // The delivery returns at once: the retry waits outside it.
        assert_eq!(
            deliver(&bus_handler(dispatch, &retries), "bus.retried").await,
            Duration::ZERO
        );
        assert_eq!(retries.pending(), 1);
        let started = tokio::time::Instant::now();
        retries.finish().await;
        // Handled once, on the third call, each retry after the error's `retry_after`.
        assert_eq!(calls.lock().unwrap().as_slice(), [1, 2, 3]);
        assert_eq!(started.elapsed(), Duration::from_secs(4));
        assert_eq!(retries.pending(), 0);
        assert!(dropped("bus.retried").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_waits_at_least_a_second() {
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![unavailable(0), None]);
        deliver(&bus_handler(dispatch, &retries), "bus.at-least-a-second").await;
        let started = tokio::time::Instant::now();
        retries.finish().await;
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(started.elapsed(), MIN_UNAVAILABLE_DELAY);
    }

    #[tokio::test(start_paused = true)]
    async fn the_bus_drops_an_event_still_unavailable_after_max_deliver_and_counts_it() {
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![unavailable(1)]);
        deliver(&bus_handler(dispatch, &retries), "bus.exhausted").await;
        retries.finish().await;
        assert_eq!(calls.lock().unwrap().as_slice(), [1, 2, 3, 4, 5]);
        assert_eq!(dropped("bus.exhausted"), ["retries_exhausted"]);

        let (dispatch, calls) = scripted(vec![unavailable(1)]);
        let handler = bus_handler(dispatch, &retries).with_max_deliver(2);
        deliver(&handler, "bus.exhausted-sooner").await;
        retries.finish().await;
        assert_eq!(calls.lock().unwrap().as_slice(), [1, 2]);
        assert_eq!(dropped("bus.exhausted-sooner"), ["retries_exhausted"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_forbidden_event_is_still_not_retried_nor_counted_as_dropped() {
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![Some(DomainError::forbidden("no")), None]);
        deliver(&bus_handler(dispatch, &retries), "bus.forbidden").await;
        assert_eq!(retries.pending(), 0);
        retries.finish().await;
        assert_eq!(calls.lock().unwrap().as_slice(), [1]);
        assert!(dropped("bus.forbidden").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn on_the_bus_a_refused_subject_is_neither_handled_retried_nor_counted_as_dropped() {
        use topmesys::EventConsumer as _;
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![None]);
        let envelope = Dispatcher::new(system(), true)
            .with_policy(PrincipalPolicy::Envelope)
            .unwrap();
        jenny_core::testing::metrics::recording();
        let handler =
            BusHandler::new("shop.order.*", dispatch, envelope).with_retries(retries.clone());
        for subject in ["u-7", "Foo[x]", "User[]", "User[u-7"] {
            let pattern = topmesys::EventTopic::new("shop.order.*")
                .as_subscription()
                .unwrap();
            let message =
                topmesys::EventMessage::new("shop.order.created", br#"{"id":7}"#.to_vec())
                    .unwrap()
                    .with_header(headers::EVENT_NAME, "bus.refused")
                    .with_header(CALLER_SUBJECT, subject);
            handler
                .handle_event(&(), &topmesys::Delivery::new(message, pattern))
                .await
                .unwrap();
            assert_eq!(retries.pending(), 0, "{subject}");
        }
        retries.finish().await;
        assert!(calls.lock().unwrap().is_empty(), "the handler never ran");
        assert!(dropped("bus.refused").is_empty());
    }

    /// A lasting outage must not hold the broker's deliveries: past the pending
    /// retries' maximum, an event is dropped at once rather than queued.
    #[tokio::test(start_paused = true)]
    async fn past_the_pending_maximum_an_unavailable_event_is_dropped_not_held() {
        let retries = BusRetries::new(2);
        let (dispatch, calls) = scripted(vec![unavailable(60)]);
        let handler = bus_handler(dispatch, &retries);
        for _ in 0..3 {
            assert_eq!(deliver(&handler, "bus.full").await, Duration::ZERO);
        }
        assert_eq!(retries.pending(), 2);
        assert_eq!(calls.lock().unwrap().len(), 3);
        assert_eq!(dropped("bus.full"), ["retries_full"]);
        retries.give_up();
        retries.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn giving_up_drops_the_pending_retries_and_any_new_one_at_once() {
        let retries = BusRetries::default();
        let (dispatch, calls) = scripted(vec![unavailable(60)]);
        let handler = bus_handler(dispatch, &retries);
        deliver(&handler, "bus.shutdown").await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let started = tokio::time::Instant::now();
        retries.give_up();
        retries.finish().await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(calls.lock().unwrap().as_slice(), [1]);
        assert_eq!(dropped("bus.shutdown"), ["shutdown"]);

        // Once given up, a new failure is not waited on at all.
        deliver(&handler, "bus.shutdown-after").await;
        retries.finish().await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(calls.lock().unwrap().as_slice(), [1, 1]);
        assert_eq!(dropped("bus.shutdown-after"), ["shutdown"]);
    }
}
