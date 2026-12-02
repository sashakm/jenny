//! What `#[derive(Dto)]` emits calls into. Not a public API: the derive's output is.
//!
//! This is the one module that touches prost's `encoding` module, which prost marks
//! `#[doc(hidden)]` and meant for generated code (ADR-021, Decisions 1). Keeping every
//! such call here means a prost upgrade that changes it is fixed in one place, and the
//! round-trip tests against prost-build's own output say whether it has to be.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

use chrono::{DateTime, Utc};
use prost::Message;
use prost::bytes::Bytes;
use prost::encoding::{
    self, check_wire_type, decode_key, decode_varint, encode_key, encode_varint,
    encoded_len_varint, key_len,
};

use super::descriptor::{FieldType, Scalar, WellKnown};
use super::{ProtoEnum, ProtoMessage};

pub use prost;
pub use prost::DecodeError;
pub use prost::bytes::{Buf, BufMut};
pub use prost::encoding::{DecodeContext, WireType, skip_field};

/// A decode error carrying jenny's own description.
///
/// prost deprecated `DecodeError::new` in 0.14.2 and plans to remove it in its next
/// breaking release; until it offers a replacement, this is the only call to it.
#[cold]
#[allow(deprecated)]
pub fn decode_error(description: impl Into<std::borrow::Cow<'static, str>>) -> DecodeError {
    DecodeError::new(description)
}

/// The error for a field that is not an `Option`, has no serde default, and holds a
/// type with no proto3 default value Rust can represent (a message or an enum).
#[cold]
pub fn missing_field(message: &'static str, field: &'static str) -> DecodeError {
    let mut error = decode_error("required field is missing");
    error.push(message, field);
    error
}

/// A type that can be one value of a protobuf field.
///
/// `#[derive(Dto)]` implements it for its own types. A field's `Option`, `Vec` or map
/// is the field's label, read from the field's type by the derive, so it is not one of
/// these.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no protobuf mapping",
    label = "not a type a protobuf field can hold",
    note = "supported: String, bool, i32, i64, u32, u64, f32, f64, Vec<u8>, bytes::Bytes, \
            uuid::Uuid, chrono::DateTime<Utc>, serde_json::Value, \
            serde_json::Map<String, Value> and types deriving Dto, \
            each alone or in an Option, a Vec, a HashMap or a BTreeMap"
)]
pub trait ProtoValue: Sized {
    /// The field type it is described as.
    const TYPE: FieldType;
    /// Whether a field holding it, not in an `Option` and without a serde default, must
    /// be on the wire. True where proto3's default value has no Rust counterpart: an
    /// enum's 0 (`…_UNSPECIFIED`), an empty string as a UUID, and absent messages,
    /// which serde would refuse too.
    const REQUIRED: bool = false;

    /// Whether proto3 leaves this value off the wire in a field without presence.
    fn is_default(&self) -> bool {
        false
    }

    /// Write the value as field `tag`, whatever it is.
    fn encode_value(&self, tag: u32, buf: &mut impl BufMut);

    fn encoded_len_value(&self, tag: u32) -> usize;

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError>;

    /// Merge another occurrence of the field into this value: replace a scalar, merge
    /// a message.
    fn merge_value(
        &mut self,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        *self = Self::decode_value(wire_type, buf, ctx)?;
        Ok(())
    }

    /// The value of a map entry that left it out: proto3's default, if Rust has one.
    fn absent() -> Result<Self, DecodeError>;

    fn encode_repeated(values: &[Self], tag: u32, buf: &mut impl BufMut) {
        for value in values {
            value.encode_value(tag, buf);
        }
    }

    fn encoded_len_repeated(values: &[Self], tag: u32) -> usize {
        values
            .iter()
            .map(|value| value.encoded_len_value(tag))
            .sum()
    }

    fn merge_repeated(
        values: &mut Vec<Self>,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        values.push(Self::decode_value(wire_type, buf, ctx)?);
        Ok(())
    }
}

/// A type that can be a map's key: protobuf allows integers, `bool` and strings.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be a protobuf map key",
    note = "map keys are String, uuid::Uuid, bool, i32, i64, u32 or u64"
)]
pub trait ProtoMapKey: ProtoValue {}

/// Compile-time check the derive emits for a map's key type.
pub const fn assert_map_key<K: ProtoMapKey>() {}

