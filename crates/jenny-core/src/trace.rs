//! W3C trace context across process boundaries: the propagation hook (ADR-026).
//!
//! A trace that starts at a caller should go on through the request, the commit, the
//! outbox relay and every consumer of the events it raised. The context travels in two
//! headers, [`TRACEPARENT`] and [`TRACESTATE`]: on an HTTP request, and on an event
//! envelope, where the [`TraceContext`] enricher writes them.
//!
//! What a trace context *is* belongs to the telemetry backend, so this crate names no
//! OpenTelemetry type. It holds a process-wide [`TracePropagation`] hook instead, and
//! the adapters go through the functions here:
//!
//! - [`inject`] writes a span's context into headers, the enricher's half;
//! - [`continue_from`] makes a span the child of the context some headers carry, what
//!   the REST request span, the relay's `publish` span and a consumer's delivery span do;
//! - [`link`] relates two spans of different traces.
//!
//! `jenny-server` installs an OpenTelemetry-backed hook with `telemetry-otlp`. Without
//! one every function here returns at once: no header is read, written or allocated.
//!
//! The context is restored from headers rather than by holding a span open, because a
//! row in the outbox may be relayed minutes later, by another replica.
//!
//! [`TraceContext`]: crate::port::TraceContext
//! [`TRACEPARENT`]: crate::port::TRACEPARENT
//! [`TRACESTATE`]: crate::port::TRACESTATE

use std::any::Any;
use std::sync::OnceLock;

use tracing::Span;

use crate::port::headers::{Headers, TRACEPARENT, TRACESTATE};

/// Moves a span's context in and out of headers, for whichever tracing backend is
/// installed.
///
/// A process-wide hook, like the `tracing` subscriber and the
/// [`MetricsRecorder`](crate::metrics::MetricsRecorder): the code that propagates a
/// trace should not have to be handed the backend. Install one with
/// [`install_trace_propagation`].
pub trait TracePropagation: Send + Sync + 'static {
    /// Write `span`'s context into `headers`; nothing when it has none, such as a span
    /// a filter disabled.
    fn inject(&self, span: &Span, headers: &mut Headers);

    /// The context `headers` carry, or `None` when they carry none or a malformed one.
    fn extract(&self, headers: &Headers) -> Option<RemoteParent>;

    /// Make `parent` the parent of `span`. Only effective before the span is first
    /// entered.
    fn set_parent(&self, span: &Span, parent: RemoteParent);

    /// Record on `span` a link to `to`, a span of another trace.
    fn link(&self, span: &Span, to: &Span);
}

/// A span context from another process, as the installed [`TracePropagation`] decoded
/// it. Opaque to everything but that hook.
pub struct RemoteParent(Box<dyn Any + Send + Sync>);

impl RemoteParent {
    /// Wrap a backend's context; for implementations of [`TracePropagation`].
    pub fn new<T: Any + Send + Sync>(context: T) -> Self {
        Self(Box::new(context))
    }

    /// The backend's context back, if it is a `T`.
    pub fn downcast<T: Any>(self) -> Result<T, Self> {
        self.0.downcast::<T>().map(|t| *t).map_err(Self)
    }

    /// Make this the parent of `span`, through the installed hook.
    pub fn set_as_parent_of(self, span: &Span) {
        if let Some(propagation) = PROPAGATION.get() {
            propagation.set_parent(span, self);
        }
    }
}

impl std::fmt::Debug for RemoteParent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteParent").finish_non_exhaustive()
    }
}

static PROPAGATION: OnceLock<Box<dyn TracePropagation>> = OnceLock::new();

/// Install the process-wide [`TracePropagation`]. Returns `false`, and leaves the first
/// one in place, if one was already installed.
pub fn install_trace_propagation(propagation: impl TracePropagation) -> bool {
    PROPAGATION.set(Box::new(propagation)).is_ok()
}

/// Whether a [`TracePropagation`] is installed. Without one, every function here does
/// nothing.
pub fn enabled() -> bool {
    PROPAGATION.get().is_some()
}

/// Write `span`'s context into `headers`, as [`TRACEPARENT`] and, when there is one,
/// [`TRACESTATE`].
pub fn inject(span: &Span, headers: &mut Headers) {
    if let Some(propagation) = PROPAGATION.get() {
        propagation.inject(span, headers);
    }
}

/// The context `headers` carry. `None` without a hook, without a [`TRACEPARENT`], or
/// with one that does not parse.
pub fn extract(headers: &Headers) -> Option<RemoteParent> {
    PROPAGATION.get()?.extract(headers)
}

/// Make `span` the child of the trace context that `header` looks up, reading only
/// [`TRACEPARENT`] and [`TRACESTATE`]. Returns whether it did: a missing or malformed
/// `traceparent` leaves the span where it was, which for a span with no local parent
/// is the root of a new trace.
///
/// Call it right after creating the span, before it is entered.
///
/// ```
/// # use std::collections::BTreeMap;
/// let headers: BTreeMap<String, String> = BTreeMap::new();
/// let span = tracing::debug_span!("process");
/// // Without a hook installed, this reads nothing and returns `false`.
/// assert!(!jenny_core::trace::continue_from(&span, |name| {
///     headers.get(name).map(String::as_str)
/// }));
/// ```
pub fn continue_from<'a>(span: &Span, header: impl Fn(&str) -> Option<&'a str>) -> bool {
    let Some(propagation) = PROPAGATION.get() else {
        return false;
    };
    let Some(traceparent) = header(TRACEPARENT) else {
        return false;
    };
    let mut carrier = Headers::new();
    carrier.insert(TRACEPARENT, traceparent);
    if let Some(tracestate) = header(TRACESTATE) {
        carrier.insert(TRACESTATE, tracestate);
    }
    match propagation.extract(&carrier) {
        Some(parent) => {
            propagation.set_parent(span, parent);
            true
        }
        None => false,
    }
}

/// Record on `span` a link to `to`, a span of another trace.
pub fn link(span: &Span, to: &Span) {
    if let Some(propagation) = PROPAGATION.get() {
        propagation.link(span, to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // This crate's unit tests never install a hook (tests/trace_test.rs does, in a
    // process of its own), so these see the no-op path.

    #[test]
    fn without_a_hook_nothing_is_read_or_written() {
        assert!(!enabled());
        let span = tracing::info_span!("s");
        let mut headers = Headers::new();
        inject(&span, &mut headers);
        assert!(headers.is_empty());

        headers.insert(
            TRACEPARENT,
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        );
        assert!(extract(&headers).is_none());
        assert!(!continue_from(&span, |_: &str| -> Option<&str> {
            panic!("no header is read")
        }));
    }

    #[test]
    fn a_remote_parent_gives_back_what_it_wraps() {
        let parent = RemoteParent::new(7_u32);
        let parent = parent.downcast::<String>().unwrap_err();
        assert_eq!(parent.downcast::<u32>().unwrap(), 7);
    }
}
