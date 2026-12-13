//! Inputs of `jenny-rest`'s targets.

use arbitrary::{Arbitrary, Result, Unstructured};
use jenny_rest::fuzzing::Note;
use jenny_rest::fuzzing::patch::{Author, Item, Meta, NoteBody, Put};
use serde_json::{Value, json};

use crate::generate::*;

/// Text a client might send: short words, JSON and Cedar metacharacters, anything.
pub fn client_text(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[3, 1, 1])? {
        0 => text(u, "abcxyz0189-", 0, 8)?,
        1 => text(u, " aZ09.:/\"\\{}[]=+_-", 0, 12)?,
        _ => any_string(u, 16)?,
    })
}

fn client_json(u: &mut Unstructured<'_>) -> Result<Value> {
    json(
        u,
        3,
        &["title", "tags", "priority", "id", "name"],
        &client_text,
    )
}

/// A `Content-Type` for `Body`: the ones it reads in every spelling the rule allows,
/// others close to them, malformed ones, and none.
fn body_content_type(u: &mut Unstructured<'_>) -> Result<Option<String>> {
    Ok(match weighted(u, &[4, 1, 1])? {
        0 => Some(format!(
            "{}{}",
            word(
                u,
                &[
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
                ]
            )?,
            word(
                u,
                &[
                    "",
                    "; charset=utf-8",
                    ";charset=UTF-8",
                    " ; q=1",
                    "\t;a=b;c=\"d;e\"",
                    ";",
                    "; ",
                ]
            )?
        )),
        1 => None,
        _ => Some(text(u, "abcjsonABC/+;= \t-", 0, 24)?),
    })
}

/// A request body for `Body`: notes in JSON or protobuf, valid or not, with a byte
/// changed, any JSON, noise, and bodies around the limit.
#[derive(Debug)]
pub struct Posted {
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

impl<'a> Arbitrary<'a> for Posted {
    crate::seeded!(Posted::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let content_type = body_content_type(u)?;
        let note = |u: &mut Unstructured<'_>| -> Result<Note> {
            Ok(Note {
                title: client_text(u)?,
                tags: list(u, 9, client_text)?,
                priority: u.int_in_range(0..=7)?,
            })
        };
        let limit = jenny_rest::fuzzing::body::LIMIT;
        let bytes = match weighted(u, &[3, 3, 1, 1, 1, 1, 1])? {
            0 => serde_json::to_vec(&note(u)?).expect("a note serialises"),
            1 => prost::Message::encode_to_vec(&note(u)?),
            2 => {
                let mut bytes = prost::Message::encode_to_vec(&note(u)?);
                if !bytes.is_empty() {
                    let i = u.choose_index(bytes.len())?;
                    bytes[i] = u.arbitrary()?;
                }
                bytes
            }
            3 => serde_json::to_vec(&json!({ "title": client_json(u)? })).expect("JSON"),
            4 => serde_json::to_vec(&client_json(u)?).expect("JSON"),
            5 => any_bytes(u, 64)?,
            _ => {
                let len = u.int_in_range(limit - 4..=limit + 3)?;
                let fill: u8 = u.arbitrary()?;
                vec![fill; len]
            }
        };
        Ok(Self {
            content_type,
            bytes,
        })
    }
}

/// The representation the derived `GET` answers for `note`, as the target's resource
/// writes it: where a patch's paths come from.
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

