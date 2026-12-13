//! The derived `PATCH` ([`crate::patch`], ADR-014), through the routes: a resource whose
//! `GET` returns fields its `PUT` body ignores (top-level and nested, inside an
//! `Option` object, and an `id` on each element of an array of objects), read through
//! [`Body`](crate::Body), and the same resource with a `PUT` that reads everything.
//!
//! The expected outcome comes from the representation before and after the patch
//! alone: the changed paths from `json_patch::diff`, and the fields the `PUT` ignores
//! from its body type's declared fields, read by a restatement of serde's rules
//! ([`Shape`]), never from [`PatchedPaths`](crate::patch::PatchedPaths).

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body as HttpBody, to_bytes};
use axum::extract::State;
use axum::response::IntoResponse;
use http::header::{CONTENT_TYPE, ETAG};
use http::{HeaderValue, Method, Request, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::{assert_client_status, block_on};
use crate::body::Body;
use crate::patch::JSON_PATCH_CONTENT_TYPE;
use crate::{RestAdapter, Routes};

/// What the strict resource's `PUT` reads: no `id`, `archived`, `author.id`,
/// `meta.etag` or `items[].id`. A protobuf message too, as `#[derive(Dto)]` makes one.
#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct NoteBody {
    #[prost(string, tag = "1")]
    pub title: String,
    #[serde(default)]
    #[prost(string, repeated, tag = "2")]
    pub tags: Vec<String>,
    #[serde(default)]
    #[prost(uint32, tag = "3")]
    pub priority: u32,
    #[prost(message, optional, tag = "4")]
    pub author: Option<Author>,
    #[prost(message, optional, tag = "5")]
    pub meta: Option<Meta>,
    #[serde(default)]
    #[prost(message, repeated, tag = "6")]
    pub items: Vec<Item>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct Author {
    #[prost(string, tag = "1")]
    pub name: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct Meta {
    #[prost(string, tag = "1")]
    pub note: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct Item {
    #[prost(string, tag = "1")]
    pub text: String,
}

/// What the other resource's `PUT` reads: the whole representation.
#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct NoteFull {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(bool, tag = "2")]
    pub archived: bool,
    #[prost(string, tag = "3")]
    pub title: String,
    #[serde(default)]
    #[prost(string, repeated, tag = "4")]
    pub tags: Vec<String>,
    #[serde(default)]
    #[prost(uint32, tag = "5")]
    pub priority: u32,
    #[prost(message, optional, tag = "6")]
    pub author: Option<AuthorFull>,
    #[prost(message, optional, tag = "7")]
    pub meta: Option<MetaFull>,
    #[serde(default)]
    #[prost(message, repeated, tag = "8")]
    pub items: Vec<ItemFull>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct AuthorFull {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct MetaFull {
    #[prost(string, tag = "1")]
    pub etag: String,
    #[prost(string, tag = "2")]
    pub note: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct ItemFull {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub text: String,
}

/// Which `PUT` the resource has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Put {
    /// Reads [`NoteBody`]: the representation's server-owned fields are ignored.
    Strict,
    /// Reads [`NoteFull`]: nothing is ignored.
    Everything,
}

/// The strict resource's state: what its `PUT` stored, and the version.
#[derive(Clone, Debug)]
struct Stored {
    version: u64,
    note: Value,
}

/// The representation the strict resource's `GET` returns for `note`: the server-owned
/// fields added (`id`, `archived`, `author.id`, `meta.etag`, `items[k].id`).
fn representation(note: &NoteBody) -> Value {
    json!({
        "id": "n-1",
        "archived": false,
        "title": note.title,
        "tags": note.tags,
        "priority": note.priority,
        "author": note.author.as_ref().map(|a| json!({ "id": "a-1", "name": a.name })),
        "meta": note.meta.as_ref().map(|m| json!({ "etag": "e-1", "note": m.note })),
        "items": note.items.iter().enumerate()
            .map(|(k, item)| json!({ "id": format!("i{k}"), "text": item.text }))
            .collect::<Vec<_>>(),
    })
}

/// `patch` sent with `content_type` to a resource holding `initial` (a [`NoteBody`]),
/// whose `PUT` is `put`:
///
/// - never a panic, never a 5xx;
/// - a body that is not `application/json-patch+json` (type and subtype in any case,
///   parameters ignored) is `415` with `Accept-Patch`; one that is not an RFC 6902
///   document is `400`; an operation that does not resolve is `422`; a failed `test`
///   is `409`;
/// - otherwise the outcome is decided from the representation before and after the
///   patch: `422` when the root changed its kind of JSON value, or when a changed path
///   is, contains or lies inside a field the `PUT` ignores before or after it; `400`
///   when the result is no body the `PUT` reads; else `2xx`;
/// - a `2xx` is never a silent no-op: the next `GET`, read as the `PUT` reads it, is
///   the patched document read that way (a field read with a default that the patch
///   removed comes back with the default);
/// - a refused patch writes nothing, and leaves no trace of an operation that failed:
///   the next `GET` and its `ETag` are as before.
pub fn patch(put: Put, initial: &Value, content_type: Option<&str>, patch: &[u8]) {
    let Ok(note) = serde_json::from_value::<NoteBody>(initial.clone()) else {
        return;
    };
    let header = match content_type.map(HeaderValue::from_str) {
        Some(Err(_)) => return,
        Some(Ok(value)) => Some(value),
        None => None,
    };
    block_on(async {
        let router = resource(put, &note);
        let (_, etag, before) = get(&router).await;
        let (status, headers) = send(&router, header, patch.to_vec()).await;
        assert_client_status(
            status,
            &[
                StatusCode::OK,
                StatusCode::NO_CONTENT,
                StatusCode::BAD_REQUEST,
                StatusCode::CONFLICT,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                StatusCode::UNPROCESSABLE_ENTITY,
            ],
        );
        let (_, etag_after, after_get) = get(&router).await;

        let expected = expected(put, &before, content_type, patch);
        let succeeded = status.is_success();
        assert_eq!(
            Outcome::of(status),
            expected.as_ref().map_or(Outcome::Success, |(o, _)| *o),
            "{}: {expected:?}",
            String::from_utf8_lossy(patch)
        );
        if status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
            assert_eq!(
                headers.get("accept-patch").and_then(|v| v.to_str().ok()),
                Some(JSON_PATCH_CONTENT_TYPE)
            );
        }
        if !succeeded {
            assert_eq!(after_get, before, "a refused patch changed the resource");
            assert_eq!(etag_after, etag, "a refused patch wrote a version");
            return;
        }
        let patched = applied(&before, patch).expect("a patch that succeeded applies");
        let shape = put.shape();
        assert_eq!(
            shape.read(&after_get),
            shape.read(&patched),
            "the next GET is not the patched document"
        );
    });
}

/// What became of a patch, by status class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Success,
    Status(StatusCode),
}

impl Outcome {
    fn of(status: StatusCode) -> Self {
        if status.is_success() {
            Self::Success
        } else {
            Self::Status(status)
        }
    }
}

/// The refusal the documented rules predict, with why; `None` for success.
fn expected(
    put: Put,
    before: &Value,
    content_type: Option<&str>,
    body: &[u8],
) -> Option<(Outcome, String)> {
    let refuse = |status, why: &str| Some((Outcome::Status(status), why.to_string()));
    let is_json_patch = content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case(JSON_PATCH_CONTENT_TYPE));
    if !is_json_patch {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "not a JSON Patch");
    }
    let Ok(operations) = serde_json::from_slice::<json_patch::Patch>(body) else {
        return refuse(StatusCode::BAD_REQUEST, "not an RFC 6902 document");
    };
    let mut after = before.clone();
    if let Err(e) = json_patch::patch_unsafe(&mut after, &operations) {
        return match e.kind {
            json_patch::PatchErrorKind::TestFailed => refuse(StatusCode::CONFLICT, "a test failed"),
            _ => refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "an operation does not resolve",
            ),
        };
    }
    if std::mem::discriminant(before) != std::mem::discriminant(&after) {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "the root changed kind");
    }
    let shape = put.shape();
    if shape.read(&after).is_none() {
        return refuse(StatusCode::BAD_REQUEST, "no body the PUT reads");
    }
    let mut ignored = Vec::new();
    shape.ignored(before, "", &mut ignored);
    shape.ignored(&after, "", &mut ignored);
    for change in json_patch::diff(before, &after).iter() {
        let changed = change.path().to_string();
        if let Some(field) = ignored.iter().find(|ignored| collides(&changed, ignored)) {
            return Some((
                Outcome::Status(StatusCode::UNPROCESSABLE_ENTITY),
                format!("`{changed}` collides with the ignored `{field}`"),
            ));
        }
    }
    None
}

