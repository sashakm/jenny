//! `Body`, end to end: what it reads by `Content-Type`, what it writes by `Accept`, and
//! that failures stay problems in JSON (ADR-021). Routes are mounted on a real adapter,
//! since negotiation comes from the layer a `Routes` group installs.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body as HttpBody, to_bytes};
use axum::extract::DefaultBodyLimit;
use jenny_core::domain::{AuthenticationError, Credentials, Principal};
use jenny_core::port::Version;
use jenny_core::port::outbound::Authenticator;
use jenny_rest::security::Authentication;
use jenny_rest::{ApiResult, Body, Problem, RestAdapter, Routes, StatusCode, Versioned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A body in both encodings, as `#[derive(Dto)]` makes one with `protobuf`.
#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
struct Note {
    #[prost(string, tag = "1")]
    title: String,
    #[serde(default)]
    #[prost(uint32, tag = "2")]
    stars: u32,
}

fn note(title: &str, stars: u32) -> Note {
    Note {
        title: title.into(),
        stars,
    }
}

async fn echo(Body(note): Body<Note>) -> Body<Note> {
    Body(note)
}

async fn fetch() -> ApiResult<Versioned<Body<Note>>> {
    Ok(Versioned::new(Version::new(3), Body(note("Shopping", 2))))
}

async fn missing() -> ApiResult<Body<Note>> {
    Err(Problem::not_found())
}

fn adapter(routes: Routes) -> Router {
    RestAdapter::new("my-notes")
        .unwrap()
        .at("/")
        .mount(routes)
        .unwrap()
        .into_router()
}

fn service() -> Router {
    adapter(
        Routes::new("notes")
            .post("/notes", echo)
            .get("/notes/1", fetch)
            .get("/notes/2", missing)
            .post("/small", echo)
            .layer(DefaultBodyLimit::max(64)),
    )
}

struct Reply {
    status: StatusCode,
    headers: http::HeaderMap,
    bytes: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }

    fn content_type(&self) -> &str {
        self.headers
            .get("content-type")
            .map_or("", |v| v.to_str().unwrap())
    }

    fn varies_by_accept(&self) -> bool {
        self.headers
            .get_all("vary")
            .iter()
            .any(|v| v.to_str().unwrap().eq_ignore_ascii_case("accept"))
    }
}

async fn send(router: &Router, request: http::Request<HttpBody>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        bytes,
    }
}

fn post(
    path: &str,
    content_type: Option<&str>,
    body: impl Into<HttpBody>,
) -> http::Request<HttpBody> {
    let mut request = http::Request::post(path);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    request.body(body.into()).unwrap()
}

fn get(path: &str, accept: Option<&str>) -> http::Request<HttpBody> {
    let mut request = http::Request::get(path);
    if let Some(accept) = accept {
        request = request.header("accept", accept);
    }
    request.body(HttpBody::empty()).unwrap()
}

// --- JSON, as `Json` did it ------------------------------------------------------------

