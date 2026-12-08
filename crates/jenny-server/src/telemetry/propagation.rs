//! W3C trace context in and out of headers, for [`jenny_core::trace`] (ADR-026).

use jenny_core::port::Headers;
use jenny_core::trace::{RemoteParent, TracePropagation};
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// The [`TracePropagation`] [`TelemetryConfig::init`](super::TelemetryConfig::init)
/// installs with `telemetry-otlp`: `traceparent` and `tracestate` as the W3C Trace
/// Context recommendation has them, read and written through OpenTelemetry's
/// [`TraceContextPropagator`] on the spans of the `tracing-opentelemetry` layer.
///
/// A host that builds its own subscriber installs it with
/// [`jenny_core::trace::install_trace_propagation`]. A malformed `traceparent` extracts
/// as nothing, so the span it was meant for starts a new trace.
#[derive(Debug, Default)]
pub struct W3cTraceContext(TraceContextPropagator);

impl W3cTraceContext {
    /// The propagator over OpenTelemetry's W3C `TraceContextPropagator`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl TracePropagation for W3cTraceContext {
    fn inject(&self, span: &Span, headers: &mut Headers) {
        let cx = span.context();
        // A span the layer does not see (disabled, or no layer) has no context; write
        // nothing rather than an all-zero `traceparent`.
        if cx.span().span_context().is_valid() {
            self.0.inject_context(&cx, &mut Carrier(headers));
        }
    }

    fn extract(&self, headers: &Headers) -> Option<RemoteParent> {
        let cx = self.0.extract(&Reader(headers));
        cx.span()
            .span_context()
            .is_valid()
            .then(|| RemoteParent::new(cx))
    }

    fn set_parent(&self, span: &Span, parent: RemoteParent) {
        if let Ok(cx) = parent.downcast::<opentelemetry::Context>() {
            // Fails only for a span already started or one the layer does not see,
            // neither of which is worth more than leaving its parent as it was.
            let _ = span.set_parent(cx);
        }
    }

    fn link(&self, span: &Span, to: &Span) {
        span.add_link(to.context().span().span_context().clone());
    }
}

struct Carrier<'a>(&'a mut Headers);

impl Injector for Carrier<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key, value);
    }
}

struct Reader<'a>(&'a Headers);

impl Extractor for Reader<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.iter().map(|(name, _)| name).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::port::{TRACEPARENT, TRACESTATE};

    const PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    fn headers(traceparent: &str) -> Headers {
        let mut headers = Headers::new();
        headers.insert(TRACEPARENT, traceparent);
        headers.insert(TRACESTATE, "vendor=1");
        headers
    }

    #[test]
    fn a_well_formed_traceparent_extracts_and_a_malformed_one_does_not() {
        let propagation = W3cTraceContext::new();
        let parent = propagation.extract(&headers(PARENT)).unwrap();
        let cx = parent.downcast::<opentelemetry::Context>().unwrap();
        assert_eq!(
            cx.span().span_context().trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(cx.span().span_context().trace_state().header(), "vendor=1");

        for malformed in [
            "",
            "garbage",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ] {
            assert!(
                propagation.extract(&headers(malformed)).is_none(),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn a_span_without_a_context_injects_nothing() {
        let mut headers = Headers::new();
        W3cTraceContext::new().inject(&Span::none(), &mut headers);
        assert!(headers.is_empty());
    }
}
