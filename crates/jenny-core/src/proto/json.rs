//! Serde helpers that make a DTO's JSON its protobuf contract's JSON (ADR-021).
//!
//! serde and proto3 JSON disagree on two kinds of field, so under `protobuf` the derive
//! asks for one of these on each such field, alone or wrapped in an `Option`, a `Vec`
//! or a map's values:
//!
//! | Field | serde alone writes | proto3 JSON | With the helper |
//! |---|---|---|---|
//! | `Vec<u8>`, `bytes::Bytes` | `[1, 2, 255]` | `"AQL/"` | [`bytes`]: writes base64; reads base64 (standard or URL-safe, padded or not), or the array |
//! | `i64`, `u64` | `123` | `"123"` | [`int64`]: writes the number, which proto3 readers accept; reads a number or a string |
//!
//! ```ignore
//! #[derive(Default, Serialize, Deserialize, Dto)]
//! struct Upload {
//!     #[dto(tag = 1)]
//!     #[serde(with = "jenny::proto::json::bytes")]
//!     content: Vec<u8>,
//!     #[dto(tag = 2)]
//!     #[serde(with = "jenny::proto::json::int64", default)]
//!     size: Option<u64>,
//! }
//! ```
//!
//! An `Option` field needs serde's `default` as well: with `with`, serde no longer
//! takes a missing field as `None`, and proto3 JSON leaves unset fields out.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use prost::bytes::Bytes;
use serde::de::{self, Deserialize, Deserializer, SeqAccess, Visitor};
use serde::ser::{Serialize, Serializer};

/// A field's value that a helper module knows how to write and read, in every shape
/// the derive maps: the value itself, or it in an `Option`, a `Vec` or a map's values.
pub trait Proto3Json<Rule>: Sized {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

/// `Serialize` for a borrowed value, through its rule.
struct Ser<'a, T, Rule>(&'a T, PhantomData<Rule>);

impl<T: Proto3Json<Rule>, Rule> Serialize for Ser<'_, T, Rule> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// `Deserialize` for a value, through its rule.
struct De<T, Rule>(T, PhantomData<Rule>);

impl<'de, T: Proto3Json<Rule>, Rule> Deserialize<'de> for De<T, Rule> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(|value| De(value, PhantomData))
    }
}

/// `Option<T>`, `Vec<T>` and maps of `T`, for a rule whose leaves are `T`.
macro_rules! wrappers {
    ($rule:ty, $marker:ident) => {
        impl<T: $marker> Proto3Json<$rule> for Option<T> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    Some(value) => serializer.serialize_some(&Ser::<T, $rule>(value, PhantomData)),
                    None => serializer.serialize_none(),
                }
            }

            fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(Option::<De<T, $rule>>::deserialize(deserializer)?.map(|value| value.0))
            }
        }

        impl<T: $marker> Proto3Json<$rule> for Vec<T> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(self.iter().map(|value| Ser::<T, $rule>(value, PhantomData)))
            }

            fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(Vec::<De<T, $rule>>::deserialize(deserializer)?
                    .into_iter()
                    .map(|value| value.0)
                    .collect())
            }
        }

        impl<K, T, H> Proto3Json<$rule> for HashMap<K, T, H>
        where
            K: Serialize + for<'de> Deserialize<'de> + Eq + Hash,
            T: $marker,
            H: BuildHasher + Default,
        {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map(
                    self.iter()
                        .map(|(key, value)| (key, Ser::<T, $rule>(value, PhantomData))),
                )
            }

            fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(HashMap::<K, De<T, $rule>, H>::deserialize(deserializer)?
                    .into_iter()
                    .map(|(key, value)| (key, value.0))
                    .collect())
            }
        }

        impl<K, T> Proto3Json<$rule> for BTreeMap<K, T>
        where
            K: Serialize + for<'de> Deserialize<'de> + Ord,
            T: $marker,
        {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map(
                    self.iter()
                        .map(|(key, value)| (key, Ser::<T, $rule>(value, PhantomData))),
                )
            }

            fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(BTreeMap::<K, De<T, $rule>>::deserialize(deserializer)?
                    .into_iter()
                    .map(|(key, value)| (key, value.0))
                    .collect())
            }
        }
    };
}

/// `bytes` fields: base64 out, base64 or an array of numbers in.
pub mod bytes {
    use super::*;

    /// The rule `#[serde(with = "jenny::proto::json::bytes")]` selects.
    pub enum Base64 {}

    /// `Vec<u8>` and `bytes::Bytes`.
    pub trait BytesLeaf: Proto3Json<Base64> {}
    impl BytesLeaf for Vec<u8> {}
    impl BytesLeaf for Bytes {}

    wrappers!(Base64, BytesLeaf);

    const LENIENT: GeneralPurposeConfig =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    const STANDARD: GeneralPurpose = GeneralPurpose::new(&base64::alphabet::STANDARD, LENIENT);
    const URL_SAFE: GeneralPurpose = GeneralPurpose::new(&base64::alphabet::URL_SAFE, LENIENT);

    fn encode(value: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(value)
    }

    /// proto3 JSON readers accept either alphabet, with or without padding.
    fn decode<E: de::Error>(text: &str) -> Result<Vec<u8>, E> {
        STANDARD
            .decode(text)
            .or_else(|_| URL_SAFE.decode(text))
            .map_err(|_| E::custom("invalid base64"))
    }

    struct BytesVisitor;

    impl<'de> Visitor<'de> for BytesVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("base64 text or an array of bytes")
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<Vec<u8>, E> {
            decode(text)
        }

        fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Vec<u8>, E> {
            Ok(bytes.to_vec())
        }

