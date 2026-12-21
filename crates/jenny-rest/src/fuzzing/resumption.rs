//! Stream resumption (ADR-022): the version a live resource's client says it has
//! (`changes`: `Last-Event-ID`, else `?since=`), and an event stream's
//! `Last-Event-ID` (`events`), over any header and query values, through the routes.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body as HttpBody, to_bytes};
use axum::{Extension, Router};
use futures::StreamExt;
use http::header::AUTHORIZATION;
use http::{HeaderValue, Request, StatusCode, Uri};
use jenny_core::domain::{
    Aggregate, AuthenticationError, AuthorizationError, Credentials, Principal,
};
use jenny_core::memory::MemoryFeed;
use jenny_core::port::outbound::{
    AccessRequest, Authenticator, Authorizer, EventEnvelope, Resource,
};
use jenny_core::port::{EventFeed, Version};
use jenny_core::streams::{EventStream, LiveResource, StreamLimits, StreamRuntime};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;

use super::block_on;
use crate::security::{Authentication, Authorization};
use crate::{RestAdapter, Routes};

/// The version the live resource is at.
pub const CURRENT: u64 = 7;

/// What a client's version reads as by the documentation (`changes.rs`): the number
/// inside `3`, `"3"` or `W/"3"`, ASCII digits that fit a `u64`, with spaces or tabs
/// around it. A value without an ASCII digit is certainly no version. Anything else
/// (`+3`, `W/3`, other whitespace, a number past `u64::MAX`) is undocumented, and the
/// target holds the route only to what either reading allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Version(u64),
    NoVersion,
    Undocumented,
}

/// [`Read`] of `raw`.
pub fn version(raw: &str) -> Read {
    if !raw.bytes().any(|b| b.is_ascii_digit()) {
        return Read::NoVersion;
    }
    let raw = raw.trim_matches([' ', '\t']);
    let digits = raw
        .strip_prefix("W/\"")
        .or_else(|| raw.strip_prefix('"'))
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Read::Undocumented;
    }
    digits.parse().map_or(Read::Undocumented, Read::Version)
}

/// A live resource's stream opened with `last_event_id` (raw header bytes) and `query`:
///
/// - a `Last-Event-ID` is never refused: one that is no version is "no version";
/// - else a `?since=` that is no version is `400`;
/// - a stream that opens starts with `reset` unless the client's version is the
///   current one, and then with the next patch.
pub fn changes(last_event_id: Option<&[u8]>, query: &str) {
    let Some(request) = request("/api/docs/d-1/changes", last_event_id, query) else {
        return;
    };
    let header = last_event_id.map(|raw| {
        match std::str::from_utf8(raw)
            .ok()
            .filter(|_| HeaderValue::from_bytes(raw).is_ok_and(|v| v.to_str().is_ok()))
        {
            Some(text) => version(text),
            // Bytes outside visible ASCII hold no digits a client meant.
            None => Read::NoVersion,
        }
    });
    // The query the route sees: the URI's, which ends at a `#` (a fragment, never sent).
    let sent = request.uri().query().unwrap_or_default();
    let since = form_urlencoded::parse(sent.as_bytes())
        .filter(|(key, _)| key == "since")
        .last()
        .map(|(_, value)| version(&value));

    // The client's version, or `None` for "no version"; `Err` when undocumented.
    let client = match (header, since) {
        (Some(Read::Version(v)), _) => Ok(Some(v)),
        (Some(Read::NoVersion), _) | (None, None) => Ok(None),
        (Some(Read::Undocumented), _) => Err(()),
        (None, Some(Read::NoVersion)) => {
            let (status, _) = block_on(open_changes(request));
            assert_eq!(status, StatusCode::BAD_REQUEST, "`?since=` is no version");
            return;
        }
        (None, Some(Read::Version(v))) => Ok(Some(v)),
        (None, Some(Read::Undocumented)) => {
            let (status, first) = block_on(open_changes(request));
            if status == StatusCode::BAD_REQUEST {
                return;
            }
            assert_eq!(status, StatusCode::OK, "an undocumented `?since=`");
            assert!(
                first.is_some_and(|first| is_patch(&first) || is_reset(&first)),
                "an undocumented `?since=`"
            );
            return;
        }
    };
    let (status, first) = block_on(open_changes(request));
    assert_eq!(status, StatusCode::OK, "{client:?}");
    let first = first.expect("a first event");
    match client {
        Ok(Some(CURRENT)) => assert!(
            is_patch(&first),
            "a client at the current version got `{first}`"
        ),
        Ok(other) => assert!(is_reset(&first), "a client at {other:?} got `{first}`"),
        Err(()) => assert!(
            is_patch(&first) || is_reset(&first),
            "an undocumented Last-Event-ID got `{first}`"
        ),
    }
}

