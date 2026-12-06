//! What an event carries besides its payload: headers, and the enrichers that fill them
//! from the [`Context`] (ADR-032).
//!
//! An enricher is registered on [`Events`](super::Events) in the composition root and
//! runs whenever an event is encoded: in [`Events::publish`](super::Events::publish), in
//! `change(…).raising(…)` and in `add(…).raising(…)`, before the store's write, so an
//! outbox stores the enriched envelope and a replay carries the same headers.
//!
//! ```
//! use std::sync::Arc;
//! use jenny_core::port::{Caller, Context, Events, Headers};
//! use jenny_core::testing::RecordedEvents;
//!
//! # struct TenantId(String);
//! let recorded = Arc::new(RecordedEvents::default());
//! let events = Events::new(recorded.clone())
//!     .enriched_with(Caller)
//!     .enriched_with(|cx: &Context, headers: &mut Headers| {
//!         if let Some(tenant) = cx.get::<TenantId>() {
//!             headers.insert("tenant", tenant.0.as_str());
//!         }
//!     });
//! ```

use std::collections::BTreeMap;

use super::context::Context;
use crate::domain::Principal;

/// Who an event was raised for: [`Principal::subject`], the id of a user,
/// `System[<service>/<component>]` for the service itself, or `Certificate[<id>]` for a
/// caller that authenticated with a client certificate. Written by [`Caller`].
pub const CALLER_SUBJECT: &str = "caller-subject";
/// Who actually acted, when that was someone else on the subject's behalf: the `sub` of
/// the principal's RFC 8693 `act` claim. Written by [`Caller`].
pub const CALLER_ACTOR: &str = "caller-actor";
/// The name of the service that raised the event. Written by [`Source`].
pub const SOURCE_SERVICE: &str = "source-service";
/// The version of the service that raised the event. Written by [`Source`].
pub const SOURCE_VERSION: &str = "source-version";
/// The W3C trace context of the span that raised the event: version, trace id, parent
/// span id and flags. Written by [`TraceContext`], read by the outbox relay and by
/// inbound dispatch (ADR-026).
pub const TRACEPARENT: &str = "traceparent";
/// Vendor-specific trace state that goes with [`TRACEPARENT`], when there is any.
/// Written by [`TraceContext`].
pub const TRACESTATE: &str = "tracestate";

/// What the event is about, such as the id of the aggregate it reports on: the envelope's
/// [`resource`](super::EventEnvelope::resource), from
/// [`DomainEvent::resource`](crate::domain::DomainEvent::resource) (ADR-022).
///
/// Reserved: the bus writes it from the envelope after the envelope's own headers, so
/// neither a header of the service's nor an enricher can set it, and the outbox keeps it
/// under the same name.
pub const EVENT_RESOURCE: &str = "event-resource";
/// The scopes what the event is about sits in directly, comma-separated (a
/// [`ScopeId`](crate::domain::ScopeId) cannot contain a comma): the envelope's
/// [`scopes`](super::EventEnvelope::scopes), from
/// [`DomainEvent::scopes`](crate::domain::DomainEvent::scopes) (ADR-022). Reserved like
/// [`EVENT_RESOURCE`].
pub const EVENT_SCOPES: &str = "event-scopes";

/// The [`EVENT_SCOPES`] header's value for `scopes`: their ids, comma-separated.
pub fn scopes_header(scopes: &[crate::domain::ScopeId]) -> String {
    scopes
        .iter()
        .map(crate::domain::ScopeId::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

/// The scopes an [`EVENT_SCOPES`] header names, each once, in order. An entry that is
/// not a scope id is left out.
pub fn parse_scopes_header(value: &str) -> Vec<crate::domain::ScopeId> {
    let mut scopes = Vec::new();
    for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        match crate::domain::ScopeId::new(id) {
            Ok(scope) if !scopes.contains(&scope) => scopes.push(scope),
            Ok(_) => {}
            Err(_) => tracing::debug!(scope = id, "event-scopes names an invalid scope id"),
        }
    }
    scopes
}

/// An event's headers, as an enricher sees and changes them.
///
/// Only the headers: an enricher never sees the event's id, name, timestamp,
/// correlation id, resource, scopes or payload. The reserved names the bus writes
/// (`event-id`, `event-name`, `event-occurred-at`, `correlation-id`, and
/// [`event-resource`](EVENT_RESOURCE) and [`event-scopes`](EVENT_SCOPES)) are overwritten
/// or removed on the way out whatever an enricher puts here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers(BTreeMap<String, String>);

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a header, returning its previous value.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) -> Option<String> {
        self.0.insert(name.into(), value.into())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn remove(&mut self, name: &str) -> Option<String> {
        self.0.remove(name)
    }

    /// Every header, ordered by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<BTreeMap<String, String>> for Headers {
    fn from(map: BTreeMap<String, String>) -> Self {
        Self(map)
    }
}