/// Compile-time check the derive emits for each field type, so a type without a
/// mapping is reported at the field.
pub const fn assert_value<T: ProtoValue>() {}

macro_rules! packed_scalar {
    ($ty:ty, $module:ident, $scalar:ident, $zero:expr) => {
        impl ProtoValue for $ty {
            const TYPE: FieldType = FieldType::Scalar(Scalar::$scalar);

            fn is_default(&self) -> bool {
                *self == $zero
            }

            fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
                encoding::$module::encode(tag, self, buf);
            }

            fn encoded_len_value(&self, tag: u32) -> usize {
                encoding::$module::encoded_len(tag, self)
            }

            fn decode_value(
                wire_type: WireType,
                buf: &mut impl Buf,
                ctx: DecodeContext,
            ) -> Result<Self, DecodeError> {
                let mut value = $zero;
                encoding::$module::merge(wire_type, &mut value, buf, ctx)?;
                Ok(value)
            }

            fn absent() -> Result<Self, DecodeError> {
                Ok($zero)
            }

            fn encode_repeated(values: &[Self], tag: u32, buf: &mut impl BufMut) {
                encoding::$module::encode_packed(tag, values, buf);
            }

            fn encoded_len_repeated(values: &[Self], tag: u32) -> usize {
                encoding::$module::encoded_len_packed(tag, values)
            }

            fn merge_repeated(
                values: &mut Vec<Self>,
                wire_type: WireType,
                buf: &mut impl Buf,
                ctx: DecodeContext,
            ) -> Result<(), DecodeError> {
                encoding::$module::merge_repeated(wire_type, values, buf, ctx)
            }
        }
    };
}

packed_scalar!(i32, int32, Int32, 0);
packed_scalar!(i64, int64, Int64, 0);
packed_scalar!(u32, uint32, Uint32, 0);
packed_scalar!(u64, uint64, Uint64, 0);
packed_scalar!(f32, float, Float, 0.0);
packed_scalar!(f64, double, Double, 0.0);
packed_scalar!(bool, bool, Bool, false);

impl ProtoMapKey for i32 {}
impl ProtoMapKey for i64 {}
impl ProtoMapKey for u32 {}
impl ProtoMapKey for u64 {}
impl ProtoMapKey for bool {}
impl ProtoMapKey for String {}
impl ProtoMapKey for uuid::Uuid {}

impl ProtoValue for String {
    const TYPE: FieldType = FieldType::Scalar(Scalar::String);

    fn is_default(&self) -> bool {
        self.is_empty()
    }

    fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
        encoding::string::encode(tag, self, buf);
    }

    fn encoded_len_value(&self, tag: u32) -> usize {
        encoding::string::encoded_len(tag, self)
    }

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError> {
        let mut value = String::new();
        encoding::string::merge(wire_type, &mut value, buf, ctx)?;
        Ok(value)
    }

    fn absent() -> Result<Self, DecodeError> {
        Ok(String::new())
    }
}

macro_rules! bytes_value {
    ($ty:ty) => {
        impl ProtoValue for $ty {
            const TYPE: FieldType = FieldType::Scalar(Scalar::Bytes);

            fn is_default(&self) -> bool {
                self.is_empty()
            }

            fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
                encoding::bytes::encode(tag, self, buf);
            }

            fn encoded_len_value(&self, tag: u32) -> usize {
                encoding::bytes::encoded_len(tag, self)
            }

            fn decode_value(
                wire_type: WireType,
                buf: &mut impl Buf,
                ctx: DecodeContext,
            ) -> Result<Self, DecodeError> {
                let mut value = <$ty>::default();
                encoding::bytes::merge(wire_type, &mut value, buf, ctx)?;
                Ok(value)
            }

            fn absent() -> Result<Self, DecodeError> {
                Ok(<$ty>::default())
            }
        }
    };
}

bytes_value!(Vec<u8>);
bytes_value!(Bytes);

/// A UUID is its hyphenated, lower-case string, as serde writes it.
impl ProtoValue for uuid::Uuid {
    const TYPE: FieldType = FieldType::Scalar(Scalar::String);
    const REQUIRED: bool = true;

    fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
        let mut text = [0u8; uuid::fmt::Hyphenated::LENGTH];
        let text = self.hyphenated().encode_lower(&mut text);
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(text.len() as u64, buf);
        buf.put_slice(text.as_bytes());
    }

    fn encoded_len_value(&self, tag: u32) -> usize {
        let len = uuid::fmt::Hyphenated::LENGTH;
        key_len(tag) + encoded_len_varint(len as u64) + len
    }

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError> {
        let text = String::decode_value(wire_type, buf, ctx)?;
        uuid::Uuid::parse_str(&text).map_err(|_| decode_error("invalid UUID"))
    }

    fn absent() -> Result<Self, DecodeError> {
        Err(decode_error("invalid UUID"))
    }
}

/// The earliest and latest instants `google.protobuf.Timestamp` allows: years 1 to 9999.
const TIMESTAMP_SECONDS: std::ops::RangeInclusive<i64> = -62_135_596_800..=253_402_300_799;

fn timestamp(at: &DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.timestamp(),
        nanos: at.timestamp_subsec_nanos() as i32,
    }
}

impl ProtoValue for DateTime<Utc> {
    const TYPE: FieldType = FieldType::WellKnown(WellKnown::Timestamp);
    const REQUIRED: bool = true;

    fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
        encoding::message::encode(tag, &timestamp(self), buf);
    }

    fn encoded_len_value(&self, tag: u32) -> usize {
        encoding::message::encoded_len(tag, &timestamp(self))
    }

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError> {
        let mut at = prost_types::Timestamp::default();
        encoding::message::merge(wire_type, &mut at, buf, ctx)?;
        if !TIMESTAMP_SECONDS.contains(&at.seconds) || !(0..1_000_000_000).contains(&at.nanos) {
            return Err(decode_error("timestamp out of range"));
        }
        DateTime::from_timestamp(at.seconds, at.nanos as u32)
            .ok_or_else(|| decode_error("timestamp out of range"))
    }

    fn absent() -> Result<Self, DecodeError> {
        Ok(DateTime::UNIX_EPOCH)
    }
}

// `google.protobuf.Value`, `Struct` and `ListValue`, written by hand so that encoding
// never copies the tree into prost-types' structs. Decoding goes through prost-types,
// whose generated code applies prost's recursion limit to a nested value.

const VALUE_NULL: u32 = 1;
const VALUE_NUMBER: u32 = 2;
const VALUE_STRING: u32 = 3;
const VALUE_BOOL: u32 = 4;
const VALUE_STRUCT: u32 = 5;
const VALUE_LIST: u32 = 6;

/// JSON numbers are doubles in a `google.protobuf.Value`; an integer beyond 2^53 loses
/// precision.
fn number(number: &serde_json::Number) -> f64 {
    number.as_f64().unwrap_or_default()
}

fn value_body_len(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::Null => encoding::int32::encoded_len(VALUE_NULL, &0),
        Value::Bool(flag) => encoding::bool::encoded_len(VALUE_BOOL, flag),
        Value::Number(n) => encoding::double::encoded_len(VALUE_NUMBER, &number(n)),
        Value::String(text) => encoding::string::encoded_len(VALUE_STRING, text),
        Value::Array(items) => delimited_len(VALUE_LIST, list_body_len(items)),
        Value::Object(fields) => delimited_len(VALUE_STRUCT, struct_body_len(fields)),
    }
}

fn encode_value_body(value: &serde_json::Value, buf: &mut impl BufMut) {
    use serde_json::Value;
    match value {
        Value::Null => encoding::int32::encode(VALUE_NULL, &0, buf),
        Value::Bool(flag) => encoding::bool::encode(VALUE_BOOL, flag, buf),
        Value::Number(n) => encoding::double::encode(VALUE_NUMBER, &number(n), buf),
        Value::String(text) => encoding::string::encode(VALUE_STRING, text, buf),
        Value::Array(items) => {
            encode_key(VALUE_LIST, WireType::LengthDelimited, buf);
            encode_varint(list_body_len(items) as u64, buf);
            for item in items {
                encode_delimited_value(1, item, buf);
            }
        }
        Value::Object(fields) => {
            encode_key(VALUE_STRUCT, WireType::LengthDelimited, buf);
            encode_varint(struct_body_len(fields) as u64, buf);
            encode_struct_body(fields, buf);
        }
    }
}

