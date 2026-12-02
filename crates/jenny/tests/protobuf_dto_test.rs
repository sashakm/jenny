//! `#[derive(Dto)]` under `protobuf` (ADR-021): what it encodes, prost-build's types
//! decode, and the other way round; enums, oneofs, well-known types and the contract
//! rendered from the descriptors.

#![cfg(feature = "protobuf")]

#[allow(clippy::all, dead_code)]
mod reference {
    include!("protobuf/spike_v1_reference.rs");
}

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use jenny::proto::{Message, ProtoContract, ProtoMessage};
use jenny::{Dto, Validate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// A message nested in another.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, Dto)]
struct Inner {
    #[dto(tag = 1, not_empty)]
    name: String,
    #[dto(tag = 2)]
    sizes: Vec<u32>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize, Dto)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Color {
    #[default]
    #[dto(tag = 1)]
    Red,
    #[dto(tag = 2)]
    Green,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Dto)]
enum Choice {
    #[dto(tag = 1)]
    Picked(Inner),
    #[dto(tag = 2, max_len = 5)]
    Label(String),
}

impl Default for Choice {
    fn default() -> Self {
        Choice::Label(String::new())
    }
}

/// Every mapped type, numbered as `protobuf/spike.v1.proto` numbers it. It derives no
/// serde, and still carries the JSON helpers the rule asks for.
#[derive(Debug, Default, Clone, PartialEq, Dto)]
struct Outer {
    #[dto(tag = 1)]
    inner: Inner,
    #[dto(tag = 2)]
    #[serde(with = "jenny::proto::json::int64", default)]
    count: Option<i64>,
    #[dto(tag = 3)]
    numbers: Vec<i32>,
    #[dto(tag = 4)]
    #[serde(with = "jenny::proto::json::int64")]
    counts: BTreeMap<String, i64>,
    #[dto(tag = 5)]
    at: DateTime<Utc>,
    #[dto(tag = 6)]
    color: Color,
    #[dto(tag = 7)]
    items: Vec<Inner>,
    #[dto(tag = 8)]
    note: Option<String>,
    #[dto(tag = 9)]
    #[serde(with = "jenny::proto::json::bytes")]
    blob: Vec<u8>,
    #[dto(tag = 10)]
    ratio: f64,
    #[dto(tag = 11)]
    flag: bool,
    #[dto(tag = 12)]
    named: HashMap<String, Inner>,
    #[dto(tag = 13)]
    extra: Value,
    #[dto(tag = 14)]
    attributes: serde_json::Map<String, Value>,
    #[dto(tag = 15)]
    choice: Choice,
    #[dto(tag = 16)]
    id: Uuid,
    #[dto(tag = 17)]
    #[serde(with = "jenny::proto::json::bytes")]
    raw: Bytes,
    #[dto(tag = 18)]
    #[serde(with = "jenny::proto::json::int64")]
    big: u64,
    #[dto(tag = 19)]
    small: f32,
    #[dto(tag = 20)]
    levels: Vec<Color>,
    #[dto(tag = 21)]
    by_color: BTreeMap<String, Color>,
    #[dto(tag = 22)]
    maybe_color: Option<Color>,
    #[dto(tag = 23)]
    when: Option<DateTime<Utc>>,
    #[dto(tag = 24)]
    values: HashMap<u32, Value>,
}

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 10, 30, 0).unwrap() + chrono::Duration::nanoseconds(5)
}

fn sample() -> Outer {
    Outer {
        inner: Inner {
            name: "inner".into(),
            sizes: vec![1, 300],
        },
        count: Some(0),
        numbers: vec![-1, 0, 7],
        counts: BTreeMap::from([("a".into(), 1), ("zero".into(), 0)]),
        at: at(),
        color: Color::Green,
        items: vec![
            Inner::default(),
            Inner {
                name: "x".into(),
                sizes: vec![],
            },
        ],
        note: Some(String::new()),
        blob: vec![0, 1, 255],
        ratio: -2.5,
        flag: true,
        named: HashMap::from([(
            "one".into(),
            Inner {
                name: "named".into(),
                sizes: vec![9],
            },
        )]),
        extra: json!({"list": [1, "two", null, true], "nested": {"x": 1.5}}),
        attributes: json!({"team": "core", "level": 3})
            .as_object()
            .unwrap()
            .clone(),
        choice: Choice::Picked(Inner {
            name: "picked".into(),
            sizes: vec![],
        }),
        id: Uuid::new_v4(),
        raw: Bytes::from_static(b"raw"),
        big: u64::MAX,
        small: 0.5,
        levels: vec![Color::Red, Color::Green, Color::Red],
        by_color: BTreeMap::from([("r".into(), Color::Red)]),
        maybe_color: Some(Color::Red),
        when: Some(DateTime::UNIX_EPOCH),
        values: HashMap::from([(1, json!(null)), (2, json!([]))]),
    }
}