impl From<Headers> for BTreeMap<String, String> {
    fn from(headers: Headers) -> Self {
        headers.0
    }
}

/// Adds headers to every event an [`Events`](super::Events) encodes, from the
/// [`Context`] it was raised in.
///
/// Synchronous and infallible: it runs once per event inside the write. A requirement on
/// the context ("a tenant must be known") belongs in the use case, before anything is
/// written, and anything that needs I/O in the adapter that built the context.
///
/// Implemented for closures `Fn(&Context, &mut Headers)`; annotate both parameter types.
pub trait Enrich: Send + Sync + 'static {
    fn enrich(&self, cx: &Context, headers: &mut Headers);
}

impl<F> Enrich for F
where
    F: Fn(&Context, &mut Headers) + Send + Sync + 'static,
{
    fn enrich(&self, cx: &Context, headers: &mut Headers) {
        self(cx, headers)
    }
}

/// Writes who raised the event, as RFC 8693 names them: [`CALLER_SUBJECT`], and
/// [`CALLER_ACTOR`] when someone acted on the subject's behalf.
///
/// - `caller-subject` is [`Principal::subject`], always tagged with the principal's
///   kind: `User[<id>]`, `System[<id>]` for the service itself, or `Certificate[<id>]`
///   for a client certificate's caller. A consumer reads the kind from the tag alone,
///   so no id can pass for another kind, nor a certificate for the user of its id
///   (ADR-023 Decisions 5).
/// - `caller-actor` is `act.sub` from the principal's `act` attribute (a token-exchange
///   token's `act` claim), only when `act` is an object with a string `sub`. Only the
///   outermost `act` is read: RFC 8693 says nested ones are informational and must not
///   be used for access control.
///
/// Without a principal it writes nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Caller;

impl Caller {
    /// The actor of `principal`: `act.sub`, the outermost only.
    pub fn actor(principal: &Principal) -> Option<&str> {
        principal
            .raw_attribute("act")?
            .as_object()?
            .get("sub")?
            .as_str()
    }
}

impl Enrich for Caller {
    fn enrich(&self, cx: &Context, headers: &mut Headers) {
        let Some(principal) = cx.principal() else {
            return;
        };
        headers.insert(CALLER_SUBJECT, principal.subject());
        if let Some(actor) = Self::actor(principal) {
            headers.insert(CALLER_ACTOR, actor);
        }
    }
}

/// Writes which service raised the event: [`SOURCE_SERVICE`] and [`SOURCE_VERSION`].
///
/// Both are read when it is built. A value that is empty, meaning unknown, is left out
/// rather than written blank.
#[derive(Clone, Debug)]
pub struct Source {
    service: String,
    version: String,
}

impl Source {
    pub fn new(service: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            version: version.into(),
        }
    }
}

impl Enrich for Source {
    fn enrich(&self, _: &Context, headers: &mut Headers) {
        for (name, value) in [
            (SOURCE_SERVICE, &self.service),
            (SOURCE_VERSION, &self.version),
        ] {
            if !value.trim().is_empty() {
                headers.insert(name, value.as_str());
            }
        }
    }
}

/// Writes the trace context of the span the event is raised in: [`TRACEPARENT`], and
/// [`TRACESTATE`] when there is one, so the outbox relay and every consumer continue the
/// same trace (ADR-026).
///
/// It writes through the process-wide [`trace`](crate::trace) hook, which `jenny-server`
/// installs with `telemetry-otlp`. Without the hook, or outside any span the tracing
/// backend records, it writes nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct TraceContext;