fn delimited_len(tag: u32, body: usize) -> usize {
    key_len(tag) + encoded_len_varint(body as u64) + body
}

fn encode_delimited_value(tag: u32, value: &serde_json::Value, buf: &mut impl BufMut) {
    encode_key(tag, WireType::LengthDelimited, buf);
    encode_varint(value_body_len(value) as u64, buf);
    encode_value_body(value, buf);
}

fn list_body_len(items: &[serde_json::Value]) -> usize {
    items
        .iter()
        .map(|item| delimited_len(1, value_body_len(item)))
        .sum()
}

fn struct_entry_len(key: &String, value: &serde_json::Value) -> usize {
    encoding::string::encoded_len(1, key) + delimited_len(2, value_body_len(value))
}

fn struct_body_len(fields: &serde_json::Map<String, serde_json::Value>) -> usize {
    fields
        .iter()
        .map(|(key, value)| delimited_len(1, struct_entry_len(key, value)))
        .sum()
}

fn encode_struct_body(fields: &serde_json::Map<String, serde_json::Value>, buf: &mut impl BufMut) {
    for (key, value) in fields {
        encode_key(1, WireType::LengthDelimited, buf);
        encode_varint(struct_entry_len(key, value) as u64, buf);
        encoding::string::encode(1, key, buf);
        encode_delimited_value(2, value, buf);
    }
}

fn from_proto_value(value: prost_types::Value) -> Result<serde_json::Value, DecodeError> {
    use prost_types::value::Kind;
    Ok(match value.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(flag)) => serde_json::Value::Bool(flag),
        Some(Kind::StringValue(text)) => serde_json::Value::String(text),
        Some(Kind::NumberValue(n)) => serde_json::Value::Number(from_double(n)?),
        Some(Kind::ListValue(list)) => serde_json::Value::Array(
            list.values
                .into_iter()
                .map(from_proto_value)
                .collect::<Result<_, _>>()?,
        ),
        Some(Kind::StructValue(fields)) => serde_json::Value::Object(from_proto_struct(fields)?),
    })
}

/// A double back into a JSON number: an integral one within 2^53 as an integer, so
/// that `1` survives a round trip as `1`, not `1.0`.
fn from_double(n: f64) -> Result<serde_json::Number, DecodeError> {
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    if n.fract() == 0.0 && n.abs() <= EXACT {
        return Ok(if n < 0.0 {
            (n as i64).into()
        } else {
            (n as u64).into()
        });
    }
    serde_json::Number::from_f64(n)
        .ok_or_else(|| decode_error("a JSON number cannot be NaN or infinite"))
}

fn from_proto_struct(
    fields: prost_types::Struct,
) -> Result<serde_json::Map<String, serde_json::Value>, DecodeError> {
    fields
        .fields
        .into_iter()
        .map(|(key, value)| Ok((key, from_proto_value(value)?)))
        .collect()
}

impl ProtoValue for serde_json::Value {
    const TYPE: FieldType = FieldType::WellKnown(WellKnown::Value);

    fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
        encode_delimited_value(tag, self, buf);
    }

    fn encoded_len_value(&self, tag: u32) -> usize {
        delimited_len(tag, value_body_len(self))
    }

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError> {
        let mut value = prost_types::Value::default();
        encoding::message::merge(wire_type, &mut value, buf, ctx)?;
        from_proto_value(value)
    }

    /// An absent `Value` is JSON's `null`, as serde reads a missing one.
    fn absent() -> Result<Self, DecodeError> {
        Ok(serde_json::Value::Null)
    }
}

impl ProtoValue for serde_json::Map<String, serde_json::Value> {
    const TYPE: FieldType = FieldType::WellKnown(WellKnown::Struct);
    const REQUIRED: bool = true;

    fn encode_value(&self, tag: u32, buf: &mut impl BufMut) {
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(struct_body_len(self) as u64, buf);
        encode_struct_body(self, buf);
    }

    fn encoded_len_value(&self, tag: u32) -> usize {
        delimited_len(tag, struct_body_len(self))
    }

