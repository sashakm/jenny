//! The trace hook with one installed, in a process of its own: the crate's unit tests
//! rely on none being installed. A fake backend whose "context" is the span's name
//! shows what the enricher, `continue_from` and `link` hand it.

use std::sync::{Arc, Mutex};

use jenny_core::port::{Context, Enrich, Headers, TRACEPARENT, TRACESTATE, TraceContext};
use jenny_core::trace::{self, RemoteParent, TracePropagation};
use tracing::Span;

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Vec<String>>>);

impl TracePropagation for Fake {
    fn inject(&self, span: &Span, headers: &mut Headers) {
        if let Some(meta) = span.metadata() {
            headers.insert(TRACEPARENT, meta.name());
        }
    }

    fn extract(&self, headers: &Headers) -> Option<RemoteParent> {
        let parent = headers.get(TRACEPARENT)?;
        (parent != "malformed").then(|| {
            RemoteParent::new(format!(
                "{parent}|{}",
                headers.get(TRACESTATE).unwrap_or("-")
            ))
        })
    }

    fn set_parent(&self, _: &Span, parent: RemoteParent) {
        let parent = parent.downcast::<String>().unwrap();
        self.0.lock().unwrap().push(format!("parent {parent}"));
    }

    fn link(&self, _: &Span, _: &Span) {
        self.0.lock().unwrap().push("link".into());
    }
}

#[test]
fn an_installed_hook_writes_and_restores_the_context() {
    // Spans need a subscriber to have metadata.
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry());
    let fake = Fake::default();
    assert!(trace::install_trace_propagation(fake.clone()));
    assert!(!trace::install_trace_propagation(Fake::default()));
    assert!(trace::enabled());

    let span = tracing::info_span!("raising");
    let mut headers = Headers::new();
    span.in_scope(|| TraceContext.enrich(&Context::new(), &mut headers));
    assert_eq!(headers.get(TRACEPARENT), Some("raising"));

    let span = tracing::info_span!("process");
    let carried = [(TRACEPARENT, "p"), (TRACESTATE, "s"), ("other", "x")];
    let lookup = |name: &str| {
        carried
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, value)| *value)
    };
    assert!(trace::continue_from(&span, lookup));
    assert!(!trace::continue_from(&span, |_| None));
    assert!(!trace::continue_from(&span, |name: &str| {
        (name == TRACEPARENT).then_some("malformed")
    }));
    trace::link(&span, &Span::current());
    assert_eq!(*fake.0.lock().unwrap(), ["parent p|s", "link"]);
}
