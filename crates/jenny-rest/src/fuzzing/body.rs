//! [`Body`] decoding (ADR-021): JSON, and with `protobuf` `application/protobuf`, over
//! any bytes into a DTO.

use axum::Router;
use axum::body::{Body as HttpBody, to_bytes};
use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use http::header::CONTENT_TYPE;
use http::{HeaderValue, Method, Request, StatusCode};
use tower::ServiceExt;

use super::{Note, assert_client_status, block_on};
use crate::body::Body;

/// The body limit the target's route has.
pub const LIMIT: usize = 256;

/// `bytes` posted with `content_type` to a handler that reads a [`Note`] through
/// [`Body`] and echoes it, as `Body`'s documentation describes it:
///
/// - never a 5xx: `200`, `400`, `413` or `415`;
/// - for a `Content-Type` in RFC 9110's grammar, the encoding comes from its type and
///   subtype alone, whatever their case and parameters: `application/json` and any
///   `application/…+json` are JSON, `application/protobuf` and `application/x-protobuf`
///   protobuf (else `415` without the feature), anything else `415`, and none `400`
///   for an empty body, `415` (or `413`) for another;
/// - in an encoding the route reads, `413` exactly when the bytes are over the limit,
///   and otherwise `200` exactly when they decode into a `Note`, echoing that `Note`.
///   `Body` validates nothing, so a note that breaks [`Note`]'s rules is accepted too;
/// - a header outside the grammar is only held to the statuses, and a `200` to
///   echoing what the bytes decode to in JSON or protobuf.
pub fn body(content_type: Option<&str>, bytes: &[u8]) {
    let header = match content_type.map(HeaderValue::from_str) {
        Some(Err(_)) => return,
        Some(Ok(value)) => Some(value),
        None => None,
    };
    let (status, answer) = block_on(post_note(header, bytes.to_vec()));
    assert_client_status(
        status,
        &[
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::PAYLOAD_TOO_LARGE,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ],
    );
    let over = bytes.len() > LIMIT;
    let echoed = || -> Note { serde_json::from_slice(&answer).expect("the handler's echo") };

    match content_type.map(declared) {
        None if bytes.is_empty() => assert_eq!(status, StatusCode::BAD_REQUEST),
        None if over => assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE),
        None => assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE),
        Some(Declared::Other) => assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE),
        Some(Declared::Protobuf) if !cfg!(feature = "protobuf") => {
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE)
        }
        Some(Declared::Unparsed) => {
            if status == StatusCode::OK {
                let accepted = Some(echoed());
                assert!(
                    accepted == decode_json(bytes) || accepted == decode_protobuf(bytes),
                    "accepted a note the bytes are not"
                );
            }
        }
        Some(encoding @ (Declared::Json | Declared::Protobuf)) => {
            let decoded = match encoding {
                Declared::Json => decode_json(bytes),
                _ => decode_protobuf(bytes),
            };
            let expected = match (&decoded, over) {
                (_, true) => StatusCode::PAYLOAD_TOO_LARGE,
                (Some(_), false) => StatusCode::OK,
                (None, false) => StatusCode::BAD_REQUEST,
            };
            // Known gap, #252 (fixed by #253): `axum::Json` checks a JSON header again
            // and refuses these forms the rule reads as JSON with `400`, before the
            // body is read. Remove once #253 is merged.
            let known_gap = encoding == Declared::Json
                && status == StatusCode::BAD_REQUEST
                && content_type.is_some_and(refused_by_axum);
            if !known_gap {
                assert_eq!(status, expected, "{encoding:?}, {} bytes", bytes.len());
            }
            if status == StatusCode::OK {
                assert!(
                    Some(echoed()) == decoded,
                    "accepted another note than the bytes"
                );
            }
        }
    }
}

/// The JSON declarations of #252: whitespace before the parameters, or an empty name
/// before `+json`.
fn refused_by_axum(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default();
    content_type.contains(';') && essence.ends_with([' ', '\t'])
        || essence
            .trim_end_matches([' ', '\t'])
            .split_once('/')
            .is_some_and(|(_, subtype)| subtype.eq_ignore_ascii_case("+json"))
}

fn decode_json(bytes: &[u8]) -> Option<Note> {
    serde_json::from_slice(bytes).ok()
}

fn decode_protobuf(bytes: &[u8]) -> Option<Note> {
    <Note as prost::Message>::decode(bytes).ok()
}

/// What a `Content-Type` declares, by `Body`'s documented rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Declared {
    Json,
    Protobuf,
    Other,
    /// Not a media type in RFC 9110's grammar: nothing is asserted about its encoding.
    Unparsed,
}