    fn decode_value(
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<Self, DecodeError> {
        let mut fields = prost_types::Struct::default();
        encoding::message::merge(wire_type, &mut fields, buf, ctx)?;
        from_proto_struct(fields)
    }

    fn merge_value(
        &mut self,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        self.extend(Self::decode_value(wire_type, buf, ctx)?);
        Ok(())
    }

    fn absent() -> Result<Self, DecodeError> {
        Ok(serde_json::Map::new())
    }
}

// Messages: the derive implements `ProtoValue` for each `Dto` by calling these.

/// Merge a length-delimited message into `message`, tracking which required fields
/// arrived. prost's `message::merge` applies its recursion limit.
pub fn merge_message<M: ProtoMessage>(
    wire_type: WireType,
    message: &mut M,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<(), DecodeError> {
    let mut tracked = Tracked { message, seen: 0 };
    encoding::message::merge(wire_type, &mut tracked, buf, ctx)?;
    let seen = tracked.seen;
    message_finish(tracked.message, seen)
}

fn message_finish<M: ProtoMessage>(message: &M, seen: u64) -> Result<(), DecodeError> {
    message.__finish(seen)
}

/// `Message::merge` for a top-level message: like prost's own, plus the check for
/// required fields once the buffer is done.
pub fn merge_top<M: ProtoMessage>(message: &mut M, mut buf: impl Buf) -> Result<(), DecodeError> {
    let ctx = DecodeContext::default();
    let mut seen = 0;
    while buf.has_remaining() {
        let (tag, wire_type) = decode_key(&mut buf)?;
        message.__merge_field(tag, wire_type, &mut buf, ctx.clone(), &mut seen)?;
    }
    message.__finish(seen)
}

/// `Message::merge_length_delimited`, with the same check.
pub fn merge_top_delimited<M: ProtoMessage>(
    message: &mut M,
    mut buf: impl Buf,
) -> Result<(), DecodeError> {
    merge_message(
        WireType::LengthDelimited,
        message,
        &mut buf,
        DecodeContext::default(),
    )
}

/// A message borrowed for one nested merge, counting the required fields it sees.
struct Tracked<'a, M> {
    message: &'a mut M,
    seen: u64,
}

impl<M: ProtoMessage> Message for Tracked<'_, M> {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        self.message.encode_raw(buf);
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        self.message
            .__merge_field(tag, wire_type, buf, ctx, &mut self.seen)
    }

    fn encoded_len(&self) -> usize {
        self.message.encoded_len()
    }

    fn clear(&mut self) {
        self.message.clear();
    }
}

pub fn message_encode<M: ProtoMessage>(message: &M, tag: u32, buf: &mut impl BufMut) {
    encoding::message::encode(tag, message, buf);
}

pub fn message_encoded_len<M: ProtoMessage>(message: &M, tag: u32) -> usize {
    encoding::message::encoded_len(tag, message)
}