#[tokio::test]
async fn a_valid_json_body_round_trips() {
    for content_type in [
        "application/json",
        "application/json; charset=utf-8",
        "application/vnd.notes+json",
    ] {
        let reply = send(
            &service(),
            post("/notes", Some(content_type), r#"{"title":"hi","stars":4}"#),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{content_type}");
        assert_eq!(reply.content_type(), "application/json");
        assert_eq!(reply.json(), json!({"title": "hi", "stars": 4}));
        assert!(reply.varies_by_accept());
    }
}

#[tokio::test]
async fn every_json_declaration_of_the_rule_is_read_as_json() {
    // RFC 9110: `parameters = *( OWS ";" OWS [ parameter ] )`, and `Body`'s rule takes
    // any `application/…+json`. `Body` decides the encoding once; nothing checks the
    // header again (#252).
    for content_type in [
        "application/json ; charset=utf-8",
        "application/json\t;charset=utf-8",
        "application/problem+json ; a=b",
        "Application/JSON ;",
        "application/+json",
    ] {
        let reply = send(
            &service(),
            post("/notes", Some(content_type), r#"{"title":"hi","stars":4}"#),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{content_type}");
        assert_eq!(reply.json(), json!({"title": "hi", "stars": 4}));
    }
}

#[tokio::test]
async fn a_malformed_json_body_is_rejected_as_a_problem() {
    for body in ["{ not json", r#"{"stars": 1}"#] {
        let reply = send(&service(), post("/notes", Some("application/json"), body)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.json()["type"], "urn:jenny:problem:invalid");
        assert!(reply.json()["detail"].is_string());
    }
}

#[tokio::test]
async fn no_content_type_and_no_body_is_the_bad_request_it_always_was() {
    let reply = send(&service(), post("/notes", None, HttpBody::empty())).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["type"], "urn:jenny:problem:invalid");
    assert_eq!(
        reply.json()["detail"],
        "Expected request with `Content-Type: application/json`"
    );
}

#[tokio::test]
async fn a_body_of_another_or_no_type_is_unsupported() {
    for (content_type, body) in [
        (Some("text/plain"), "hello"),
        (Some("text/json"), r#"{"title":"hi"}"#),
        (Some("not a media type"), "x"),
        (None, r#"{"title":"hi"}"#),
    ] {
        let reply = send(&service(), post("/notes", content_type, body)).await;
        assert_eq!(
            reply.status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{content_type:?}"
        );
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(
            reply.json()["type"],
            "urn:jenny:problem:unsupported-media-type"
        );
    }
}

#[tokio::test]
async fn a_body_too_large_is_413_in_either_encoding() {
    let big = "x".repeat(100);
    let json_body = json!({ "title": big }).to_string();
    let reply = send(
        &service(),
        post("/small", Some("application/json"), json_body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.json()["type"], "urn:jenny:problem:payload-too-large");

    // Without the feature the protobuf type is refused before the body is read.
    let reply = send(
        &service(),
        post(
            "/small",
            Some("application/protobuf"),
            prost::Message::encode_to_vec(&note(&big, 1)),
        ),
    )
    .await;
    #[cfg(feature = "protobuf")]
    {
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(reply.json()["type"], "urn:jenny:problem:payload-too-large");
    }
    #[cfg(not(feature = "protobuf"))]
    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// --- Accept ----------------------------------------------------------------------------

#[tokio::test]
async fn json_is_what_no_preference_gets() {
    for accept in [
        None,
        Some("*/*"),
        Some("application/*"),
        Some("application/json"),
        Some("text/html;q=0.9, application/json"),
    ] {
        let reply = send(&service(), get("/notes/1", accept)).await;
        assert_eq!(reply.status, StatusCode::OK, "{accept:?}");
        assert_eq!(reply.content_type(), "application/json", "{accept:?}");
        assert_eq!(reply.json(), json!({"title": "Shopping", "stars": 2}));
        assert!(reply.varies_by_accept(), "{accept:?}");
    }
}

#[tokio::test]
async fn an_accept_that_allows_nothing_offered_is_406_in_json() {
    for accept in [
        "text/html",
        "application/json;q=0",
        "application/xml, text/*",
    ] {
        let reply = send(&service(), get("/notes/1", Some(accept))).await;
        assert_eq!(reply.status, StatusCode::NOT_ACCEPTABLE, "{accept}");
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.json()["type"], "urn:jenny:problem:not-acceptable");
        assert!(reply.varies_by_accept());
        // A failure is not a representation, so it carries no tag.
        assert!(reply.headers.get("etag").is_none());
    }
}

/// A handler that wraps its body in a status and headers does not dress up the 406.
#[tokio::test]
async fn a_406_replaces_the_status_and_headers_around_the_body() {
    let router = adapter(Routes::new("notes").get("/notes/1", || async {
        (
            StatusCode::CREATED,
            [("location", "/notes/1")],
            Body(note("Shopping", 2)),
        )
    }));
    let reply = send(&router, get("/notes/1", Some("text/html"))).await;
    assert_eq!(reply.status, StatusCode::NOT_ACCEPTABLE);
    assert_eq!(reply.content_type(), "application/problem+json");
    assert_eq!(reply.json()["status"], 406);
    assert!(reply.headers.get("location").is_none());
    assert!(reply.varies_by_accept());

    let reply = send(&router, get("/notes/1", None)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(reply.headers["location"], "/notes/1");
}

/// A write has happened by the time its body is encoded, so a 406 would mislead the
/// client into repeating it: an unsafe method answers JSON instead.
#[tokio::test]
async fn an_unsafe_method_answers_json_rather_than_406() {
    let mut request = post("/notes", Some("application/json"), r#"{"title":"hi"}"#);
    request
        .headers_mut()
        .insert("accept", http::HeaderValue::from_static("text/html"));
    let reply = send(&service(), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type(), "application/json");
    assert_eq!(reply.json()["title"], "hi");
}

#[tokio::test]
async fn a_problem_is_json_whatever_accept_says() {
    for accept in ["application/protobuf", "text/html"] {
        let reply = send(&service(), get("/notes/2", Some(accept))).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{accept}");
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.json()["type"], "urn:jenny:problem:not-found");
    }
}

/// Authentication refuses before the handler runs: a 401, and a 503 with `Retry-After`
/// when the identity provider is down, are problems in JSON however the client asked.
#[tokio::test]
async fn authentication_refusals_are_json_whatever_accept_says() {
    struct Refusing(AuthenticationError);

    #[async_trait::async_trait]
    impl Authenticator for Refusing {
        async fn authenticate(&self, _: &Credentials) -> Result<Principal, AuthenticationError> {
            Err(self.0.clone())
        }
    }

    for (error, status) in [
        (
            AuthenticationError::unauthenticated("unknown key"),
            StatusCode::UNAUTHORIZED,
        ),
        (
            AuthenticationError::unavailable("idp down", Duration::from_secs(7)),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let router = RestAdapter::new("my-notes")
            .unwrap()
            .at("/")
            .mount(Routes::new("notes").get("/notes/1", fetch))
            .unwrap()
            .layer(Authentication::required(Arc::new(Refusing(error))))
            .into_router();
        let request = http::Request::get("/notes/1")
            .header("accept", "application/protobuf")
            .header("authorization", "Bearer x")
            .body(HttpBody::empty())
            .unwrap();
        let reply = send(&router, request).await;
        assert_eq!(reply.status, status);
        assert_eq!(reply.content_type(), "application/problem+json");
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(reply.headers["retry-after"], "7");
        }
    }
}

#[tokio::test]
async fn a_versioned_body_keeps_its_etag() {
    let reply = send(&service(), get("/notes/1", None)).await;
    assert_eq!(reply.headers["etag"], r#""3""#);

    #[cfg(feature = "protobuf")]
    {
        let reply = send(&service(), get("/notes/1", Some("application/protobuf"))).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.content_type(), "application/protobuf");
        assert_eq!(reply.headers["etag"], r#""3""#);
    }
}

/// Outside a `Routes` group there is no `Accept` to go by, so a `Body` is JSON.
#[tokio::test]
async fn outside_a_group_a_body_is_json() {
    let router = Router::new().route("/", axum::routing::get(fetch));
    let reply = send(&router, get("/", Some("application/protobuf"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type(), "application/json");
    assert_eq!(reply.headers["etag"], r#""3""#);
}

// --- protobuf ----------------------------------------------------------------------------

#[cfg(not(feature = "protobuf"))]
#[tokio::test]
async fn without_the_feature_protobuf_is_neither_read_nor_written() {
    for content_type in ["application/protobuf", "application/x-protobuf"] {
        let reply = send(
            &service(),
            post(
                "/notes",
                Some(content_type),
                prost::Message::encode_to_vec(&note("hi", 1)),
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(reply.content_type(), "application/problem+json");
    }

    let reply = send(&service(), get("/notes/1", Some("application/protobuf"))).await;
    assert_eq!(reply.status, StatusCode::NOT_ACCEPTABLE);
}

#[cfg(feature = "protobuf")]
mod protobuf {
    use super::*;
    use prost::Message;

    fn request(content_type: &str, body: Vec<u8>, accept: Option<&str>) -> http::Request<HttpBody> {
        let mut request = http::Request::post("/notes").header("content-type", content_type);
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        request.body(HttpBody::from(body)).unwrap()
    }

    #[tokio::test]
    async fn protobuf_in_and_json_out() {
        for content_type in ["application/protobuf", "application/x-protobuf"] {
            let reply = send(
                &service(),
                request(content_type, note("hi", 4).encode_to_vec(), None),
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK, "{content_type}");
            assert_eq!(reply.content_type(), "application/json");
            assert_eq!(reply.json(), json!({"title": "hi", "stars": 4}));
        }
    }

    #[tokio::test]
    async fn json_in_and_protobuf_out() {
        for accept in ["application/protobuf", "application/x-protobuf"] {
            let reply = send(
                &service(),
                request(
                    "application/json",
                    br#"{"title":"hi","stars":4}"#.to_vec(),
                    Some(accept),
                ),
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK);
            assert_eq!(reply.content_type(), "application/protobuf");
            assert!(reply.varies_by_accept());
            assert_eq!(Note::decode(&reply.bytes[..]).unwrap(), note("hi", 4));
        }
    }

    #[tokio::test]
    async fn protobuf_in_and_out() {
        let reply = send(
            &service(),
            request(
                "application/protobuf",
                note("hi", 4).encode_to_vec(),
                Some("application/protobuf"),
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.content_type(), "application/protobuf");
        assert_eq!(Note::decode(&reply.bytes[..]).unwrap(), note("hi", 4));
    }

    #[tokio::test]
    async fn an_undecodable_body_is_a_bad_request() {
        let reply = send(
            &service(),
            request("application/protobuf", vec![0x0a, 0x7f, b'x'], None),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.content_type(), "application/problem+json");
        assert_eq!(reply.json()["type"], "urn:jenny:problem:invalid");
    }

    #[tokio::test]
    async fn quality_decides_and_a_tie_is_json() {
        for (accept, expected) in [
            (
                "application/json;q=0.5, application/protobuf",
                "application/protobuf",
            ),
            (
                "application/protobuf;q=0.5, application/json",
                "application/json",
            ),
            ("application/protobuf, application/json", "application/json"),
            ("*/*;q=0.1, application/protobuf", "application/protobuf"),
            ("*/*, application/json;q=0", "application/protobuf"),
        ] {
            let reply = send(&service(), get("/notes/1", Some(accept))).await;
            assert_eq!(reply.status, StatusCode::OK, "{accept}");
            assert_eq!(reply.content_type(), expected, "{accept}");
            assert!(reply.varies_by_accept(), "{accept}");
        }
    }
}