/// RFC 9110 §8.3.1: `type "/" subtype *( OWS ";" OWS parameter )`, type and subtype
/// tokens, matched case-insensitively. Parameters (empty ones allowed) are not read,
/// so anything after the first `;` counts as them.
fn declared(content_type: &str) -> Declared {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    let essence = match content_type.split_once(';') {
        Some((essence, _)) => essence.trim_end_matches([' ', '\t']),
        None => content_type,
    };
    let Some((kind, subtype)) = essence.split_once('/') else {
        return Declared::Unparsed;
    };
    if !token(kind) || !token(subtype) {
        return Declared::Unparsed;
    }
    let (kind, subtype) = (kind.to_ascii_lowercase(), subtype.to_ascii_lowercase());
    match (kind.as_str(), subtype.as_str()) {
        ("application", "json") => Declared::Json,
        ("application", sub) if sub.ends_with("+json") => Declared::Json,
        ("application", "protobuf" | "x-protobuf") => Declared::Protobuf,
        _ => Declared::Other,
    }
}

async fn post_note(content_type: Option<HeaderValue>, bytes: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let router = Router::new()
        .route(
            "/notes",
            post(|Body(note): Body<Note>| async move { axum::Json(note) }),
        )
        .layer(DefaultBodyLimit::max(LIMIT));
    let mut request = Request::builder().method(Method::POST).uri("/notes");
    if let Some(value) = content_type {
        request = request.header(CONTENT_TYPE, value);
    }
    let request = request.body(HttpBody::from(bytes)).expect("a request");
    let response = match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body in memory");
    (status, body.to_vec())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::fuzzing::strategy::{json, text};

    /// Content types: the ones `Body` reads in every spelling the rule allows, others
    /// close to them, malformed ones, and none.
    fn content_type() -> impl Strategy<Value = Option<String>> {
        let essence = prop::sample::select(vec![
            "application/json",
            "Application/JSON",
            "APPLICATION/PROBLEM+JSON",
            "application/vnd.jenny.note+json",
            "application/protobuf",
            "application/x-protobuf",
            "Application/Protobuf",
            "application/+json",
            "application/jsonx",
            "application/json+x",
            "text/json",
            "text/plain",
            "application/x-www-form-urlencoded",
            "application/",
            "/json",
            "application json",
            "application/ json",
        ]);
        let parameters = prop::sample::select(vec![
            "",
            "; charset=utf-8",
            ";charset=UTF-8",
            " ; q=1",
            "\t;a=b;c=\"d;e\"",
            ";",
            "; ",
        ]);
        prop_oneof![
            4 => (essence, parameters).prop_map(|(e, p)| Some(format!("{e}{p}"))),
            1 => Just(None),
            1 => "[a-zA-Z/+;= \t-]{0,24}".prop_map(Some),
        ]
    }

    /// Bytes: notes in JSON or protobuf, valid or not, cut, with a byte changed, longer
    /// than the limit, and noise.
    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        let note = || {
            (text(), prop::collection::vec(text(), 0..10), 0u32..8).prop_map(
                |(title, tags, priority)| Note {
                    title,
                    tags,
                    priority,
                },
            )
        };
        prop_oneof![
            3 => note().prop_map(|n| serde_json::to_vec(&n).unwrap()),
            3 => note().prop_map(|n| prost::Message::encode_to_vec(&n)),
            1 => (note(), any::<prop::sample::Index>(), any::<u8>()).prop_map(|(n, at, byte)| {
                let mut bytes = prost::Message::encode_to_vec(&n);
                if !bytes.is_empty() {
                    let i = at.index(bytes.len());
                    bytes[i] = byte;
                }
                bytes
            }),
            1 => json().prop_map(|v| serde_json::to_vec(&json!({ "title": v })).unwrap()),
            1 => json().prop_map(|v| serde_json::to_vec(&v).unwrap()),
            1 => prop::collection::vec(any::<u8>(), 0..64),
            1 => prop::collection::vec(any::<u8>(), LIMIT - 4..LIMIT + 4),
        ]
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn any_body_decodes_into_a_valid_note_or_is_refused(
            content_type in content_type(),
            bytes in bytes(),
        ) {
            body(content_type.as_deref(), &bytes);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        body(Some("application/json"), br#"{"title":"milk"}"#);
        body(Some("application/json"), br#"{"title":""}"#);
        body(
            Some("APPLICATION/merge-patch+JSON; charset=utf-8"),
            br#"{"title":"milk"}"#,
        );
        body(Some("application/json"), b"{");
        body(Some("text/plain"), b"milk");
        body(None, b"");
        body(None, b"milk");
        body(
            Some("application/protobuf"),
            &[0x0a, 0x04, b'm', b'i', b'l', b'k'],
        );
        body(Some("application/json"), &[b' '; LIMIT + 1]);
    }

    #[test]
    fn the_rule_reads_type_and_subtype_alone() {
        assert_eq!(
            declared("Application/Problem+JSON;charset=x"),
            Declared::Json
        );
        assert_eq!(declared("application/x-protobuf"), Declared::Protobuf);
        assert_eq!(declared("application/jsonx"), Declared::Other);
        assert_eq!(declared("application/+json"), Declared::Json);
        assert_eq!(declared("application/ json"), Declared::Unparsed);
        assert_eq!(declared("application/json ;"), Declared::Json);
        assert_eq!(declared(" application/json"), Declared::Unparsed);
    }
}
