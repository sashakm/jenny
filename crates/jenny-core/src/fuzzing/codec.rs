//! jenny's protobuf codec (`proto::codec`: `merge_top`, `merge_top_delimited`,
//! `message_decode`), which every `#[derive(Dto)]` message decodes through (ADR-021).
//!
//! [`Everything`] holds every field kind the derive maps: scalars, the `int64` and
//! `bytes` JSON helpers, nested messages, enums, a `oneof`, `repeated`, `Option`, maps,
//! UUIDs, timestamps and JSON values.

use std::collections::{BTreeMap, HashMap};

use bytes::{Buf, Bytes};
use chrono::{DateTime, Utc};
use jenny_macros::Dto;
use prost::Message;
use prost::encoding::{decode_varint, encode_varint};
use serde_json::Value;
use uuid::Uuid;

use crate::proto::__private::{
    DecodeContext, WireType, merge_top, merge_top_delimited, message_decode,
};

/// A message nested in another, with a rule of its own.
#[derive(Debug, Default, Clone, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Inner {
    #[dto(tag = 1)]
    pub name: String,
    #[dto(tag = 2)]
    pub sizes: Vec<u32>,
}

/// An enum: its 0 is `…_UNSPECIFIED`, refused on the wire.
#[derive(Debug, Default, Clone, Copy, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub enum Color {
    #[default]
    #[dto(tag = 1)]
    Red,
    #[dto(tag = 2)]
    Green,
}

/// An enum with data: a `oneof`.
#[derive(Debug, Clone, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub enum Choice {
    #[dto(tag = 1)]
    Picked(Inner),
    #[dto(tag = 2)]
    Label(String),
}

impl Default for Choice {
    fn default() -> Self {
        Choice::Label(String::new())
    }
}

/// Every field kind the derive maps, required and optional ones.
#[derive(Debug, Default, Clone, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Everything {
    #[dto(tag = 1)]
    pub inner: Inner,
    #[dto(tag = 2)]
    #[serde(with = "::jenny_core::proto::json::int64", default)]
    pub count: Option<i64>,
    #[dto(tag = 3)]
    pub numbers: Vec<i32>,
    #[dto(tag = 4)]
    #[serde(with = "::jenny_core::proto::json::int64")]
    pub counts: BTreeMap<String, i64>,
    #[dto(tag = 5)]
    pub at: DateTime<Utc>,
    #[dto(tag = 6)]
    pub color: Color,
    #[dto(tag = 7)]
    pub items: Vec<Inner>,
    #[dto(tag = 8)]
    pub note: Option<String>,
    #[dto(tag = 9)]
    #[serde(with = "::jenny_core::proto::json::bytes")]
    pub blob: Vec<u8>,
    #[dto(tag = 10)]
    pub ratio: f64,
    #[dto(tag = 11)]
    pub flag: bool,
    #[dto(tag = 12)]
    pub named: HashMap<String, Inner>,
    #[dto(tag = 13)]
    pub extra: Value,
    #[dto(tag = 14)]
    pub attributes: serde_json::Map<String, Value>,
    #[dto(tag = 15)]
    pub choice: Choice,
    #[dto(tag = 16)]
    pub id: Uuid,
    #[dto(tag = 17)]
    #[serde(with = "::jenny_core::proto::json::bytes")]
    pub raw: Bytes,
    #[dto(tag = 18)]
    #[serde(with = "::jenny_core::proto::json::int64")]
    pub big: u64,
    #[dto(tag = 19)]
    pub small: f32,
    #[dto(tag = 20)]
    pub levels: Vec<Color>,
    #[dto(tag = 21)]
    pub by_color: BTreeMap<String, Color>,
    #[dto(tag = 22)]
    pub maybe_color: Option<Color>,
    #[dto(tag = 23)]
    pub when: Option<DateTime<Utc>>,
    #[dto(tag = 24)]
    pub values: HashMap<u32, Value>,
    #[dto(tag = 25)]
    pub maybe_inner: Option<Inner>,
    #[dto(tag = 26)]
    pub unsigned: u32,
    #[dto(tag = 27)]
    pub signed: i32,
}

/// Arbitrary bytes as a top-level message (`merge_top`) and as a length-delimited one
/// (`merge_top_delimited`): no panic, an error is a `DecodeError` (the signature holds
/// that), what decodes encodes and decodes back to itself, and a delimited message
/// reads exactly the bytes its prefix names.
pub fn decode(bytes: &[u8]) {
    if let Some(message) = top(bytes) {
        assert_round_trips(&message);
    }
    delimited(bytes);
    nested(bytes);
}