impl Enrich for TraceContext {
    fn enrich(&self, _: &Context, headers: &mut Headers) {
        crate::trace::inject(&tracing::Span::current(), headers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ScopeId;
    use serde_json::json;

    fn enriched(enricher: &impl Enrich, cx: &Context) -> Headers {
        let mut headers = Headers::new();
        enricher.enrich(cx, &mut headers);
        headers
    }

    #[test]
    fn headers_behave_like_a_map() {
        let mut headers = Headers::new();
        assert!(headers.is_empty());
        assert_eq!(headers.insert("b", "2"), None);
        assert_eq!(headers.insert("a", "1"), None);
        assert_eq!(headers.insert("a", "one"), Some("1".to_string()));
        assert_eq!(headers.get("a"), Some("one"));
        assert_eq!(
            headers.iter().collect::<Vec<_>>(),
            [("a", "one"), ("b", "2")]
        );
        assert_eq!(headers.remove("b"), Some("2".to_string()));
        assert_eq!(headers.len(), 1);
    }

    #[test]
    fn caller_writes_nothing_without_a_principal() {
        assert!(enriched(&Caller, &Context::new()).is_empty());
    }

    #[test]
    fn caller_always_writes_the_principals_kind() {
        let user = Context::new().with_principal(Principal::builder("u-7").build());
        let headers = enriched(&Caller, &user);
        assert_eq!(headers.get(CALLER_SUBJECT), Some("User[u-7]"));
        assert_eq!(headers.get(CALLER_ACTOR), None);

        let system = Context::new().with_principal(Principal::system("my-notes", "tasks"));
        assert_eq!(
            enriched(&Caller, &system).get(CALLER_SUBJECT),
            Some("System[my-notes/tasks]")
        );

        // A user whose id looks like another kind is still tagged as a user.
        for id in ["System[my-notes/tasks]", "Certificate[ops]", "User[x]"] {
            let user = Context::new().with_principal(Principal::builder(id).build());
            assert_eq!(
                enriched(&Caller, &user).get(CALLER_SUBJECT),
                Some(format!("User[{id}]").as_str())
            );
        }
    }

    #[test]
    fn caller_never_names_a_certificate_as_the_user_of_its_id() {
        use crate::domain::{CredentialDescriptor, CredentialKind};

        let certificate = Context::new().with_principal(
            Principal::builder("admin")
                .build_certificate()
                .with_credential(CredentialDescriptor::new(CredentialKind::Certificate)),
        );
        let token = Context::new().with_principal(
            Principal::builder("admin")
                .build()
                .with_credential(CredentialDescriptor::new(CredentialKind::JsonWebToken)),
        );
        let certificate = enriched(&Caller, &certificate);
        let token = enriched(&Caller, &token);
        assert_eq!(certificate.get(CALLER_SUBJECT), Some("Certificate[admin]"));
        assert_eq!(token.get(CALLER_SUBJECT), Some("User[admin]"));
        assert_ne!(certificate.get(CALLER_SUBJECT), token.get(CALLER_SUBJECT));
    }

    #[test]
    fn caller_reads_the_outermost_act_sub_only() {
        let with_act = |act: serde_json::Value| {
            Context::new()
                .with_principal(Principal::builder("u-7").with_attribute("act", act).build())
        };
        let delegated = enriched(&Caller, &with_act(json!({ "sub": "bff" })));
        assert_eq!(delegated.get(CALLER_SUBJECT), Some("User[u-7]"));
        assert_eq!(delegated.get(CALLER_ACTOR), Some("bff"));

        let nested = enriched(
            &Caller,
            &with_act(json!({ "sub": "service-a", "act": { "sub": "bff" } })),
        );
        assert_eq!(nested.get(CALLER_ACTOR), Some("service-a"));

        for no_actor in [
            json!({ "iss": "x" }),
            json!({ "sub": 7 }),
            json!("bff"),
            json!(null),
        ] {
            let headers = enriched(&Caller, &with_act(no_actor.clone()));
            assert_eq!(headers.get(CALLER_ACTOR), None, "{no_actor}");
            assert_eq!(headers.get(CALLER_SUBJECT), Some("User[u-7]"));
        }
    }

    #[test]
    fn source_leaves_out_what_is_unknown() {
        let headers = enriched(&Source::new("my-notes", "1.2.3"), &Context::new());
        assert_eq!(headers.get(SOURCE_SERVICE), Some("my-notes"));
        assert_eq!(headers.get(SOURCE_VERSION), Some("1.2.3"));

        let headers = enriched(&Source::new("my-notes", ""), &Context::new());
        assert_eq!(headers.get(SOURCE_SERVICE), Some("my-notes"));
        assert_eq!(headers.get(SOURCE_VERSION), None);
    }

    #[test]
    fn trace_context_writes_nothing_without_telemetry() {
        let span = tracing::info_span!("use_case");
        let _entered = span.enter();
        assert!(enriched(&TraceContext, &Context::new()).is_empty());
    }

    #[test]
    fn scopes_travel_comma_separated_and_come_back_valid_and_once() {
        let scopes = [
            ScopeId::new("acme").unwrap(),
            ScopeId::new("acme.eu").unwrap(),
        ];
        assert_eq!(scopes_header(&scopes), "acme,acme.eu");
        assert_eq!(parse_scopes_header("acme,acme.eu"), scopes);
        assert_eq!(parse_scopes_header(" acme, ,acme.eu,acme,no way"), scopes);
        assert!(parse_scopes_header("").is_empty());
        assert_eq!(scopes_header(&[]), "");
    }

    #[test]
    fn a_closure_is_an_enricher() {
        let tenant = |_: &Context, headers: &mut Headers| {
            headers.insert("tenant", "acme");
        };
        assert_eq!(
            enriched(&tenant, &Context::new()).get("tenant"),
            Some("acme")
        );
    }
}