fn proto_value(value: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match value {
        Value::Null => Kind::NullValue(0),
        Value::Bool(flag) => Kind::BoolValue(*flag),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap()),
        Value::String(text) => Kind::StringValue(text.clone()),
        Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items.iter().map(proto_value).collect(),
        }),
        Value::Object(fields) => Kind::StructValue(proto_struct(fields)),
    };
    prost_types::Value { kind: Some(kind) }
}

fn proto_struct(fields: &serde_json::Map<String, Value>) -> prost_types::Struct {
    prost_types::Struct {
        fields: fields
            .iter()
            .map(|(key, value)| (key.clone(), proto_value(value)))
            .collect(),
    }
}

/// proto3's JSON mapping of a `google.protobuf.Value`, written from the reference type.
fn proto3_json(value: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match value.kind.as_ref().unwrap() {
        Kind::NullValue(_) => Value::Null,
        Kind::BoolValue(flag) => json!(flag),
        Kind::NumberValue(n) => json!(n),
        Kind::StringValue(text) => json!(text),
        Kind::ListValue(list) => Value::Array(list.values.iter().map(proto3_json).collect()),
        Kind::StructValue(fields) => Value::Object(
            fields
                .fields
                .iter()
                .map(|(key, value)| (key.clone(), proto3_json(value)))
                .collect(),
        ),
    }
}

/// JSON equality with numbers compared as the doubles protobuf carries.
fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_json(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same_json(a, b)))
        }
        _ => a == b,
    }
}

fn reference_inner(inner: &Inner) -> reference::Inner {
    reference::Inner {
        name: inner.name.clone(),
        sizes: inner.sizes.clone(),
    }
}

fn reference_timestamp(at: &DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.timestamp(),
        nanos: at.timestamp_subsec_nanos() as i32,
    }
}

fn color_number(color: Color) -> i32 {
    match color {
        Color::Red => reference::Color::Red as i32,
        Color::Green => reference::Color::Green as i32,
    }
}

fn expected(outer: &Outer) -> reference::Outer {
    use reference::choice::Choice as Member;
    reference::Outer {
        inner: Some(reference_inner(&outer.inner)),
        count: outer.count,
        numbers: outer.numbers.clone(),
        counts: outer.counts.clone().into_iter().collect(),
        at: Some(reference_timestamp(&outer.at)),
        color: color_number(outer.color),
        items: outer.items.iter().map(reference_inner).collect(),
        note: outer.note.clone(),
        blob: outer.blob.clone(),
        ratio: outer.ratio,
        flag: outer.flag,
        named: outer
            .named
            .iter()
            .map(|(key, inner)| (key.clone(), reference_inner(inner)))
            .collect(),
        extra: Some(proto_value(&outer.extra)),
        attributes: Some(proto_struct(&outer.attributes)),
        choice: Some(reference::Choice {
            choice: Some(match &outer.choice {
                Choice::Picked(inner) => Member::Picked(reference_inner(inner)),
                Choice::Label(label) => Member::Label(label.clone()),
            }),
        }),
        id: outer.id.to_string(),
        raw: outer.raw.to_vec(),
        big: outer.big,
        small: outer.small,
        levels: outer.levels.iter().copied().map(color_number).collect(),
        by_color: outer
            .by_color
            .iter()
            .map(|(key, color)| (key.clone(), color_number(*color)))
            .collect(),
        maybe_color: outer.maybe_color.map(color_number),
        when: outer.when.as_ref().map(reference_timestamp),
        values: outer
            .values
            .iter()
            .map(|(key, value)| (*key, proto_value(value)))
            .collect(),
    }
}

#[test]
fn what_the_derive_encodes_prost_build_types_decode() {
    let ours = sample();
    let bytes = ours.encode_to_vec();
    assert_eq!(bytes.len(), ours.encoded_len());
    let theirs = reference::Outer::decode(bytes.as_slice()).unwrap();
    assert_eq!(theirs, expected(&ours));
}

#[test]
fn what_prost_build_types_encode_the_derive_decodes() {
    let ours = sample();
    let bytes = expected(&ours).encode_to_vec();
    assert_eq!(Outer::decode(bytes.as_slice()).unwrap(), ours);
}