/// The patch to the version after [`CURRENT`].
fn is_patch(event: &str) -> bool {
    event.starts_with(&format!("event: patch\nid: {}\n", CURRENT + 1))
        || event.starts_with(&format!("id: {}\nevent: patch\n", CURRENT + 1))
}

/// A `reset` to [`CURRENT`].
fn is_reset(event: &str) -> bool {
    event.contains("event: reset\n") && event.contains(&format!("\"version\":{CURRENT}"))
}

/// An event stream opened with `last_event_id`: any value is a `reset` first, without a
/// payload, never a refusal; without the header, the next event comes first.
pub fn events(last_event_id: Option<&[u8]>) {
    let Some(request) = request("/api/notes/events", last_event_id, "") else {
        return;
    };
    let (status, first) = block_on(open_events(request));
    assert_eq!(status, StatusCode::OK);
    let first = first.expect("a first event");
    if last_event_id.is_some() {
        assert!(
            first.contains("event: reset\n") && first.contains("data: {}\n"),
            "`{first}` after a Last-Event-ID"
        );
    } else {
        assert!(first.contains("event: note.updated\n"), "`{first}`");
    }
}

/// A `GET` of `path?query` with the header, or `None` when the input cannot be a
/// request: a query that is no URI, a header value HTTP refuses.
fn request(path: &str, last_event_id: Option<&[u8]>, query: &str) -> Option<Request<HttpBody>> {
    let uri: Uri = if query.is_empty() {
        path.parse().ok()?
    } else {
        format!("{path}?{query}").parse().ok()?
    };
    let mut request = Request::get(uri).header(AUTHORIZATION, "Bearer ada");
    if let Some(raw) = last_event_id {
        request = request.header("last-event-id", HeaderValue::from_bytes(raw).ok()?);
    }
    request.body(HttpBody::empty()).ok()
}

#[derive(Clone, Serialize, Deserialize)]
struct Doc {
    id: String,
}

impl Aggregate for Doc {
    type Id = String;
    const KIND: &'static str = "doc";

    fn id(&self) -> String {
        self.id.clone()
    }
}

/// Everyone is the user their bearer token names.
struct Anyone;

#[async_trait]
impl Authenticator for Anyone {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        Ok(Principal::builder(credentials.secret().unwrap_or_default()).build())
    }
}

/// Everything is allowed: the target is about reading versions, not policies.
struct Allow;

#[async_trait]
impl Authorizer for Allow {
    async fn authorize(&self, _: &Principal, _: &AccessRequest) -> Result<(), AuthorizationError> {
        Ok(())
    }
}

fn adapter(routes: Routes) -> Router {
    RestAdapter::new("fuzzing")
        .expect("an adapter name")
        .mount(routes)
        .expect("the routes mount")
        .layer(Authorization::new(Arc::new(Allow)))
        .layer(Authentication::required(Arc::new(Anyone)))
        .into_router()
        .layer(Extension(StreamRuntime::new(
            StreamLimits::default(),
            Duration::from_secs(3600),
        )))
}

/// Opens the stream, then publishes the next patch, and reads up to the first event.
async fn open_changes(request: Request<HttpBody>) -> (StatusCode, Option<String>) {
    let feed = MemoryFeed::new();
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());
    let live = LiveResource::<Doc>::of("id", |id: String, _| async move {
        Ok((Version::new(CURRENT), Resource::new("Doc", id)))
    })
    .feed(shared);
    let router = adapter(Routes::new("docs").changes("/docs/{id}/changes", live));
    let next = serde_json::json!({
        "id": "d-1",
        "version": CURRENT + 1,
        "changes": [{ "op": "replace", "path": "/title", "value": "next" }],
    });
    let event = EventEnvelope::new("doc.updated", next.to_string().into_bytes())
        .with_resource(Some("d-1".to_string()));
    first_event(router, request, || feed.publish(&event)).await
}