/// Every JSON Pointer of `document`, the root included, and some that resolve nowhere.
fn pointers(document: &Value) -> Vec<String> {
    fn walk(value: &Value, at: String, out: &mut Vec<String>) {
        out.push(at.clone());
        match value {
            Value::Object(map) => {
                for (key, v) in map {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    walk(v, format!("{at}/{key}"), out);
                }
            }
            Value::Array(values) => {
                for (k, v) in values.iter().enumerate() {
                    walk(v, format!("{at}/{k}"), out);
                }
                out.push(format!("{at}/-"));
                out.push(format!("{at}/{}", values.len() + 1));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(document, String::new(), &mut out);
    out.extend(["/nope", "/author/nope", "/items/x", "/tags/01"].map(String::from));
    out
}

/// A value of the same kind as `value`, field for field: what a client editing the
/// representation writes.
fn similar(u: &mut Unstructured<'_>, value: &Value, depth: usize) -> Result<Value> {
    Ok(match value {
        Value::String(_) => Value::String(client_text(u)?),
        Value::Number(_) => Value::from(u.int_in_range(0u32..=9)?),
        Value::Bool(_) => Value::Bool(u.arbitrary()?),
        Value::Null => one_of(
            u,
            &[Value::Null, json!({ "name": "y" }), json!({ "note": "z" })],
        )?,
        Value::Array(values) => match values.first() {
            Some(first) if depth > 0 => Value::Array(list(u, 2, |u| similar(u, first, depth - 1))?),
            _ => one_of(u, &[json!([]), json!(["x"]), json!([{ "text": "t" }])])?,
        },
        Value::Object(map) => {
            let mut fields = serde_json::Map::new();
            for (key, v) in map {
                let v = if depth > 0 && u.arbitrary()? {
                    similar(u, v, depth - 1)?
                } else {
                    v.clone()
                };
                fields.insert(key.clone(), v);
            }
            Value::Object(fields)
        }
    })
}

/// An operation on the representation's own paths, writing values like the ones
/// there, or a malformed one.
fn operation(u: &mut Unstructured<'_>, before: &Value, paths: &[String]) -> Result<Value> {
    if weighted(u, &[8, 1])? == 1 {
        return one_of(
            u,
            &[
                json!({ "op": "replace", "path": "", "value": [] }),
                json!({ "op": "replace", "path": "", "value": "x" }),
                json!({ "op": "replace", "path": "", "value": null }),
                json!({ "op": "remove", "path": "" }),
                json!({ "op": "merge", "path": "/title", "value": "x" }),
                json!({ "op": "add", "path": "/title" }),
                json!({ "path": "/title", "value": "x" }),
            ],
        );
    }
    let path = one_of(u, paths)?;
    let other = one_of(u, paths)?;
    let current = before.pointer(&path).cloned().unwrap_or(Value::Null);
    let op = word(u, &["add", "remove", "replace", "move", "copy", "test"])?;
    let value = match weighted(u, &[4, 1, 1])? {
        0 => similar(u, &current, 3)?,
        1 => current,
        _ => match weighted(u, &[3, 2])? {
            0 => one_of(
                u,
                &[
                    json!(null),
                    json!([]),
                    json!(["x"]),
                    json!(""),
                    json!("x"),
                    json!(3),
                    json!(-1),
                    json!(3.5),
                    json!(true),
                    json!({}),
                    json!({ "name": "y" }),
                    json!({ "id": "a-9", "name": "y" }),
                    json!({ "note": "z" }),
                    json!({ "etag": "e-9", "note": "z" }),
                    json!([{ "text": "t" }]),
                    json!([{ "id": "i9", "text": "t" }]),
                    json!({ "title": "t" }),
                ],
            )?,
            _ => client_json(u)?,
        },
    };
    Ok(match op.as_str() {
        "remove" => json!({ "op": op, "path": path }),
        "move" | "copy" => json!({ "op": op, "path": other, "from": path }),
        _ => json!({ "op": op, "path": path, "value": value }),
    })
}

/// A `PATCH` case: which `PUT`, the stored note, a content type, and a body: patches
/// on the representation's own paths, any JSON, or bytes.
#[derive(Debug)]
pub struct Patch {
    pub put: Put,
    pub initial: Value,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl<'a> Arbitrary<'a> for Patch {
    crate::seeded!(Patch::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let put = one_of(u, &[Put::Strict, Put::Everything])?;
        let note = NoteBody {
            title: client_text(u)?,
            tags: list(u, 2, client_text)?,
            priority: u.int_in_range(0..=4)?,
            author: option(u, |u| {
                Ok(Author {
                    name: client_text(u)?,
                })
            })?,
            meta: option(u, |u| {
                Ok(Meta {
                    note: client_text(u)?,
                })
            })?,
            items: list(u, 2, |u| {
                Ok(Item {
                    text: client_text(u)?,
                })
            })?,
        };
        let content_type = match weighted(u, &[8, 1, 1])? {
            0 => Some(jenny_rest::patch::JSON_PATCH_CONTENT_TYPE.to_string()),
            1 => Some(word(
                u,
                &[
                    "Application/JSON-Patch+JSON; charset=utf-8",
                    "application/json-patch+json ;x=y",
                    "application/json",
                    "application/merge-patch+json",
                    "text/plain",
                    "",
                ],
            )?),
            _ => None,
        };
        let before = representation(&note);
        let paths = pointers(&before);
        let body = match weighted(u, &[8, 1, 1])? {
            0 => {
                let count = u.int_in_range(1..=3)?;
                let ops = (0..count)
                    .map(|_| operation(u, &before, &paths))
                    .collect::<Result<Vec<_>>>()?;
                serde_json::to_vec(&ops).expect("JSON")
            }
            1 => serde_json::to_vec(&client_json(u)?).expect("JSON"),
            _ => any_bytes(u, 16)?,
        };
        Ok(Self {
            put,
            initial: serde_json::to_value(note).expect("a note serialises"),
            content_type,
            body,
        })
    }
}

/// A version as clients send one, decorated or not, or a value that is none.
fn raw_version(u: &mut Unstructured<'_>) -> Result<String> {
    let current = jenny_rest::fuzzing::resumption::CURRENT;
    Ok(match weighted(u, &[4, 1, 1, 1])? {
        0 => {
            let n = match weighted(u, &[2, 1, 2])? {
                0 => current,
                1 => current + 1,
                _ => u.arbitrary()?,
            };
            word(
                u,
                &[
                    "{}",
                    "\"{}\"",
                    "W/\"{}\"",
                    " {} ",
                    "\t\"{}\"\t",
                    "+{}",
                    "0{}",
                    "-{}",
                    "{}.0",
                    "\"{}",
                    "W/{}",
                ],
            )?
            .replace("{}", &n.to_string())
        }
        1 => text(u, "0123456789", 19, 22)?,
        2 => u.arbitrary()?,
        _ => text(u, " !\"#+-./0123456789:;=W", 0, 12)?,
    })
}

fn last_event_id(u: &mut Unstructured<'_>) -> Result<Option<Vec<u8>>> {
    Ok(match weighted(u, &[2, 4, 1])? {
        0 => None,
        1 => Some(raw_version(u)?.into_bytes()),
        _ => Some(any_bytes(u, 12)?),
    })
}

/// A live resource's `Last-Event-ID` and query (`since` once, twice, or not).
#[derive(Debug)]
pub struct Resume {
    pub last_event_id: Option<Vec<u8>>,
    pub query: String,
}

impl<'a> Arbitrary<'a> for Resume {
    crate::seeded!(Resume::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let last_event_id = last_event_id(u)?;
        let query = match weighted(u, &[4, 1])? {
            0 => {
                let params = list(u, 2, |u| {
                    Ok(match weighted(u, &[4, 1])? {
                        0 => ("since".to_string(), raw_version(u)?),
                        _ => (
                            text(u, "abcdefghijklmnopqrstuvwxyz", 1, 5)?,
                            raw_version(u)?,
                        ),
                    })
                })?;
                form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(params)
                    .finish()
            }
            _ => text(u, "abcz=&%019\"+ ", 0, 16)?,
        };
        Ok(Self {
            last_event_id,
            query,
        })
    }
}

/// An event stream's `Last-Event-ID`.
#[derive(Debug)]
pub struct LastEventId(pub Option<Vec<u8>>);

impl<'a> Arbitrary<'a> for LastEventId {
    crate::seeded!(LastEventId::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self(last_event_id(u)?))
    }
}

// The raw forms of the inputs: how a `seed:` input maps onto a target's arguments.

impl Posted {
    /// The `Content-Type` on the first line (an empty line for none), then the body.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (content_type, bytes) = first_line(raw);
        Ok(Self {
            content_type: (!content_type.is_empty()).then_some(content_type),
            bytes: bytes.to_vec(),
        })
    }
}

impl Patch {
    /// A JSON Patch document, sent as `application/json-patch+json` to the `PUT` that
    /// ignores fields, over a note with every field set.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self {
            put: Put::Strict,
            initial: json!({
                "title": "milk", "tags": ["a"], "priority": 2,
                "author": { "name": "ada" }, "meta": { "note": "n" },
                "items": [{ "text": "t" }],
            }),
            content_type: Some(jenny_rest::patch::JSON_PATCH_CONTENT_TYPE.to_string()),
            body: raw.to_vec(),
        })
    }
}

impl Resume {
    /// The `Last-Event-ID` on the first line (an empty line for none), then the query.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (id, query) = first_line(raw);
        Ok(Self {
            last_event_id: (!id.is_empty()).then(|| id.into_bytes()),
            query: String::from_utf8_lossy(query).into_owned(),
        })
    }
}

impl LastEventId {
    /// The `Last-Event-ID`.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self(Some(raw.to_vec())))
    }
}