#[test]
fn empty_default_and_absent_values_round_trip() {
    let ours = Outer {
        id: Uuid::nil(),
        choice: Choice::Label(String::new()),
        extra: Value::Null,
        ..Outer::default()
    };
    let bytes = ours.encode_to_vec();
    let theirs = reference::Outer::decode(bytes.as_slice()).unwrap();
    assert_eq!(theirs, expected(&ours));
    assert_eq!(
        Outer::decode(theirs.encode_to_vec().as_slice()).unwrap(),
        ours
    );
    // Implicit-presence defaults stay off the wire; `Option`s that are `None` too.
    assert!(theirs.count.is_none() && theirs.note.is_none() && theirs.when.is_none());
    assert!(theirs.blob.is_empty() && theirs.levels.is_empty());
}

#[test]
fn json_values_survive_the_wire_as_proto3_json_equal_to_serde_json() {
    for value in [
        json!(null),
        json!(true),
        json!(-3),
        json!(0.125),
        json!("text"),
        json!([]),
        json!([null, [1, [2]], {"k": "v"}]),
        json!({}),
        json!({"a": {"b": [false, 2, "three"]}}),
    ] {
        let ours = Outer {
            extra: value.clone(),
            ..sample()
        };
        let theirs = reference::Outer::decode(ours.encode_to_vec().as_slice()).unwrap();
        let proto3 = proto3_json(theirs.extra.as_ref().unwrap());
        let serde = serde_json::to_value(&value).unwrap();
        assert!(same_json(&proto3, &serde), "{proto3} != {serde}");

        let decoded = Outer::decode(theirs.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.extra, value);
    }
}

#[test]
fn a_missing_value_field_reads_as_null_as_serde_reads_it() {
    let theirs = reference::Outer {
        extra: None,
        ..expected(&sample())
    };
    let ours = Outer::decode(theirs.encode_to_vec().as_slice()).unwrap();
    assert_eq!(ours.extra, Value::Null);
}

#[test]
fn unspecified_and_unknown_enum_values_are_refused() {
    let base = expected(&sample());
    let mut bytes = base.encode_to_vec();
    jenny_prost_append_int32(&mut bytes, 6, 0);
    let error = Outer::decode(bytes.as_slice()).unwrap_err().to_string();
    assert!(error.contains("COLOR_UNSPECIFIED"), "{error}");
    assert!(error.contains("Outer.color"), "{error}");

    let mut bytes = base.encode_to_vec();
    jenny_prost_append_int32(&mut bytes, 6, 7);
    let error = Outer::decode(bytes.as_slice()).unwrap_err().to_string();
    assert!(error.contains("7 is not a value of Color"), "{error}");

    // proto3 leaves a zero enum off the wire; absent is refused the same way.
    let theirs = reference::Outer {
        color: 0,
        ..base.clone()
    };
    let error = Outer::decode(theirs.encode_to_vec().as_slice())
        .unwrap_err()
        .to_string();
    assert!(error.contains("Outer.color"), "{error}");

    let theirs = reference::Outer {
        levels: vec![1, 0],
        ..base
    };
    let error = Outer::decode(theirs.encode_to_vec().as_slice())
        .unwrap_err()
        .to_string();
    assert!(error.contains("COLOR_UNSPECIFIED"), "{error}");
}

/// Append field `tag` as an int32, written even when it is 0.
fn jenny_prost_append_int32(buf: &mut Vec<u8>, tag: u32, value: i32) {
    prost::encoding::int32::encode(tag, &value, buf);
}

#[test]
fn required_fields_missing_from_the_wire_are_refused() {
    for (field, theirs) in [
        (
            "inner",
            reference::Outer {
                inner: None,
                ..expected(&sample())
            },
        ),
        (
            "at",
            reference::Outer {
                at: None,
                ..expected(&sample())
            },
        ),
        (
            "choice",
            reference::Outer {
                choice: None,
                ..expected(&sample())
            },
        ),
        (
            "id",
            reference::Outer {
                id: String::new(),
                ..expected(&sample())
            },
        ),
    ] {
        let error = Outer::decode(theirs.encode_to_vec().as_slice())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("Outer.{field}")),
            "{field}: {error}"
        );
    }
}

