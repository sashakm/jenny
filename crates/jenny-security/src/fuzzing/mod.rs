//! jenny-security's fuzz targets (ADR-036).
//!
//! Each target is a function that takes raw input and asserts its invariants by
//! panicking; the property tests beside them and `cargo-fuzz`'s libFuzzer targets call
//! the same functions. Keys, tokens and certificates are made in-process (the
//! repository's test keys, `rcgen`), and the one network peer, the identity provider
//! serving a JWKS, is a listener on `127.0.0.1` of the targets' own. An async path runs
//! on a current-thread runtime the target makes, so every target is a plain synchronous
//! function. The table of every target is ADR-036's.

pub mod cedar;
pub mod certificate;
pub mod identity;
pub mod jwt;
pub mod signed_key;

use std::future::Future;

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// The repository's test keys, as PKCS#8 PEM (RSA: 2048 and 1024 bits).
pub mod keys {
    pub const ED25519: &[u8] = include_bytes!("../../../../docs/data/test-keys/ed25519.pem");
    pub const P256: &[u8] = include_bytes!("../../../../docs/data/test-keys/p256.pem");
    pub const P384: &[u8] = include_bytes!("../../../../docs/data/test-keys/p384.pem");
    pub const RSA_2048: &[u8] = include_bytes!("../../../../docs/data/private_rsa_key.pem");
    pub const RSA_1024: &[u8] = include_bytes!("../../../../docs/data/test-keys/rsa1024.pem");
}

/// Run `future` to completion on a runtime of its own.
pub fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime")
        .block_on(future)
}

/// base64url as a lenient reader takes it: padding or none, unused trailing bits
/// ignored. A JWS segment is never padded, but a reader that says whether a string is
/// shaped like one must not care.
pub fn base64url(text: &str) -> Option<Vec<u8>> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    LENIENT.decode(text.trim_end_matches('=')).ok()
}

/// base64url without padding, as a JWS writes its segments.
pub fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The current time, in seconds since the Unix epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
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

/// Generators the targets share.
#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;
    use serde_json::Value;

    /// Text an attacker might send: short words, JOSE and Cedar metacharacters, anything.
    pub fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => "[a-z0-9-]{0,8}",
            1 => "[ a-zA-Z0-9.:/\"\\\\{}\\[\\]=+_-]{0,12}",
            1 => any::<String>(),
        ]
    }

    /// Any JSON value, a few levels deep, over `keys`.
    pub fn json(keys: Vec<&'static str>) -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-3i64..10).prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            text().prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 16, 4, move |inner| {
            let key = prop_oneof![
                3 => prop::sample::select(keys.clone()).prop_map(str::to_string),
                1 => "[a-z_]{1,4}",
            ];
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map(key, inner, 0..4)
                    .prop_map(|map| Value::Object(map.into_iter().collect())),
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_reads_jws_segments_and_lenient_forms() {
        assert_eq!(
            base64url(&encode(b"{\"a\":1}")),
            Some(b"{\"a\":1}".to_vec())
        );
        assert_eq!(base64url("YQ=="), Some(b"a".to_vec()));
        assert_eq!(base64url("YR"), Some(b"a".to_vec()));
        assert_eq!(base64url("Y"), None);
        assert_eq!(base64url("a+b/"), None);
    }
}