        fn visit_byte_buf<E: de::Error>(self, bytes: Vec<u8>) -> Result<Vec<u8>, E> {
            Ok(bytes)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
            let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
            while let Some(byte) = seq.next_element::<u8>()? {
                bytes.push(byte);
            }
            Ok(bytes)
        }
    }

    impl Proto3Json<Base64> for Vec<u8> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&encode(self))
        }

        fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(BytesVisitor)
        }
    }

    impl Proto3Json<Base64> for Bytes {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&encode(self))
        }

        fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(BytesVisitor).map(Bytes::from)
        }
    }

    pub fn serialize<T: Proto3Json<Base64>, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.serialize(serializer)
    }

    pub fn deserialize<'de, T: Proto3Json<Base64>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        T::deserialize(deserializer)
    }
}

/// 64-bit integer fields: a number out, a number or a decimal string in.
pub mod int64 {
    use super::*;

    /// The rule `#[serde(with = "jenny::proto::json::int64")]` selects.
    pub enum Int64 {}

    /// `i64` and `u64`.
    pub trait Int64Leaf: Proto3Json<Int64> {}
    impl Int64Leaf for i64 {}
    impl Int64Leaf for u64 {}

    wrappers!(Int64, Int64Leaf);

    struct IntVisitor<T>(PhantomData<T>);

    impl<'de, T> Visitor<'de> for IntVisitor<T>
    where
        T: TryFrom<i64> + TryFrom<u64> + std::str::FromStr,
    {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a 64-bit integer, as a number or a decimal string")
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> Result<T, E> {
            T::try_from(value).map_err(|_| E::custom("integer out of range"))
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<T, E> {
            T::try_from(value).map_err(|_| E::custom("integer out of range"))
        }

        /// proto3 JSON allows an integral number in exponent notation, such as `1e3`.
        fn visit_f64<E: de::Error>(self, value: f64) -> Result<T, E> {
            if value.fract() != 0.0 || !value.is_finite() {
                return Err(E::custom("not an integer"));
            }
            if value < 0.0 {
                self.visit_i64(value as i64)
            } else {
                self.visit_u64(value as u64)
            }
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<T, E> {
            text.parse()
                .map_err(|_| E::custom("not a 64-bit integer in decimal"))
        }
    }

    impl Proto3Json<Int64> for i64 {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_i64(*self)
        }

        fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(IntVisitor(PhantomData))
        }
    }

    impl Proto3Json<Int64> for u64 {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_u64(*self)
        }

        fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(IntVisitor(PhantomData))
        }
    }

    pub fn serialize<T: Proto3Json<Int64>, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.serialize(serializer)
    }

    pub fn deserialize<'de, T: Proto3Json<Int64>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        T::deserialize(deserializer)
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::*;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Sample {
        #[serde(with = "super::bytes")]
        blob: Vec<u8>,
        #[serde(with = "super::bytes", default)]
        maybe: Option<Bytes>,
        #[serde(with = "super::bytes", default)]
        many: Vec<Vec<u8>>,
        #[serde(with = "super::bytes", default)]
        named: BTreeMap<String, Bytes>,
        #[serde(with = "super::int64")]
        big: u64,
        #[serde(with = "super::int64", default)]
        small: Option<i64>,
        #[serde(with = "super::int64", default)]
        list: Vec<i64>,
        #[serde(with = "super::int64", default)]
        counts: HashMap<String, u64>,
    }

    fn sample() -> Sample {
        Sample {
            blob: vec![1, 2, 255],
            maybe: Some(Bytes::from_static(b"hi")),
            many: vec![vec![], vec![0]],
            named: BTreeMap::from([("k".into(), Bytes::from_static(&[251, 255]))]),
            big: u64::MAX,
            small: Some(-5),
            list: vec![i64::MIN, 0],
            counts: HashMap::from([("n".into(), 7)]),
        }
    }

    #[test]
    fn bytes_are_written_as_base64_and_integers_as_numbers() {
        let written = serde_json::to_value(sample()).unwrap();
        assert_eq!(
            written,
            json!({
                "blob": "AQL/",
                "maybe": "aGk=",
                "many": ["", "AA=="],
                "named": {"k": "+/8="},
                "big": 18_446_744_073_709_551_615u64,
                "small": -5,
                "list": [i64::MIN, 0],
                "counts": {"n": 7},
            })
        );
        let read: Sample = serde_json::from_value(written).unwrap();
        assert_eq!(read, sample());
    }

    #[test]
    fn what_a_proto3_json_writer_writes_is_read() {
        let read: Sample = serde_json::from_value(json!({
            "blob": "AQL_",
            "maybe": "aGk",
            "many": ["", "AA"],
            "named": {"k": "-_8"},
            "big": "18446744073709551615",
            "small": "-5",
            "list": ["-9223372036854775808", 0],
            "counts": {"n": "7"},
        }))
        .unwrap();
        assert_eq!(read, sample());
    }

    #[test]
    fn unset_fields_and_serde_s_own_byte_arrays_are_read() {
        let read: Sample = serde_json::from_value(json!({
            "blob": [1, 2, 255],
            "big": 1e3,
        }))
        .unwrap();
        assert_eq!(read.blob, vec![1, 2, 255]);
        assert_eq!(read.big, 1000);
        assert_eq!(read.maybe, None);
        assert_eq!(read.small, None);
    }

    #[test]
    fn malformed_values_are_refused() {
        for (field, value, message) in [
            ("blob", json!("not base64!"), "invalid base64"),
            ("big", json!("-1"), "not a 64-bit integer"),
            ("big", json!(-1), "out of range"),
            ("big", json!(1.5), "not an integer"),
            ("small", json!("12x"), "not a 64-bit integer"),
        ] {
            let mut input = json!({"blob": "", "big": 0});
            input[field] = value;
            let error = serde_json::from_value::<Sample>(input)
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{field}: {error}");
        }
    }
}