/// `message_decode`, how a message nested in another is read: as a length-delimited
/// field it reads exactly what `merge_top_delimited` reads, into the same message, and
/// under any other wire type it is refused.
fn nested(bytes: &[u8]) {
    let mut top_buf = bytes;
    let mut top = Everything::default();
    let top = merge_top_delimited(&mut top, &mut top_buf).map(|()| top);

    let mut buf = bytes;
    let field = message_decode::<Everything>(
        WireType::LengthDelimited,
        &mut buf,
        DecodeContext::default(),
    );
    match (&top, &field) {
        (Ok(top), Ok(field)) => {
            assert_same(field, top);
            assert_eq!(buf.len(), top_buf.len(), "both read the same bytes");
        }
        (Err(_), Err(_)) => {}
        _ => panic!("a field and a top-level message disagree: {top:?} against {field:?}"),
    }

    for wire_type in [
        WireType::Varint,
        WireType::SixtyFourBit,
        WireType::StartGroup,
        WireType::EndGroup,
        WireType::ThirtyTwoBit,
    ] {
        let mut buf = bytes;
        let refused =
            message_decode::<Everything>(wire_type, &mut buf, DecodeContext::default()).is_err();
        assert!(refused, "a message read as {wire_type:?}");
    }
}

/// `merge_top` over `bytes`, the message if it decoded.
fn top(bytes: &[u8]) -> Option<Everything> {
    let mut message = Everything::default();
    merge_top(&mut message, bytes).ok().map(|()| message)
}

/// `merge_top_delimited`: on success it consumed the prefix and exactly the bytes the
/// prefix counts, and the trailing bytes made no difference.
fn delimited(bytes: &[u8]) {
    let mut buf = bytes;
    let mut message = Everything::default();
    let decoded = merge_top_delimited(&mut message, &mut buf);
    let Ok(()) = decoded else { return };

    let mut prefix = bytes;
    let length = decode_varint(&mut prefix).expect("a message that decoded had a prefix");
    let header = bytes.len() - prefix.len();
    let consumed = bytes.len() - buf.len();
    assert_eq!(
        consumed as u64,
        header as u64 + length,
        "read {consumed} bytes of a message whose prefix says {length} after {header}"
    );

    let body = &bytes[header..consumed];
    let alone = top(body).expect("the body decodes without what follows it");
    assert_same(&alone, &message);
    assert_round_trips(&message);
}

/// A message, as the structured target: encode then decode is the identity, through
/// `merge_top`, `merge_top_delimited` and `message_decode`.
pub fn round_trip(message: &Everything) {
    assert_round_trips(message);

    let delimited = message.encode_length_delimited_to_vec();
    let mut back = Everything::default();
    merge_top_delimited(&mut back, delimited.as_slice()).expect("its own delimited encoding");
    assert_same(&back, message);

    // As a field: what a nested message goes through.
    let mut buf = delimited.as_slice();
    let nested: Everything = message_decode(
        WireType::LengthDelimited,
        &mut buf,
        DecodeContext::default(),
    )
    .expect("its own encoding as a field");
    assert!(!buf.has_remaining(), "bytes left after the field");
    assert_same(&nested, message);

    // Trailing bytes after the prefix's length are never read.
    let mut followed = delimited.clone();
    followed.extend_from_slice(&[0x08, 0x96, 0x01]);
    let mut buf = followed.as_slice();
    let mut back = Everything::default();
    merge_top_delimited(&mut back, &mut buf).expect("its own delimited encoding");
    assert_eq!(buf.len(), 3, "a byte past the prefix's length was read");

    // Nor does a prefix that claims more than there is decode.
    let mut short = Vec::new();
    encode_varint(message.encoded_len() as u64 + 1, &mut short);
    message.encode_raw(&mut short);
    assert!(merge_top_delimited(&mut Everything::default(), short.as_slice()).is_err());
}

fn assert_round_trips(message: &Everything) {
    let encoded = message.encode_to_vec();
    assert_eq!(encoded.len(), message.encoded_len());
    let back = top(&encoded)
        .unwrap_or_else(|| panic!("{message:?} does not decode from its own encoding"));
    assert_same(&back, message);
}

/// Equal, a NaN equal to a NaN: bytes may carry one, and both sides then hold it.
#[track_caller]
fn assert_same(left: &Everything, right: &Everything) {
    let canonical = |message: &Everything| {
        let mut message = message.clone();
        if message.ratio.is_nan() {
            message.ratio = 0.0;
        }
        if message.small.is_nan() {
            message.small = 0.0;
        }
        message
    };
    assert_eq!(
        left.ratio.is_nan(),
        right.ratio.is_nan(),
        "{left:?} != {right:?}"
    );
    assert_eq!(
        left.small.is_nan(),
        right.small.is_nan(),
        "{left:?} != {right:?}"
    );
    assert_eq!(canonical(left), canonical(right));
}

#[cfg(test)]
mod strategy {
    use chrono::TimeZone;
    use proptest::prelude::*;

    use super::*;
    use crate::fuzzing::queryable::strategy::json;

    /// JSON whose numbers survive `google.protobuf.Value`'s doubles: integers within
    /// 2^53, and finite fractions.
    fn proto_json() -> impl Strategy<Value = Value> {
        json().prop_map(exact)
    }