#[test]
fn a_oneof_round_trips_each_member_and_refuses_none() {
    for choice in [
        Choice::Picked(Inner::default()),
        Choice::Label(String::new()),
        Choice::Label("hi".into()),
    ] {
        let bytes = choice.encode_to_vec();
        let theirs = reference::Choice::decode(bytes.as_slice()).unwrap();
        assert!(theirs.choice.is_some(), "a oneof member is always written");
        assert_eq!(
            Choice::decode(theirs.encode_to_vec().as_slice()).unwrap(),
            choice
        );
    }
    let error = Choice::decode(&[][..]).unwrap_err().to_string();
    assert!(error.contains("Choice.choice"), "{error}");
}

#[test]
fn enums_validate_their_payload() {
    let errors = Choice::Label("too long".into()).validate().unwrap_err();
    assert_eq!(errors.to_string(), "Label: must be at most 5 characters");

    let errors = Choice::Picked(Inner::default()).validate().unwrap_err();
    assert_eq!(errors.to_string(), "Picked.name: must not be empty");

    assert!(Color::Green.validate().is_ok());
}

/// Bytes and 64-bit integers, whose JSON serde and proto3 write differently.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize, Dto)]
struct Upload {
    #[dto(tag = 1)]
    #[serde(with = "jenny::proto::json::bytes")]
    content: Vec<u8>,
    #[dto(tag = 2)]
    #[serde(with = "jenny::proto::json::int64", default)]
    size: Option<u64>,
    #[dto(tag = 3)]
    #[serde(with = "jenny::proto::json::int64", default)]
    offsets: Vec<i64>,
    #[dto(tag = 4)]
    #[serde(with = "jenny::proto::json::bytes", default)]
    parts: HashMap<String, Bytes>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Dto)]
enum Payload {
    #[dto(tag = 1)]
    #[serde(with = "jenny::proto::json::bytes")]
    Raw(Vec<u8>),
    #[dto(tag = 2)]
    #[serde(with = "jenny::proto::json::int64")]
    Count(i64),
}

impl Default for Payload {
    fn default() -> Self {
        Payload::Count(0)
    }
}

#[test]
fn bytes_and_64_bit_integers_read_proto3_json_and_write_json_it_reads() {
    // What a proto3 JSON writer (protobuf-java, Go's protojson) sends.
    let proto3 = json!({
        "content": "AQL/",
        "size": "18446744073709551615",
        "offsets": ["-1", 2],
        "parts": {"a": "aGk="},
    });
    let upload: Upload = serde_json::from_value(proto3).unwrap();
    assert_eq!(
        upload,
        Upload {
            content: vec![1, 2, 255],
            size: Some(u64::MAX),
            offsets: vec![-1, 2],
            parts: HashMap::from([("a".into(), Bytes::from_static(b"hi"))]),
        }
    );
    // What serde writes: base64, and integers as numbers, which proto3 readers accept.
    assert_eq!(
        serde_json::to_value(&upload).unwrap(),
        json!({
            "content": "AQL/",
            "size": 18_446_744_073_709_551_615u64,
            "offsets": [-1, 2],
            "parts": {"a": "aGk="},
        })
    );
    // Unset fields, as proto3 JSON leaves them out.
    let empty: Upload = serde_json::from_value(json!({"content": ""})).unwrap();
    assert_eq!(empty, Upload::default());

    assert_eq!(
        serde_json::to_value(Payload::Raw(vec![255])).unwrap(),
        json!({"Raw": "/w=="})
    );
    let payload: Payload = serde_json::from_value(json!({"Count": "-7"})).unwrap();
    assert_eq!(payload, Payload::Count(-7));
    let bytes = payload.encode_to_vec();
    assert_eq!(Payload::decode(bytes.as_slice()).unwrap(), payload);
}

/// A request named the way a JSON client sends it.
///
/// Its second paragraph.
#[derive(Debug, Default, Serialize, Deserialize, Dto)]
#[serde(rename_all = "camelCase")]
#[dto(reserved(3, 9, "legacyName"))]
struct SignUp {
    /// What to call the user.
    #[dto(tag = 1)]
    display_name: String,
    #[dto(tag = 2)]
    #[serde(rename = "mail")]
    email_address: String,
    #[dto(tag = 4)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    favourite_colors: Vec<Color>,
    #[dto(tag = 5)]
    labels: BTreeMap<String, Value>,
    #[serde(skip)]
    #[allow(dead_code)]
    cache: String,
}

fn contract() -> ProtoContract {
    ProtoContract::new("signup.v1").message::<SignUp>()
}