pub fn message_decode<M: ProtoMessage>(
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<M, DecodeError> {
    let mut message = M::default();
    merge_message(wire_type, &mut message, buf, ctx)?;
    Ok(message)
}

// Enums: numbers on the wire, refused when 0 or unknown.

fn enum_from_number<E: ProtoEnum>(number: i32) -> Result<E, DecodeError> {
    E::from_number(number).ok_or_else(|| {
        let descriptor = E::descriptor();
        if number == 0 {
            decode_error(format!(
                "{} is {}, which is not a value",
                descriptor.name, descriptor.unspecified
            ))
        } else {
            decode_error(format!("{number} is not a value of {}", descriptor.name))
        }
    })
}

pub fn enum_encode<E: ProtoEnum>(value: &E, tag: u32, buf: &mut impl BufMut) {
    encoding::int32::encode(tag, &value.number(), buf);
}

pub fn enum_encoded_len<E: ProtoEnum>(value: &E, tag: u32) -> usize {
    encoding::int32::encoded_len(tag, &value.number())
}

pub fn enum_decode<E: ProtoEnum>(
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<E, DecodeError> {
    let mut number = 0;
    encoding::int32::merge(wire_type, &mut number, buf, ctx)?;
    enum_from_number(number)
}

/// An enum value a map entry left out is 0, `…_UNSPECIFIED`.
pub fn enum_absent<E: ProtoEnum>() -> Result<E, DecodeError> {
    enum_from_number(0)
}

fn enum_packed_body_len<E: ProtoEnum>(values: &[E]) -> usize {
    values
        .iter()
        .map(|value| encoded_len_varint(value.number() as i64 as u64))
        .sum()
}

pub fn enum_encode_repeated<E: ProtoEnum>(values: &[E], tag: u32, buf: &mut impl BufMut) {
    if values.is_empty() {
        return;
    }
    encode_key(tag, WireType::LengthDelimited, buf);
    encode_varint(enum_packed_body_len(values) as u64, buf);
    for value in values {
        encode_varint(value.number() as i64 as u64, buf);
    }
}

pub fn enum_encoded_len_repeated<E: ProtoEnum>(values: &[E], tag: u32) -> usize {
    if values.is_empty() {
        return 0;
    }
    delimited_len(tag, enum_packed_body_len(values))
}

/// Packed or not: a proto3 parser must accept both.
pub fn enum_merge_repeated<E: ProtoEnum>(
    values: &mut Vec<E>,
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<(), DecodeError> {
    if wire_type == WireType::LengthDelimited {
        encoding::merge_loop(values, buf, ctx, |values, buf, _ctx| {
            values.push(enum_from_number(decode_varint(buf)? as i32)?);
            Ok(())
        })
    } else {
        values.push(enum_decode(wire_type, buf, ctx)?);
        Ok(())
    }
}

// Field shapes: what the derive emits per field, by the shape of the field's type.

/// A field that is not an `Option`: left off the wire when proto3 says so.
pub fn singular_encode<T: ProtoValue>(value: &T, tag: u32, buf: &mut impl BufMut) {
    if !value.is_default() {
        value.encode_value(tag, buf);
    }
}

pub fn singular_encoded_len<T: ProtoValue>(value: &T, tag: u32) -> usize {
    if value.is_default() {
        0
    } else {
        value.encoded_len_value(tag)
    }
}

/// An `Option<T>`: on the wire exactly when it is `Some`, default or not.
pub fn optional_encode<T: ProtoValue>(value: &Option<T>, tag: u32, buf: &mut impl BufMut) {
    if let Some(value) = value {
        value.encode_value(tag, buf);
    }
}

pub fn optional_encoded_len<T: ProtoValue>(value: &Option<T>, tag: u32) -> usize {
    value
        .as_ref()
        .map_or(0, |value| value.encoded_len_value(tag))
}

pub fn optional_merge<T: ProtoValue>(
    value: &mut Option<T>,
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<(), DecodeError> {
    match value {
        Some(value) => value.merge_value(wire_type, buf, ctx),
        None => {
            *value = Some(T::decode_value(wire_type, buf, ctx)?);
            Ok(())
        }
    }
}

/// A map, `HashMap` or `BTreeMap`.
pub trait ProtoMap<K, V> {
    fn entries<'a>(&'a self) -> impl Iterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a;
    fn insert_entry(&mut self, key: K, value: V);
}

impl<K: Eq + Hash, V, S: std::hash::BuildHasher> ProtoMap<K, V> for HashMap<K, V, S> {
    fn entries<'a>(&'a self) -> impl Iterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a,
    {
        self.iter()
    }

    fn insert_entry(&mut self, key: K, value: V) {
        self.insert(key, value);
    }
}

impl<K: Ord, V> ProtoMap<K, V> for BTreeMap<K, V> {
    fn entries<'a>(&'a self) -> impl Iterator<Item = (&'a K, &'a V)>
    where
        K: 'a,
        V: 'a,
    {
        self.iter()
    }

    fn insert_entry(&mut self, key: K, value: V) {
        self.insert(key, value);
    }
}

fn entry_len<K: ProtoValue, V: ProtoValue>(key: &K, value: &V) -> usize {
    key.encoded_len_value(1) + value.encoded_len_value(2)
}

pub fn map_encode<K: ProtoMapKey, V: ProtoValue>(
    map: &impl ProtoMap<K, V>,
    tag: u32,
    buf: &mut impl BufMut,
) {
    for (key, value) in map.entries() {
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(entry_len(key, value) as u64, buf);
        key.encode_value(1, buf);
        value.encode_value(2, buf);
    }
}

pub fn map_encoded_len<K: ProtoMapKey, V: ProtoValue>(
    map: &impl ProtoMap<K, V>,
    tag: u32,
) -> usize {
    map.entries()
        .map(|(key, value)| delimited_len(tag, entry_len(key, value)))
        .sum()
}

/// One map entry; a key or value it leaves out is proto3's default for its type.
pub fn map_merge<K: ProtoMapKey, V: ProtoValue>(
    map: &mut impl ProtoMap<K, V>,
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<(), DecodeError> {
    check_wire_type(WireType::LengthDelimited, wire_type)?;
    let mut entry: (Option<K>, Option<V>) = (None, None);
    encoding::merge_loop(&mut entry, buf, ctx, |(key, value), buf, ctx| {
        let (tag, wire_type) = decode_key(buf)?;
        match tag {
            1 => optional_merge(key, wire_type, buf, ctx),
            2 => optional_merge(value, wire_type, buf, ctx),
            _ => encoding::skip_field(wire_type, tag, buf, ctx),
        }
    })?;
    let (key, value) = entry;
    let key = key.map_or_else(K::absent, Ok)?;
    let value = value.map_or_else(V::absent, Ok)?;
    map.insert_entry(key, value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: ProtoValue + PartialEq + std::fmt::Debug>(value: T) {
        let mut buf = Vec::new();
        value.encode_value(7, &mut buf);
        assert_eq!(buf.len(), value.encoded_len_value(7), "{value:?}");
        let mut slice = buf.as_slice();
        let (tag, wire_type) = decode_key(&mut slice).unwrap();
        assert_eq!(tag, 7);
        let decoded = T::decode_value(wire_type, &mut slice, DecodeContext::default()).unwrap();
        assert_eq!(decoded, value);
        assert!(slice.is_empty());
    }

    #[test]
    fn json_values_round_trip_through_google_protobuf_value() {
        for value in [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::json!(0),
            serde_json::json!(-12),
            serde_json::json!(1.5),
            serde_json::json!(""),
            serde_json::json!("text"),
            serde_json::json!([]),
            serde_json::json!([1, "two", null, [false], {"three": 3}]),
            serde_json::json!({}),
            serde_json::json!({"a": {"b": {"c": [1, 2.25]}}, "": null}),
        ] {
            round_trip(value);
        }
    }

    #[test]
    fn a_large_integer_comes_back_as_the_nearest_double() {
        let mut buf = Vec::new();
        serde_json::json!(9_007_199_254_740_993u64).encode_value(1, &mut buf);
        let mut slice = buf.as_slice();
        let (_, wire_type) = decode_key(&mut slice).unwrap();
        let decoded =
            serde_json::Value::decode_value(wire_type, &mut slice, DecodeContext::default())
                .unwrap();
        assert_eq!(decoded, serde_json::json!(9_007_199_254_740_992u64));
    }

    #[test]
    fn scalars_uuids_and_timestamps_round_trip() {
        round_trip(-1i32);
        round_trip(u64::MAX);
        round_trip(0.25f32);
        round_trip(String::from("été"));
        round_trip(vec![0u8, 255]);
        round_trip(Bytes::from_static(b"abc"));
        round_trip(uuid::Uuid::new_v4());
        round_trip(DateTime::from_timestamp(-1, 999_999_999).unwrap());
        round_trip(DateTime::from_timestamp(253_402_300_799, 0).unwrap());
    }

    #[test]
    fn a_timestamp_beyond_the_well_known_range_is_refused() {
        let mut buf = Vec::new();
        encoding::message::encode(
            1,
            &prost_types::Timestamp {
                seconds: 253_402_300_800,
                nanos: 0,
            },
            &mut buf,
        );
        let mut slice = buf.as_slice();
        let (_, wire_type) = decode_key(&mut slice).unwrap();
        let error = DateTime::<Utc>::decode_value(wire_type, &mut slice, DecodeContext::default())
            .unwrap_err();
        assert!(error.to_string().contains("out of range"), "{error}");
    }

    #[test]
    fn deeply_nested_values_hit_the_recursion_limit() {
        let mut value = serde_json::json!(1);
        for _ in 0..200 {
            value = serde_json::json!([value]);
        }
        let mut buf = Vec::new();
        value.encode_value(1, &mut buf);
        let mut slice = buf.as_slice();
        let (_, wire_type) = decode_key(&mut slice).unwrap();
        let error =
            serde_json::Value::decode_value(wire_type, &mut slice, DecodeContext::default())
                .unwrap_err();
        assert!(error.to_string().contains("recursion"), "{error}");
    }
}