    fn exact(value: Value) -> Value {
        match value {
            Value::Number(n) => {
                let f = n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0);
                let f = (f % 1e15 * 4.0).round() / 4.0;
                if f.fract() != 0.0 {
                    Value::from(f)
                } else if f < 0.0 {
                    Value::from(f as i64)
                } else {
                    Value::from(f as u64)
                }
            }
            Value::Array(items) => Value::Array(items.into_iter().map(exact).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (key, exact(value)))
                    .collect(),
            ),
            other => other,
        }
    }

    fn inner() -> impl Strategy<Value = Inner> {
        (any::<String>(), prop::collection::vec(any::<u32>(), 0..4))
            .prop_map(|(name, sizes)| Inner { name, sizes })
    }

    fn color() -> impl Strategy<Value = Color> {
        prop_oneof![Just(Color::Red), Just(Color::Green)]
    }

    fn at() -> impl Strategy<Value = DateTime<Utc>> {
        // The well-known Timestamp's range: years 1 to 9999.
        (-62_135_596_800i64..=253_402_300_799, 0u32..1_000_000_000)
            .prop_map(|(seconds, nanos)| Utc.timestamp_opt(seconds, nanos).unwrap())
    }

    fn finite() -> impl Strategy<Value = f64> {
        any::<f64>().prop_filter("finite", |f| f.is_finite())
    }

    pub fn everything() -> impl Strategy<Value = Everything> {
        let first = (
            inner(),
            any::<Option<i64>>(),
            prop::collection::vec(any::<i32>(), 0..4),
            prop::collection::btree_map(any::<String>(), any::<i64>(), 0..3),
            at(),
            color(),
            prop::collection::vec(inner(), 0..3),
            any::<Option<String>>(),
            prop::collection::vec(any::<u8>(), 0..8),
            finite(),
            any::<bool>(),
        );
        let second = (
            prop::collection::hash_map(any::<String>(), inner(), 0..3),
            proto_json(),
            prop::collection::btree_map(any::<String>(), proto_json(), 0..3),
            prop_oneof![
                inner().prop_map(Choice::Picked),
                any::<String>().prop_map(Choice::Label)
            ],
            any::<u128>().prop_map(Uuid::from_u128),
            prop::collection::vec(any::<u8>(), 0..8).prop_map(Bytes::from),
            any::<u64>(),
            any::<f32>().prop_filter("finite", |f| f.is_finite()),
            prop::collection::vec(color(), 0..4),
            prop::collection::btree_map(any::<String>(), color(), 0..3),
        );
        let third = (
            prop::option::of(color()),
            prop::option::of(at()),
            prop::collection::hash_map(any::<u32>(), proto_json(), 0..3),
            prop::option::of(inner()),
            any::<u32>(),
            any::<i32>(),
        );
        (first, second, third).prop_map(
            |(
                (inner, count, numbers, counts, at, color, items, note, blob, ratio, flag),
                (named, extra, attributes, choice, id, raw, big, small, levels, by_color),
                (maybe_color, when, values, maybe_inner, unsigned, signed),
            )| Everything {
                inner,
                count,
                numbers,
                counts,
                at,
                color,
                items,
                note,
                blob,
                ratio,
                flag,
                named,
                extra,
                attributes: attributes.into_iter().collect(),
                choice,
                id,
                raw,
                big,
                small,
                levels,
                by_color,
                maybe_color,
                when,
                values,
                maybe_inner,
                unsigned,
                signed,
            },
        )
    }

    /// Bytes that look like messages: a valid encoding, cut, spliced, with a byte
    /// changed or a length prefix in front, mixed with plain noise.
    pub fn bytes() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            2 => prop::collection::vec(any::<u8>(), 0..64),
            2 => (everything(), any::<prop::sample::Index>(), any::<u8>()).prop_map(
                |(message, at, byte)| {
                    let mut bytes = message.encode_to_vec();
                    if !bytes.is_empty() {
                        let i = at.index(bytes.len());
                        bytes[i] = byte;
                    }
                    bytes
                }
            ),
            1 => (everything(), any::<prop::sample::Index>()).prop_map(|(message, at)| {
                let bytes = message.encode_to_vec();
                let end = at.index(bytes.len() + 1);
                bytes[..end].to_vec()
            }),
            2 => (everything(), prop::collection::vec(any::<u8>(), 0..8), any::<i8>())
                .prop_map(|(message, tail, skew)| {
                    let body = message.encode_to_vec();
                    let mut bytes = Vec::new();
                    let length = (body.len() as i64 + i64::from(skew % 3)).max(0);
                    encode_varint(length as u64, &mut bytes);
                    bytes.extend(body);
                    bytes.extend(tail);
                    bytes
                }),
            1 => (everything(), everything()).prop_map(|(a, b)| {
                let mut bytes = a.encode_to_vec();
                bytes.extend(b.encode_to_vec());
                bytes
            }),
        ]
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn any_message_round_trips(message in strategy::everything()) {
            round_trip(&message);
        }

        #[test]
        fn any_bytes_decode_or_are_refused(bytes in strategy::bytes()) {
            decode(&bytes);
        }
    }

    #[test]
    fn the_default_message_round_trips() {
        round_trip(&Everything::default());
        decode(&[]);
        decode(&[0]);
    }
}