#[test]
fn json_names_in_the_contract_are_the_names_serde_writes() {
    let written = serde_json::to_value(SignUp {
        favourite_colors: vec![Color::Red],
        ..SignUp::default()
    })
    .unwrap();
    let mut serde_names: Vec<&str> = written
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    serde_names.sort_unstable();

    let rendered = contract().render();
    let mut json_names: Vec<&str> = SignUp::descriptor()
        .fields
        .iter()
        .map(|field| field.json_name)
        .collect();
    json_names.sort_unstable();
    assert_eq!(json_names, serde_names);
    for name in json_names {
        assert!(
            rendered.contains(&format!("[json_name = \"{name}\"]")),
            "{name} in\n{rendered}"
        );
    }
}

const SIGNUP_V1: &str = r#"// Rendered by jenny's ProtoContract from the Dto derives. Do not edit:
// change the Rust types, then rerun the contract test with UPDATE_PROTO=1.
syntax = "proto3";

package signup.v1;

import "google/protobuf/struct.proto";

enum Color {
  COLOR_UNSPECIFIED = 0;
  RED = 1;
  GREEN = 2;
}

// A request named the way a JSON client sends it.
//
// Its second paragraph.
message SignUp {
  // What to call the user.
  string display_name = 1 [json_name = "displayName"];
  string email_address = 2 [json_name = "mail"];
  repeated Color favourite_colors = 4 [json_name = "favouriteColors"];
  map<string, google.protobuf.Value> labels = 5 [json_name = "labels"];
  reserved 3, 9;
  reserved "legacyName";
}
"#;

#[test]
fn the_rendered_contract_is_stable() {
    assert_eq!(contract().render(), SIGNUP_V1);
}

#[test]
fn every_definition_is_rendered_sorted_with_imports() {
    let rendered = ProtoContract::new("spike.v1").message::<Outer>().render();
    let order: Vec<&str> = rendered
        .lines()
        .filter_map(|line| {
            line.strip_prefix("message ")
                .or_else(|| line.strip_prefix("enum "))
        })
        .collect();
    assert_eq!(order, ["Choice {", "Color {", "Inner {", "Outer {"]);
    assert!(rendered.contains(
        "import \"google/protobuf/struct.proto\";\nimport \"google/protobuf/timestamp.proto\";"
    ));
    for line in [
        "  oneof choice {\n    Inner picked = 1 [json_name = \"Picked\"];\n    string label = 2 [json_name = \"Label\"];\n  }",
        "  Inner inner = 1 [json_name = \"inner\"];",
        "  optional int64 count = 2 [json_name = \"count\"];",
        "  repeated int32 numbers = 3 [json_name = \"numbers\"];",
        "  map<string, int64> counts = 4 [json_name = \"counts\"];",
        "  google.protobuf.Timestamp at = 5 [json_name = \"at\"];",
        "  Color color = 6 [json_name = \"color\"];",
        "  bytes blob = 9 [json_name = \"blob\"];",
        "  google.protobuf.Value extra = 13 [json_name = \"extra\"];",
        "  google.protobuf.Struct attributes = 14 [json_name = \"attributes\"];",
        "  string id = 16 [json_name = \"id\"];",
        "  optional Color maybe_color = 22 [json_name = \"maybe_color\"];",
        "  google.protobuf.Timestamp when = 23 [json_name = \"when\"];",
        "  map<uint32, google.protobuf.Value> values = 24 [json_name = \"values\"];",
    ] {
        assert!(rendered.contains(line), "{line}\nnot in\n{rendered}");
    }
}

fn problems(committed: &str) -> Vec<String> {
    match contract().check_compatible(committed) {
        Ok(()) => Vec::new(),
        Err(incompatible) => incompatible.problems,
    }
}

#[test]
fn the_unchanged_contract_is_compatible() {
    assert_eq!(problems(SIGNUP_V1), Vec::<String>::new());
}

#[test]
fn additions_are_compatible() {
    // The committed file is older: no labels field, no GREEN, and no Color at all
    // would be fine too.
    let older = SIGNUP_V1
        .replace(
            "  map<string, google.protobuf.Value> labels = 5 [json_name = \"labels\"];\n",
            "",
        )
        .replace("  GREEN = 2;\n", "");
    assert_eq!(problems(&older), Vec::<String>::new());
}

#[test]
fn a_removal_with_number_and_name_reserved_is_compatible() {
    // The committed file still has field 3, `legacyName`, which SignUp now reserves.
    let older = SIGNUP_V1.replace(
        "  reserved 3, 9;\n  reserved \"legacyName\";\n",
        "  string legacyName = 3 [json_name = \"legacyName\"];\n  reserved 9;\n",
    );
    assert_eq!(problems(&older), Vec::<String>::new());
}

