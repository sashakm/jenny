//! The spike behind ADR-021's first decision: a hand-written `prost::Message`, calling
//! `::prost::encoding` the way prost-derive's expansion does, interoperates with the
//! types prost-build generates from the equivalent `.proto`, in both directions.
//!
//! The Rust side is what `#[derive(Dto)]` has to produce for plain Rust types: a nested
//! struct that is not an `Option`, `Option<i64>`, `Vec`s, a `BTreeMap`, a
//! `DateTime<Utc>` and a Rust enum without a zero value. The reference is
//! `protobuf/spike_v1_reference.rs`, generated from `protobuf/spike.v1.proto` (see
//! `protobuf/README.md`); only its messages `Inner` and `Outer` and the enum `Color`
//! are used here, and the fields 9 and up are left at their defaults.

#[allow(clippy::all, dead_code)]
mod reference {
    include!("protobuf/spike_v1_reference.rs");
}

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, TimeZone, Utc};
use prost::Message;
use prost::bytes::{Buf, BufMut};
use prost::encoding::{self, DecodeContext, WireType};

#[derive(Debug, Default, Clone, PartialEq)]
struct Inner {
    name: String,
    sizes: Vec<u32>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum Color {
    #[default]
    Red,
    Green,
}

impl Color {
    fn number(self) -> i32 {
        match self {
            Color::Red => 1,
            Color::Green => 2,
        }
    }