/// Opens the stream, then publishes an event, and reads up to the first event.
async fn open_events(request: Request<HttpBody>) -> (StatusCode, Option<String>) {
    let feed = MemoryFeed::new();
    let shared: Arc<dyn EventFeed> = Arc::new(feed.clone());
    let stream = EventStream::of(["note.updated"]).unscoped().feed(shared);
    let router = adapter(Routes::new("notes").events("/notes/events", stream));
    let event = EventEnvelope::new("note.updated", br#"{"id":"n-1"}"#.to_vec())
        .with_resource(Some("n-1".to_string()));
    first_event(router, request, || feed.publish(&event)).await
}

/// The response's status, and for a stream its first event once `publish` ran (the
/// stream is subscribed by the time the response arrives); a refusal's body otherwise.
async fn first_event(
    router: Router,
    request: Request<HttpBody>,
    publish: impl FnOnce(),
) -> (StatusCode, Option<String>) {
    let response = match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    if status != StatusCode::OK {
        let body = to_bytes(response.into_body(), usize::MAX).await.ok();
        return (
            status,
            body.map(|b| String::from_utf8_lossy(&b).into_owned()),
        );
    }
    publish();
    let mut body = response.into_body().into_data_stream();
    let mut text = String::new();
    while !text.contains("\n\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("an event within 5 s");
        let Some(Ok(chunk)) = chunk else { break };
        text.push_str(&String::from_utf8_lossy(&chunk));
        // Heartbeat comments are not events.
        while text.starts_with(':') {
            match text.find('\n') {
                Some(end) => text.drain(..=end),
                None => break,
            };
        }
    }
    (status, Some(text))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A version as clients send one, decorated or not, or a value that is none.
    fn raw_version() -> impl Strategy<Value = String> {
        let number = prop_oneof![
            2 => Just(CURRENT),
            1 => Just(CURRENT + 1),
            2 => any::<u64>(),
        ];
        prop_oneof![
            4 => (number, prop::sample::select(vec!["{}", "\"{}\"", "W/\"{}\"", " {} ", "\t\"{}\"\t", "+{}", "0{}", "-{}", "{}.0", "\"{}", "W/{}"]))
                .prop_map(|(n, shape)| shape.replace("{}", &n.to_string())),
            1 => "[0-9]{19,22}",
            1 => any::<String>(),
            1 => "[ -~]{0,12}",
        ]
    }

    fn header() -> impl Strategy<Value = Option<Vec<u8>>> {
        prop_oneof![
            2 => Just(None),
            4 => raw_version().prop_map(|v| Some(v.into_bytes())),
            1 => prop::collection::vec(any::<u8>(), 0..12).prop_map(Some),
        ]
    }

    /// A query with `since` (once, twice, or not), and other parameters.
    fn query() -> impl Strategy<Value = String> {
        let param = prop_oneof![
            4 => raw_version().prop_map(|v| ("since".to_string(), v)),
            1 => ("[a-z]{1,5}", raw_version()),
        ];
        prop_oneof![
            4 => prop::collection::vec(param, 0..3).prop_map(|params| {
                form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(params)
                    .finish()
            }),
            1 => "[a-z=&%0-9\"+ ]{0,16}",
        ]
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(128))]

        #[test]
        fn a_live_resource_reads_any_version_its_client_sends(
            last_event_id in header(),
            query in query(),
        ) {
            changes(last_event_id.as_deref(), &query);
        }

        #[test]
        fn an_event_stream_resets_after_any_last_event_id(last_event_id in header()) {
            events(last_event_id.as_deref());
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        changes(None, "");
        changes(None, "since=7");
        changes(None, "since=%227%22");
        changes(None, "since=seven");
        // `#` starts a fragment: the route sees `since`, an empty version (nightly fuzz).
        changes(None, "since#");
        changes(Some(b"7"), "since=seven");
        changes(Some(b"W/\"7\""), "");
        changes(Some(b"seven"), "");
        events(None);
        events(Some(b"42"));
        events(Some(b""));
    }
}
