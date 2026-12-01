//! Counters, histograms, up-down counters and gauges, without depending on a metrics
//! backend.
//!
//! A service makes its instruments here, once, and records on them wherever it likes:
//!
//! ```
//! use jenny_core::metrics;
//!
//! let archived = metrics::counter("notes.archived", "{note}")
//!     .description("Notes archived, by how")
//!     .build();
//! archived.add(1, &[("trigger", "expiry")]);
//!
//! let size = metrics::histogram("notes.body.size", "By")
//!     .boundaries([64.0, 1024.0, 16384.0])
//!     .build();
//! size.record(812.0, metrics::NONE);
//! ```
//!
//! Instruments go under the service's meter, named after its `service_name`. Names
//! follow OpenTelemetry's conventions (dotted, lower case), and the unit is required:
//! UCUM, such as `s`, `By`, `1`, or a `{thing}` annotation for a count.
//!
//! Nothing is exported until something installs a [`MetricsRecorder`]: `jenny-server`
//! does, backed by OpenTelemetry, as soon as its meter provider exists. Until then,
//! recording does nothing but build the attributes it was given. A handle made before the recorder
//! is installed — in a `static`, at startup — binds to it on its first recording after,
//! so nothing has to wait for telemetry to make its instruments.
//!
//! ### Attributes come from bounded sets
//!
//! Each distinct combination of attribute values is a time series of its own. Values
//! must come from a set fixed in code or configuration: a route template, an outcome,
//! a store name. **Never put an id, a path, a user name or anything else from a
//! request into an attribute.** One such label is enough to make a metrics backend
//! fall over, and with it every dashboard that reads it.

use std::borrow::Cow;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::domain::DomainResult;

/// One recorded attribute, as a [`MetricsRecorder`] receives it.
pub type Attribute = (&'static str, Cow<'static, str>);

/// No attributes, for a measurement that needs none: `counter.add(1, metrics::NONE)`.
pub const NONE: &[(&str, &str)] = &[];

/// Bucket boundaries in seconds, for a duration: OpenTelemetry's recommendation for
/// HTTP, which every duration jenny measures uses too.
pub const SECONDS_BOUNDARIES: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// What an instrument is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// A monotonic sum, of `u64`.
    Counter,
    /// A distribution, of `f64`.
    Histogram,
    /// A sum that goes up and down, of `i64`.
    UpDownCounter,
    /// The last value recorded, of `f64`.
    Gauge,
}

/// Whose meter an instrument goes under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The service's own, named after its `service_name`.
    Service,
    /// The framework's, named `jenny`.
    Framework,
}

/// Everything a [`MetricsRecorder`] needs to make an instrument.
#[derive(Clone, Debug)]
pub struct Descriptor {
    pub scope: Scope,
    pub kind: Kind,
    pub name: Cow<'static, str>,
    pub unit: Cow<'static, str>,
    pub description: Option<Cow<'static, str>>,
    /// Histograms only; `None` leaves them to the backend.
    pub boundaries: Option<Vec<f64>>,
}

/// One measurement, typed as its instrument's [`Kind`] says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    U64(u64),
    I64(i64),
    F64(f64),
}

/// Turns descriptors into instruments of a metrics backend.
///
/// A process-wide hook, like the `tracing` subscriber and
/// [`observe_use_cases`](crate::port::observe_use_cases): what records metrics is the
/// telemetry backend's business, and the code that records should not have to be handed
/// it. Install one with [`install_metrics_recorder`].
pub trait MetricsRecorder: Send + Sync + 'static {
    /// Called once per handle, on its first recording after the recorder is installed.
    fn instrument(&self, descriptor: &Descriptor) -> Arc<dyn Instrument>;
}

/// An instrument of the installed [`MetricsRecorder`].
pub trait Instrument: Send + Sync + 'static {
    fn record(&self, value: Value, attributes: &[Attribute]);
}

static RECORDER: OnceLock<Box<dyn MetricsRecorder>> = OnceLock::new();