/// The same path, one inside the other, or one containing it.
fn collides(changed: &str, ignored: &str) -> bool {
    changed == ignored
        || changed.starts_with(&format!("{ignored}/"))
        || ignored.starts_with(&format!("{changed}/"))
}

/// `before` patched, on a copy.
fn applied(before: &Value, body: &[u8]) -> Option<Value> {
    let operations: json_patch::Patch = serde_json::from_slice(body).ok()?;
    let mut after = before.clone();
    json_patch::patch_unsafe(&mut after, &operations).ok()?;
    Some(after)
}

/// A body type's declared fields, as serde reads JSON into it.
#[derive(Clone, Debug)]
enum Shape {
    Text,
    Count,
    Flag,
    List(Box<Shape>),
    Optional(Box<Shape>),
    /// Fields in declaration order, each with whether it is `#[serde(default)]`.
    Struct(Vec<(&'static str, Shape, bool)>),
}

impl Put {
    fn shape(self) -> Shape {
        use Shape::*;
        let strict = |name: &'static str,
                      inner: Vec<(&'static str, Shape, bool)>,
                      server: Option<&'static str>| {
            let mut fields = Vec::new();
            if let (Put::Everything, Some(server)) = (self, server) {
                fields.push((server, Text, false));
            }
            fields.extend(inner);
            (name, Struct(fields))
        };
        let (_, author) = strict("author", vec![("name", Text, false)], Some("id"));
        let (_, meta) = strict("meta", vec![("note", Text, false)], Some("etag"));
        let (_, item) = strict("item", vec![("text", Text, false)], Some("id"));
        let mut fields = Vec::new();
        if self == Put::Everything {
            fields.push(("id", Text, false));
            fields.push(("archived", Flag, false));
        }
        fields.extend([
            ("title", Text, false),
            ("tags", List(Box::new(Text)), true),
            ("priority", Count, true),
            ("author", Optional(Box::new(author)), false),
            ("meta", Optional(Box::new(meta)), false),
            ("items", List(Box::new(item)), true),
        ]);
        Struct(fields)
    }
}

impl Shape {
    /// `value` as this type reads it, or `None` when it does not: unknown fields
    /// dropped, missing `#[serde(default)]` and `Option` fields filled in, and a struct
    /// also read from an array of its fields in order, as serde's derive does (with
    /// trailing fields missing only when they have a default).
    fn read(&self, value: &Value) -> Option<Value> {
        match (self, value) {
            (Shape::Text, Value::String(_)) | (Shape::Flag, Value::Bool(_)) => Some(value.clone()),
            (Shape::Count, Value::Number(n)) => n
                .as_u64()
                .filter(|n| u32::try_from(*n).is_ok())
                .map(Value::from),
            (Shape::List(inner), Value::Array(values)) => values
                .iter()
                .map(|v| inner.read(v))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array),
            (Shape::Optional(_), Value::Null) => Some(Value::Null),
            (Shape::Optional(inner), value) => inner.read(value),
            (Shape::Struct(fields), Value::Object(map)) => {
                let mut out = Map::new();
                for (name, shape, default) in fields {
                    let read = match map.get(*name) {
                        Some(value) => shape.read(value)?,
                        None => shape.missing(*default)?,
                    };
                    out.insert(name.to_string(), read);
                }
                Some(Value::Object(out))
            }
            (Shape::Struct(fields), Value::Array(values)) => {
                if values.len() > fields.len() {
                    return None;
                }
                let mut out = Map::new();
                for (k, (name, shape, default)) in fields.iter().enumerate() {
                    let read = match values.get(k) {
                        Some(value) => shape.read(value)?,
                        // In a sequence, only `#[serde(default)]` fills a gap.
                        None if *default => shape.missing(true)?,
                        None => return None,
                    };
                    out.insert(name.to_string(), read);
                }
                Some(Value::Object(out))
            }
            _ => None,
        }
    }

    /// The value of a field absent from a map.
    fn missing(&self, default: bool) -> Option<Value> {
        match self {
            _ if default => Some(match self {
                Shape::List(_) => json!([]),
                Shape::Count => json!(0),
                Shape::Flag => json!(false),
                Shape::Text => json!(""),
                Shape::Optional(_) => Value::Null,
                Shape::Struct(_) => return None,
            }),
            Shape::Optional(_) => Some(Value::Null),
            _ => None,
        }
    }

    /// The JSON Pointers of the fields of `value` (at `at`) this type ignores.
    fn ignored(&self, value: &Value, at: &str, out: &mut Vec<String>) {
        match (self, value) {
            (Shape::List(inner), Value::Array(values)) => {
                for (k, v) in values.iter().enumerate() {
                    inner.ignored(v, &format!("{at}/{k}"), out);
                }
            }
            (Shape::Optional(inner), value) if !value.is_null() => inner.ignored(value, at, out),
            (Shape::Struct(fields), Value::Object(map)) => {
                for (key, v) in map {
                    let path = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                    match fields.iter().find(|(name, _, _)| name == key) {
                        Some((_, shape, _)) => shape.ignored(v, &path, out),
                        None => out.push(path),
                    }
                }
            }
            (Shape::Struct(fields), Value::Array(values)) => {
                for ((_, shape, _), (k, v)) in fields.iter().zip(values.iter().enumerate()) {
                    shape.ignored(v, &format!("{at}/{k}"), out);
                }
            }
            _ => {}
        }
    }
}

fn resource(put: Put, note: &NoteBody) -> Router {
    let state = Arc::new(Mutex::new(Stored {
        version: 1,
        note: match put {
            Put::Strict => serde_json::to_value(note).expect("a note serialises"),
            Put::Everything => representation(note),
        },
    }));
    type Shared = Arc<Mutex<Stored>>;
    let read = move |State(state): State<Shared>| async move {
        let stored = state.lock().expect("state").clone();
        let document = match put {
            Put::Strict => {
                representation(&serde_json::from_value(stored.note).expect("a stored note"))
            }
            Put::Everything => stored.note,
        };
        (
            [(ETAG, format!("\"{}\"", stored.version))],
            axum::Json(document),
        )
            .into_response()
    };
    let routes = Routes::new("notes").get("/notes/{id}", read);
    let routes = match put {
        Put::Strict => routes.put(
            "/notes/{id}",
            |State(state): State<Shared>, Body(note): Body<NoteBody>| async move {
                let mut stored = state.lock().expect("state");
                stored.version += 1;
                stored.note = serde_json::to_value(note).expect("a note serialises");
                StatusCode::NO_CONTENT
            },
        ),
        Put::Everything => routes.put(
            "/notes/{id}",
            |State(state): State<Shared>, Body(note): Body<NoteFull>| async move {
                let mut stored = state.lock().expect("state");
                stored.version += 1;
                stored.note = serde_json::to_value(note).expect("a note serialises");
                StatusCode::NO_CONTENT
            },
        ),
    };
    RestAdapter::new("my-notes")
        .expect("an adapter")
        .accept_json_patch()
        .expect("JSON Patch mode")
        .mount(routes.with_state(state))
        .expect("the resource mounts")
        .into_router()
}

async fn get(router: &Router) -> (StatusCode, Option<HeaderValue>, Value) {
    let request = Request::get("/api/notes/1")
        .body(HttpBody::empty())
        .expect("a request");
    let response = match router.clone().oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    assert_eq!(status, StatusCode::OK);
    let etag = response.headers().get(ETAG).cloned();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    (status, etag, serde_json::from_slice(&bytes).expect("JSON"))
}

async fn send(
    router: &Router,
    content_type: Option<HeaderValue>,
    body: Vec<u8>,
) -> (StatusCode, http::HeaderMap) {
    let mut request = Request::builder().method(Method::PATCH).uri("/api/notes/1");
    if let Some(value) = content_type {
        request = request.header(CONTENT_TYPE, value);
    }
    let request = request.body(HttpBody::from(body)).expect("a request");
    let response = match router.clone().oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    (response.status(), response.headers().clone())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::fuzzing::strategy::{json, text};

    fn note() -> impl Strategy<Value = Value> {
        (
            text(),
            prop::collection::vec(text(), 0..3),
            0u32..5,
            prop::option::of(text()),
            prop::option::of(text()),
            prop::collection::vec(text(), 0..3),
        )
            .prop_map(|(title, tags, priority, author, meta, items)| {
                serde_json::to_value(NoteBody {
                    title,
                    tags,
                    priority,
                    author: author.map(|name| Author { name }),
                    meta: meta.map(|note| Meta { note }),
                    items: items.into_iter().map(|text| Item { text }).collect(),
                })
                .unwrap()
            })
    }

    /// Every JSON Pointer of `document`, the root included, and some that resolve
    /// nowhere.
    fn pointers(document: &Value) -> Vec<String> {
        fn walk(value: &Value, at: String, out: &mut Vec<String>) {
            out.push(at.clone());
            match value {
                Value::Object(map) => {
                    for (key, v) in map {
                        walk(
                            v,
                            format!("{at}/{}", key.replace('~', "~0").replace('/', "~1")),
                            out,
                        );
                    }
                }
                Value::Array(values) => {
                    for (k, v) in values.iter().enumerate() {
                        walk(v, format!("{at}/{k}"), out);
                    }
                    out.push(format!("{at}/-"));
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(document, String::new(), &mut out);
        out.extend(
            [
                "/nope",
                "/items/9",
                "/author/nope/x",
                "/tags/01",
                "/",
                "nope",
            ]
            .map(str::to_string),
        );
        out
    }

    /// Values a patch writes: the shapes the representation has, with and without the
    /// ignored fields, arrays, scalars, `null`, and anything.
    fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            3 => prop::sample::select(vec![
                json!(null), json!([]), json!(["x"]), json!(""), json!("x"), json!(3), json!(-1),
                json!(3.5), json!(true), json!({}),
                json!({ "name": "y" }), json!({ "id": "a-9", "name": "y" }),
                json!({ "note": "z" }), json!({ "etag": "e-9", "note": "z" }),
                json!([{ "text": "t" }]), json!([{ "id": "i9", "text": "t" }]),
                json!({ "title": "t" }),
            ]),
            2 => json(),
        ]
    }

    /// A value of the same kind as `value`, field for field: what a client editing the
    /// representation writes.
    fn similar(value: &Value) -> BoxedStrategy<Value> {
        match value {
            Value::String(_) => text().prop_map(Value::String).boxed(),
            Value::Number(_) => (0u32..10).prop_map(Value::from).boxed(),
            Value::Bool(_) => any::<bool>().prop_map(Value::Bool).boxed(),
            Value::Null => prop_oneof![
                Just(Value::Null),
                Just(json!({ "name": "y" })),
                Just(json!({ "note": "z" })),
            ]
            .boxed(),
            Value::Array(values) => match values.first() {
                Some(first) => prop::collection::vec(similar(first), 0..3)
                    .prop_map(Value::Array)
                    .boxed(),
                None => prop_oneof![
                    Just(json!([])),
                    Just(json!(["x"])),
                    Just(json!([{ "text": "t" }]))
                ]
                .boxed(),
            },
            Value::Object(map) => {
                let fields: Vec<BoxedStrategy<(String, Value)>> = map
                    .iter()
                    .map(|(key, v)| {
                        let key = key.clone();
                        let same = Just(v.clone());
                        prop_oneof![1 => same, 1 => similar(v)]
                            .prop_map(move |v| (key.clone(), v))
                            .boxed()
                    })
                    .collect();
                fields
                    .prop_map(|fields| Value::Object(fields.into_iter().collect()))
                    .boxed()
            }
        }
    }

    /// An operation on the document's own paths (`at`, with the value there), or on
    /// any of `paths`, writing values like the ones there, or anything.
    fn operation(at: Vec<(String, Value)>, paths: Vec<String>) -> impl Strategy<Value = Value> {
        let op = prop::sample::select(vec!["add", "remove", "replace", "move", "copy", "test"]);
        let edit = (prop::sample::select(at), op, prop::sample::select(paths)).prop_flat_map(
            |((path, current), op, other)| {
                let value = prop_oneof![
                    4 => similar(&current),
                    1 => Just(current.clone()),
                    1 => value(),
                ];
                (Just(path), Just(op), Just(other), value).prop_map(|(path, op, other, value)| {
                    match op {
                        "remove" => json!({ "op": op, "path": path }),
                        "move" | "copy" => json!({ "op": op, "path": other, "from": path }),
                        _ => json!({ "op": op, "path": path, "value": value }),
                    }
                })
            },
        );
        prop_oneof![
            8 => edit,
            1 => prop::sample::select(vec![
                json!({ "op": "replace", "path": "", "value": [] }),
                json!({ "op": "replace", "path": "", "value": "x" }),
                json!({ "op": "replace", "path": "", "value": null }),
                json!({ "op": "remove", "path": "" }),
                json!({ "op": "merge", "path": "/title", "value": "x" }),
                json!({ "op": "add", "path": "/title" }),
                json!({ "path": "/title", "value": "x" }),
            ]),
        ]
    }

    /// A case: a note, a content type, and a body: patches from the document's own
    /// paths, arbitrary JSON, and bytes.
    fn case() -> impl Strategy<Value = (Value, Option<String>, Vec<u8>)> {
        note().prop_flat_map(|note| {
            let before = representation(&serde_json::from_value(note.clone()).unwrap());
            let paths = pointers(&before);
            let at: Vec<(String, Value)> = paths
                .iter()
                .filter_map(|path| before.pointer(path).map(|v| (path.clone(), v.clone())))
                .collect();
            let content_type = prop_oneof![
                8 => Just(Some(JSON_PATCH_CONTENT_TYPE.to_string())),
                1 => prop::sample::select(vec![
                    "Application/JSON-Patch+JSON; charset=utf-8", "application/json-patch+json ;x=y",
                    "application/json", "application/merge-patch+json", "text/plain", "",
                ])
                .prop_map(|t| Some(t.to_string())),
                1 => Just(None),
            ];
            let body = prop_oneof![
                8 => prop::collection::vec(operation(at, paths), 1..4)
                    .prop_map(|ops| serde_json::to_vec(&ops).unwrap()),
                1 => json().prop_map(|v| serde_json::to_vec(&v).unwrap()),
                1 => prop::collection::vec(any::<u8>(), 0..16),
            ];
            (Just(note), content_type, body)
        })
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn a_patch_to_a_put_that_ignores_fields_succeeds_exactly_by_its_diff(
            (note, content_type, body) in case(),
        ) {
            patch(Put::Strict, &note, content_type.as_deref(), &body);
        }

        #[test]
        fn a_patch_to_a_put_that_reads_everything_succeeds_exactly_by_its_diff(
            (note, content_type, body) in case(),
        ) {
            patch(Put::Everything, &note, content_type.as_deref(), &body);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        let note = json!({
            "title": "Shopping", "tags": ["home"], "priority": 1,
            "author": { "name": "ada" }, "meta": null,
            "items": [{ "text": "milk" }, { "text": "eggs" }],
        });
        let ct = Some(JSON_PATCH_CONTENT_TYPE);
        for put in [Put::Strict, Put::Everything] {
            for operations in [
                json!([{ "op": "replace", "path": "/title", "value": "Groceries" }]),
                json!([{ "op": "remove", "path": "/tags" }]),
                json!([{ "op": "remove", "path": "/id" }]),
                json!([{ "op": "replace", "path": "/author/id", "value": "a-9" }]),
                json!([{ "op": "replace", "path": "/author", "value": { "name": "bob" } }]),
                json!([{ "op": "remove", "path": "/items/0" }]),
                json!([{ "op": "replace", "path": "/items/1/text", "value": "ham" }]),
                json!([{ "op": "add", "path": "/meta", "value": { "note": "n" } }]),
                json!([{ "op": "replace", "path": "", "value": [] }]),
                json!([{ "op": "replace", "path": "/title", "value": 3 }]),
                json!([{ "op": "test", "path": "/title", "value": "nope" }]),
                json!([{ "op": "replace", "path": "/title", "value": "x" }, { "op": "remove", "path": "/nope" }]),
            ] {
                patch(put, &note, ct, &serde_json::to_vec(&operations).unwrap());
            }
            patch(put, &note, Some("application/json"), b"[]");
            patch(put, &note, None, b"[]");
            patch(put, &note, ct, b"{}");
        }
    }

    #[test]
    fn the_shape_reads_as_serde_does() {
        let strict = Put::Strict.shape();
        let full = json!({
            "title": "t", "tags": [], "priority": 0, "author": null, "meta": null, "items": [],
        });
        assert_eq!(strict.read(&json!({ "title": "t" })), Some(full.clone()));
        assert_eq!(strict.read(&json!({ "title": "t", "x": 1 })), Some(full));
        assert_eq!(strict.read(&json!({ "tags": [] })), None);
        assert_eq!(strict.read(&json!({ "title": "t", "tags": null })), None);
        assert_eq!(
            strict
                .read(&json!({ "title": "t", "meta": ["n"] }))
                .unwrap()["meta"],
            json!({ "note": "n" })
        );
        for document in [
            json!({ "title": "t", "meta": ["n"], "author": [], "items": [["x"]], "priority": 7 }),
            json!({ "title": "t", "priority": -1 }),
            json!({ "title": "t", "priority": 2.0 }),
            json!({ "title": "t", "author": ["a", "b"] }),
        ] {
            let read = strict.read(&document);
            let serde = serde_json::from_value::<NoteBody>(document.clone())
                .ok()
                .map(|n| serde_json::to_value(n).unwrap());
            assert_eq!(read, serde, "{document}");
        }
        let mut ignored = Vec::new();
        strict.ignored(
            &json!({ "id": 1, "author": { "id": 2, "name": "x" }, "items": [{ "id": 3 }], "a/b": 0 }),
            "",
            &mut ignored,
        );
        ignored.sort();
        assert_eq!(ignored, ["/author/id", "/a~1b", "/id", "/items/0/id"]);
    }
}