#[test]
fn each_breaking_change_is_named() {
    let cases = [
        (
            SIGNUP_V1.replace("display_name = 1", "display_name = 7"),
            "SignUp.display_name moved from field 7 to 1",
        ),
        (
            SIGNUP_V1.replace("string email_address = 2", "bytes email_address = 2"),
            "SignUp.email_address (field 2) changed type from `bytes` to `string`",
        ),
        (
            SIGNUP_V1.replace(
                "  reserved 3, 9;",
                "  string gone = 12 [json_name = \"gone\"];\n  reserved 3, 9;",
            ),
            "SignUp.gone (field 12) was removed without reserving 12",
        ),
        (
            SIGNUP_V1.replace("reserved 3, 9;", "reserved 3, 4, 9;"),
            "SignUp.favourite_colors reuses the reserved field number 4",
        ),
        (
            SIGNUP_V1.replace(
                "reserved \"legacyName\";",
                "reserved \"legacyName\", \"labels\";",
            ),
            "SignUp reuses the reserved field name \"labels\"",
        ),
        (
            SIGNUP_V1.replace("GREEN = 2", "BLUE = 2"),
            "enum Color value 2 changed from BLUE to GREEN",
        ),
        (
            SIGNUP_V1.replace(
                "  reserved 3, 9;",
                "  string gone = 12 [json_name = \"gone\"];\n  reserved 3, 9;",
            ),
            "SignUp.gone (field 12) was removed without reserving the name \"gone\"",
        ),
        (
            SIGNUP_V1.replace("  RED = 1;\n", "  RED = 1;\n  AMBER = 3;\n"),
            "enum Color value AMBER (3) was removed without reserving 3",
        ),
        (
            SIGNUP_V1.replace("  RED = 1;\n", "  RED = 1;\n  AMBER = 3;\n"),
            "enum Color value AMBER (3) was removed without reserving the name \"AMBER\"",
        ),
        (
            format!("{SIGNUP_V1}\nmessage Gone {{\n}}\n"),
            "message Gone was removed",
        ),
        (
            SIGNUP_V1.replace("\"mail\"", "\"email\""),
            "SignUp.email_address (field 2) changed its JSON name from \"email\" to \"mail\"",
        ),
        (
            SIGNUP_V1.replace("repeated Color", "Color"),
            "SignUp.favourite_colors (field 4) changed type from `Color` to `repeated Color`",
        ),
        (
            SIGNUP_V1.replace("package signup.v1;", "package signup.v0;"),
            "the package changed from `signup.v0` to `signup.v1`",
        ),
        (
            SIGNUP_V1.replace("reserved 3, 9;", "reserved 3, 9, 10;"),
            "SignUp no longer reserves field number 10",
        ),
    ];
    for (committed, expected) in cases {
        let found = problems(&committed);
        assert!(
            found.iter().any(|problem| problem == expected),
            "expected {expected:?}, found {found:?}"
        );
    }
}

#[test]
fn an_incompatibility_reads_as_a_list() {
    let error = contract()
        .check_compatible(&SIGNUP_V1.replace("display_name = 1", "display_name = 7"))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "breaks the committed contract:\n  - SignUp.display_name moved from field 7 to 1\n"
    );
    let error = contract().check_compatible("message {").unwrap_err();
    assert!(error.problems[0].starts_with("the committed file cannot be read"));
}

mod one {
    use jenny::Dto;
    #[derive(Debug, Default, Dto)]
    pub struct Same {
        #[dto(tag = 1)]
        pub a: String,
    }
}

mod other {
    use jenny::Dto;
    #[derive(Debug, Default, Dto)]
    pub struct Same {
        #[dto(tag = 1)]
        pub b: String,
    }
}

#[test]
#[should_panic(expected = "two different types are named `Same` in protobuf package `x.v1`")]
fn two_types_with_one_name_are_refused() {
    let _ = ProtoContract::new("x.v1")
        .message::<one::Same>()
        .message::<other::Same>();
}

#[test]
fn the_same_type_twice_is_fine() {
    let contract = ProtoContract::new("x.v1")
        .message::<one::Same>()
        .message::<one::Same>();
    assert_eq!(contract.render().matches("message Same").count(), 1);
}

#[test]
fn invalid_programs_do_not_compile() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/protobuf/*.rs");
}
