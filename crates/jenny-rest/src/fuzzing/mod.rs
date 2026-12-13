//! jenny-rest's fuzz targets (ADR-036).
//!
//! Each target is a function that takes raw input and asserts its invariants by
//! panicking; the property tests beside them and `cargo-fuzz`'s libFuzzer targets call
//! the same functions. Each drives the adapter's own code (the `Body` extractor, the
//! stream routes) on a current-thread runtime of its own, so a
//! target is a plain synchronous function. The table of every target is ADR-036's.

pub mod body;
pub mod patch;
#[cfg(feature = "streams")]
pub mod resumption;

use std::future::Future;

use http::StatusCode;
use serde::{Deserialize, Serialize};

/// The DTO the targets read: a protobuf message with or without the `protobuf`
/// feature, as `#[derive(Dto)]` would make it.
#[derive(Clone, PartialEq, Serialize, Deserialize, prost::Message)]
pub struct Note {
    #[prost(string, tag = "1")]
    pub title: String,
    #[serde(default)]
    #[prost(string, repeated, tag = "2")]
    pub tags: Vec<String>,
    #[serde(default)]
    #[prost(uint32, tag = "3")]
    pub priority: u32,
}

/// Run `future` to completion on a runtime of its own.
pub fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime")
        .block_on(future)
}

/// A status a client's input may cause: never a 5xx.
#[track_caller]
pub fn assert_client_status(status: StatusCode, allowed: &[StatusCode]) {
    assert!(
        allowed.contains(&status),
        "answered {status}, expected one of {allowed:?}"
    );
}

/// The case count of a property test: `PROPTEST_CASES` when set, else `default`.
#[cfg(test)]
pub(crate) fn config(default: u32) -> proptest::test_runner::Config {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(default);
    proptest::test_runner::Config {
        cases,
        ..proptest::test_runner::Config::default()
    }
}

/// Generators the targets share.
#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;
    use serde_json::Value;

    /// Text a client might send: short words, JSON and pointer metacharacters, anything.
    pub fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => "[a-z]{0,8}",
            1 => "[ a-zA-Z0-9~/\"\\\\{}:,.-]{0,12}",
            1 => any::<String>(),
        ]
    }

    /// Any JSON value, a few levels deep.
    pub fn json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (0u32..10).prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            text().prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 16, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map(super::strategy::key(), inner, 0..4)
                    .prop_map(|map| Value::Object(map.into_iter().collect())),
            ]
        })
    }

    /// An object key: [`Note`](super::Note)'s fields, others, ones a pointer escapes.
    pub fn key() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => prop::sample::select(vec!["title", "tags", "priority", "id", "archived", "meta"])
                .prop_map(str::to_string),
            1 => prop::sample::select(vec!["", "a/b", "m~n", "~1", "0", "-"]).prop_map(str::to_string),
            1 => "[a-z]{1,4}",
        ]
    }
}
