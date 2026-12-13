//! jenny-core's fuzz targets (ADR-036).
//!
//! Each target is a function that takes raw input and asserts the parser's invariants
//! by panicking. The property tests beside them (`proptest`, in `cargo test`) and
//! `cargo-fuzz`'s libFuzzer targets call the same functions. The table of every target
//! is ADR-036's.

pub mod caller;
pub mod credentials;
pub mod criteria;
pub mod member;
pub mod queryable;

#[cfg(feature = "protobuf")]
pub mod codec;

use crate::domain::DomainError;

/// A parser's refusal must be the client's fault: `Invalid`, a `400`, never an
/// internal error or anything a retry could fix.
#[track_caller]
pub fn assert_refused_as_invalid(error: &DomainError) {
    assert!(
        matches!(error, DomainError::Invalid { .. }),
        "refused with {error:?}, not as invalid input"
    );
}

/// The case count of a property test: `PROPTEST_CASES` when set, else `default`, the
/// count that keeps `just test-all` within its budget (ADR-036).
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