    fn from_number(n: i32) -> Result<Self, prost::DecodeError> {
        match n {
            1 => Ok(Color::Red),
            2 => Ok(Color::Green),
            // 0 is COLOR_UNSPECIFIED, which this Rust type has no value for.
            other => Err(decode_error(format!("invalid Color value {other}"))),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Outer {
    inner: Inner,
    count: Option<i64>,
    numbers: Vec<i32>,
    counts: BTreeMap<String, i64>,
    at: DateTime<Utc>,
    color: Color,
    items: Vec<Inner>,
    note: Option<String>,
}

#[allow(deprecated)]
fn decode_error(message: String) -> prost::DecodeError {
    prost::DecodeError::new(message)
}

impl Message for Inner {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        if !self.name.is_empty() {
            encoding::string::encode(1, &self.name, buf);
        }
        encoding::uint32::encode_packed(2, &self.sizes, buf);
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), prost::DecodeError> {
        match tag {
            1 => encoding::string::merge(wire_type, &mut self.name, buf, ctx),
            2 => encoding::uint32::merge_repeated(wire_type, &mut self.sizes, buf, ctx),
            _ => encoding::skip_field(wire_type, tag, buf, ctx),
        }
    }

    fn encoded_len(&self) -> usize {
        (if self.name.is_empty() {
            0
        } else {
            encoding::string::encoded_len(1, &self.name)
        }) + encoding::uint32::encoded_len_packed(2, &self.sizes)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

fn timestamp(at: &DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.timestamp(),
        nanos: at.timestamp_subsec_nanos() as i32,
    }
}

impl Message for Outer {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        encoding::message::encode(1, &self.inner, buf);
        if let Some(count) = &self.count {
            encoding::int64::encode(2, count, buf);
        }
        encoding::int32::encode_packed(3, &self.numbers, buf);
        encoding::btree_map::encode(
            encoding::string::encode,
            encoding::string::encoded_len,
            encoding::int64::encode,
            encoding::int64::encoded_len,
            4,
            &self.counts,
            buf,
        );
        encoding::message::encode(5, &timestamp(&self.at), buf);
        encoding::int32::encode(6, &self.color.number(), buf);
        encoding::message::encode_repeated(7, &self.items, buf);
        if let Some(note) = &self.note {
            encoding::string::encode(8, note, buf);
        }
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), prost::DecodeError> {
        match tag {
            1 => encoding::message::merge(wire_type, &mut self.inner, buf, ctx),
            2 => {
                let count = self.count.get_or_insert(0);
                encoding::int64::merge(wire_type, count, buf, ctx)
            }
            3 => encoding::int32::merge_repeated(wire_type, &mut self.numbers, buf, ctx),
            4 => encoding::btree_map::merge(
                encoding::string::merge,
                encoding::int64::merge,
                &mut self.counts,
                buf,
                ctx,
            ),
            5 => {
                let mut at = timestamp(&self.at);
                encoding::message::merge(wire_type, &mut at, buf, ctx)?;
                self.at = DateTime::from_timestamp(at.seconds, at.nanos as u32)
                    .ok_or_else(|| decode_error("timestamp out of range".into()))?;
                Ok(())
            }
            6 => {
                let mut number = 0;
                encoding::int32::merge(wire_type, &mut number, buf, ctx)?;
                self.color = Color::from_number(number)?;
                Ok(())
            }
            7 => encoding::message::merge_repeated(wire_type, &mut self.items, buf, ctx),
            8 => {
                let note = self.note.get_or_insert_with(String::new);
                encoding::string::merge(wire_type, note, buf, ctx)
            }
            _ => encoding::skip_field(wire_type, tag, buf, ctx),
        }
    }

    fn encoded_len(&self) -> usize {
        encoding::message::encoded_len(1, &self.inner)
            + self
                .count
                .as_ref()
                .map_or(0, |count| encoding::int64::encoded_len(2, count))
            + encoding::int32::encoded_len_packed(3, &self.numbers)
            + encoding::btree_map::encoded_len(
                encoding::string::encoded_len,
                encoding::int64::encoded_len,
                4,
                &self.counts,
            )
            + encoding::message::encoded_len(5, &timestamp(&self.at))
            + encoding::int32::encoded_len(6, &self.color.number())
            + encoding::message::encoded_len_repeated(7, &self.items)
            + self
                .note
                .as_ref()
                .map_or(0, |note| encoding::string::encoded_len(8, note))
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

fn sample() -> Outer {
    Outer {
        inner: Inner {
            name: "inner".into(),
            sizes: vec![1, 300, 70_000],
        },
        count: Some(-5),
        numbers: vec![-1, 0, 1, i32::MAX],
        counts: BTreeMap::from([("a".into(), 1), ("b".into(), -2), ("zero".into(), 0)]),
        at: Utc.with_ymd_and_hms(2026, 12, 2, 10, 30, 0).unwrap()
            + chrono::Duration::nanoseconds(123_456_789),
        color: Color::Green,
        items: vec![
            Inner {
                name: "first".into(),
                sizes: vec![],
            },
            Inner::default(),
        ],
        note: Some(String::new()),
    }
}

fn reference_inner(inner: &Inner) -> reference::Inner {
    reference::Inner {
        name: inner.name.clone(),
        sizes: inner.sizes.clone(),
    }
}

fn expected_reference(outer: &Outer) -> reference::Outer {
    reference::Outer {
        inner: Some(reference_inner(&outer.inner)),
        count: outer.count,
        numbers: outer.numbers.clone(),
        counts: outer.counts.clone().into_iter().collect::<HashMap<_, _>>(),
        at: Some(timestamp(&outer.at)),
        color: outer.color.number(),
        items: outer.items.iter().map(reference_inner).collect(),
        note: outer.note.clone(),
        ..Default::default()
    }
}

#[test]
fn hand_written_encoding_is_read_by_prost_build_types() {
    let ours = sample();
    let bytes = ours.encode_to_vec();
    assert_eq!(bytes.len(), ours.encoded_len());

    let theirs = reference::Outer::decode(bytes.as_slice()).unwrap();
    assert_eq!(theirs, expected_reference(&ours));
}

#[test]
fn prost_build_encoding_is_read_by_hand_written_impl() {
    let ours = sample();
    let bytes = expected_reference(&ours).encode_to_vec();

    assert_eq!(Outer::decode(bytes.as_slice()).unwrap(), ours);
}

#[test]
fn absent_and_default_values_round_trip_both_ways() {
    let ours = Outer {
        color: Color::Red,
        ..Outer::default()
    };
    let theirs = reference::Outer::decode(ours.encode_to_vec().as_slice()).unwrap();
    assert_eq!(theirs, expected_reference(&ours));
    assert_eq!(
        Outer::decode(theirs.encode_to_vec().as_slice()).unwrap(),
        ours
    );
}

#[test]
fn an_unspecified_enum_value_is_refused() {
    let theirs = reference::Outer {
        color: reference::Color::Unspecified as i32,
        ..expected_reference(&sample())
    };
    // proto3 leaves a zero enum off the wire, so prost-build never writes it; write
    // the field explicitly, as another implementation may.
    let mut bytes = theirs.encode_to_vec();
    encoding::int32::encode(6, &0, &mut bytes);

    let error = Outer::decode(bytes.as_slice()).unwrap_err();
    assert!(
        error.to_string().contains("invalid Color value 0"),
        "{error}"
    );
}