/// Install the process-wide [`MetricsRecorder`]. Returns `false`, and leaves the first
/// one in place, if one was already installed.
pub fn install_metrics_recorder(recorder: impl MetricsRecorder) -> bool {
    RECORDER.set(Box::new(recorder)).is_ok()
}

/// What every handle shares. Not a stable API.
#[doc(hidden)]
pub struct Inner {
    descriptor: Descriptor,
    bound: OnceLock<Arc<dyn Instrument>>,
}

impl Inner {
    fn record<V>(&self, value: Value, attributes: &[(&'static str, V)])
    where
        V: Into<Cow<'static, str>> + Clone,
    {
        let instrument = match self.bound.get() {
            Some(instrument) => instrument,
            None => {
                let Some(recorder) = RECORDER.get() else {
                    return;
                };
                self.bound
                    .get_or_init(|| recorder.instrument(&self.descriptor))
            }
        };
        let attributes: Vec<Attribute> = attributes
            .iter()
            .map(|(key, value)| (*key, value.clone().into()))
            .collect();
        instrument.record(value, &attributes);
    }
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Instrument")
            .field("name", &self.descriptor.name)
            .field("kind", &self.descriptor.kind)
            .field("bound", &self.bound.get().is_some())
            .finish()
    }
}

macro_rules! handle {
    ($(#[$doc:meta])* $name:ident, $kind:ident, $method:ident, $value:ty, $variant:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug)]
        pub struct $name(Arc<Inner>);

        impl $name {
            /// Record `value` with `attributes`, whose values must come from a bounded
            /// set: never an id, a path or anything else a request carries.
            pub fn $method<V>(&self, value: $value, attributes: &[(&'static str, V)])
            where
                V: Into<Cow<'static, str>> + Clone,
            {
                self.0.record(Value::$variant(value), attributes);
            }

            /// What this instrument was built as.
            pub fn descriptor(&self) -> &Descriptor {
                &self.0.descriptor
            }
        }

        impl Handle for $name {
            const KIND: Kind = Kind::$kind;
            fn new(inner: Arc<Inner>) -> Self {
                Self(inner)
            }
        }
    };
}

handle! {
    /// A monotonic sum: requests, deliveries, failures. Made by [`counter`].
    Counter, Counter, add, u64, U64
}
handle! {
    /// A distribution: durations, sizes. Made by [`histogram`].
    Histogram, Histogram, record, f64, F64
}
handle! {
    /// A sum that goes up and down: requests in flight, items queued. Made by
    /// [`up_down_counter`].
    UpDownCounter, UpDownCounter, add, i64, I64
}
handle! {
    /// The latest value of something sampled: a lag, a temperature, a timestamp. Made
    /// by [`gauge`].
    Gauge, Gauge, record, f64, F64
}

#[doc(hidden)]
pub trait Handle: sealed::Sealed {
    const KIND: Kind;
    #[doc(hidden)]
    fn new(inner: Arc<Inner>) -> Self;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Counter {}
    impl Sealed for super::Histogram {}
    impl Sealed for super::UpDownCounter {}
    impl Sealed for super::Gauge {}
}

/// Describes an instrument before it is [built](Builder::build).
#[must_use = "an instrument is only made by `build`"]
#[derive(Debug)]
pub struct Builder<H> {
    descriptor: Descriptor,
    handle: PhantomData<fn() -> H>,
}

impl<H: Handle> Builder<H> {
    fn new(scope: Scope, name: Cow<'static, str>, unit: Cow<'static, str>) -> Self {
        Self {
            descriptor: Descriptor {
                scope,
                kind: H::KIND,
                name,
                unit,
                description: None,
                boundaries: None,
            },
            handle: PhantomData,
        }
    }

    /// What the instrument measures, for whoever reads the metric.
    pub fn description(mut self, description: impl Into<Cow<'static, str>>) -> Self {
        self.descriptor.description = Some(description.into());
        self
    }

    /// Make the handle. Cheap to clone; every clone records on the same instrument.
    pub fn build(self) -> H {
        H::new(Arc::new(Inner {
            descriptor: self.descriptor,
            bound: OnceLock::new(),
        }))
    }
}

impl Builder<Histogram> {
    /// Bucket boundaries, ascending. For a duration in seconds,
    /// [`SECONDS_BOUNDARIES`].
    pub fn boundaries(mut self, boundaries: impl IntoIterator<Item = f64>) -> Self {
        self.descriptor.boundaries = Some(boundaries.into_iter().collect());
        self
    }
}

/// A [`Counter`] named `name`, in `unit`, under the service's meter.
pub fn counter(
    name: impl Into<Cow<'static, str>>,
    unit: impl Into<Cow<'static, str>>,
) -> Builder<Counter> {
    Builder::new(Scope::Service, name.into(), unit.into())
}

/// A [`Histogram`] named `name`, in `unit`, under the service's meter.
pub fn histogram(
    name: impl Into<Cow<'static, str>>,
    unit: impl Into<Cow<'static, str>>,
) -> Builder<Histogram> {
    Builder::new(Scope::Service, name.into(), unit.into())
}

/// An [`UpDownCounter`] named `name`, in `unit`, under the service's meter.
pub fn up_down_counter(
    name: impl Into<Cow<'static, str>>,
    unit: impl Into<Cow<'static, str>>,
) -> Builder<UpDownCounter> {
    Builder::new(Scope::Service, name.into(), unit.into())
}

/// A [`Gauge`] named `name`, in `unit`, under the service's meter.
pub fn gauge(
    name: impl Into<Cow<'static, str>>,
    unit: impl Into<Cow<'static, str>>,
) -> Builder<Gauge> {
    Builder::new(Scope::Service, name.into(), unit.into())
}

/// The framework's own instruments, under the meter `jenny`, and what its adapters
/// share to record them. Not a stable API.
#[doc(hidden)]
pub mod framework {
    use super::*;
    use tracing::Instrument as _;

    /// Whether a recorder is installed: the framework builds no labels until one is.
    pub fn enabled() -> bool {
        RECORDER.get().is_some()
    }

    pub fn counter(name: &'static str, unit: &'static str) -> Builder<Counter> {
        Builder::new(Scope::Framework, name.into(), unit.into())
    }

    pub fn histogram(name: &'static str, unit: &'static str) -> Builder<Histogram> {
        Builder::new(Scope::Framework, name.into(), unit.into())
    }

    pub fn up_down_counter(name: &'static str, unit: &'static str) -> Builder<UpDownCounter> {
        Builder::new(Scope::Framework, name.into(), unit.into())
    }

    pub fn gauge(name: &'static str, unit: &'static str) -> Builder<Gauge> {
        Builder::new(Scope::Framework, name.into(), unit.into())
    }

    /// A duration histogram in seconds, with [`SECONDS_BOUNDARIES`].
    pub fn duration(name: &'static str, description: &'static str) -> Histogram {
        histogram(name, "s")
            .description(description)
            .boundaries(SECONDS_BOUNDARIES)
            .build()
    }

    /// `"ok"`, or the [`DomainError::kind`](crate::domain::DomainError::kind) it failed
    /// with.
    pub fn outcome<T>(result: &DomainResult<T>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(e) => e.kind(),
        }
    }

    static AUTH_FAILURES: std::sync::LazyLock<Counter> = std::sync::LazyLock::new(|| {
        counter("jenny.auth.failures", "{request}")
            .description("Credentials refused, by reason")
            .build()
    });

    /// Count one refused credential, `jenny.auth.failures`. `reason` is one of
    /// `missing`, `malformed`, `untrusted_proxy` (a forwarded client certificate from a
    /// peer that is not a trusted proxy), `expired`, `bad_signature`, `unknown_key`,
    /// `revoked`, `revocation_stale`, `inactive` (an opaque token introspection refused),
    /// `unavailable` (introspection, or a required userinfo, could not be asked), `other`; each
    /// refusal is counted once, by whichever adapter refused it.
    pub fn auth_failure(reason: &'static str) {
        AUTH_FAILURES.add(1, &[("reason", reason)]);
    }

    static STORE_DURATION: std::sync::LazyLock<Histogram> = std::sync::LazyLock::new(|| {
        duration(
            "jenny.store.operation.duration",
            "How long a store operation took, by store, operation and outcome",
        )
    });

    /// Run one operation of a store inside its span, and record
    /// `jenny.store.operation.duration`.
    ///
    /// `store` is the bucket, table, graph or object bucket, which code or configuration
    /// names; `operation` one of a fixed set (`load`, `save`, `insert`, `remove`,
    /// `list`, `put`, `get`, `head`, `delete`, `query`). The span carries both and the
    /// outcome, never a key or a value.
    pub async fn store_operation<T>(
        store: &str,
        operation: &'static str,
        body: impl Future<Output = DomainResult<T>>,
    ) -> DomainResult<T> {
        let span = tracing::debug_span!(
            "store",
            otel.name = %format_args!("{operation} {store}"),
            jenny.store = store,
            jenny.operation = operation,
            outcome = tracing::field::Empty,
        );
        let started = Instant::now();
        let result = body.instrument(span.clone()).await;
        let outcome = outcome(&result);
        span.record("outcome", outcome);
        if !enabled() {
            return result;
        }
        STORE_DURATION.record(
            started.elapsed().as_secs_f64(),
            &[
                ("jenny.store", Cow::Owned(store.to_string())),
                ("jenny.operation", Cow::Borrowed(operation)),
                ("outcome", Cow::Borrowed(outcome)),
            ],
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_builder_describes_its_instrument() {
        let histogram = histogram("notes.size", "By")
            .description("How big a note is")
            .boundaries([1.0, 2.0])
            .build();
        let descriptor = histogram.descriptor();
        assert_eq!(descriptor.kind, Kind::Histogram);
        assert_eq!(descriptor.scope, Scope::Service);
        assert_eq!(descriptor.unit, "By");
        assert_eq!(descriptor.description.as_deref(), Some("How big a note is"));
        assert_eq!(descriptor.boundaries.as_deref(), Some(&[1.0, 2.0][..]));

        let framework = framework::counter("jenny.x", "1").build();
        assert_eq!(framework.descriptor().scope, Scope::Framework);
        assert_eq!(framework.descriptor().kind, Kind::Counter);
    }

    #[test]
    fn attributes_take_static_and_owned_values() {
        let counter = counter("notes.archived", "{note}").build();
        counter.add(1, &[("trigger", "expiry")]);
        counter.add(1, &[("trigger", String::from("manual"))]);
        counter.add(
            1,
            &[
                ("trigger", Cow::Borrowed("a")),
                ("by", Cow::Owned("b".into())),
            ],
        );
        counter.add(1, NONE);
    }

    #[test]
    fn only_the_first_recorder_is_installed() {
        crate::testing::metrics::recording();
        struct Other;
        impl crate::metrics::MetricsRecorder for Other {
            fn instrument(
                &self,
                _: &crate::metrics::Descriptor,
            ) -> std::sync::Arc<dyn crate::metrics::Instrument> {
                unreachable!()
            }
        }
        assert!(!crate::metrics::install_metrics_recorder(Other));
    }

    #[tokio::test]
    async fn a_store_operation_is_measured_by_store_operation_and_outcome() {
        let recording = crate::testing::metrics::recording();
        let found: crate::domain::DomainResult<u8> =
            crate::metrics::framework::store_operation("test_notes", "load", async { Ok(1) }).await;
        assert_eq!(found.unwrap(), 1);
        let _ = crate::metrics::framework::store_operation::<()>("test_notes", "save", async {
            Err(crate::domain::DomainError::conflict("changed"))
        })
        .await;

        let points: Vec<_> = recording
            .points("jenny.store.operation.duration")
            .into_iter()
            .filter(|p| p.attribute("jenny.store") == Some("test_notes"))
            .collect();
        assert_eq!(points.len(), 2);
        for point in &points {
            assert_eq!(point.keys(), ["jenny.operation", "jenny.store", "outcome"]);
            assert_eq!(point.unit, "s");
        }
        assert_eq!(points[1].attribute("outcome"), Some("conflict"));
    }
}
