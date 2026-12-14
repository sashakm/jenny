//! Building blocks for the targets' inputs: strings over an alphabet, choices weighted
//! as the property tests weigh them, JSON a few levels deep.
//!
//! libFuzzer hands a target bytes; `arbitrary` reads structured input from them. These
//! helpers keep that input inside the domain each target documents (the same one its
//! `proptest` strategies draw from), so a crash is the target's finding, never an input
//! the target does not take.

use arbitrary::{Result, Unstructured};
use serde_json::{Map, Value};

/// One of `items`.
pub fn one_of<T: Clone>(u: &mut Unstructured<'_>, items: &[T]) -> Result<T> {
    Ok(u.choose(items)?.clone())
}

/// One of `items`, as a `String`.
pub fn word(u: &mut Unstructured<'_>, items: &[&str]) -> Result<String> {
    Ok(u.choose(items)?.to_string())
}

/// The index of a choice, each as likely as its weight.
pub fn weighted(u: &mut Unstructured<'_>, weights: &[u32]) -> Result<usize> {
    let total: u32 = weights.iter().sum();
    let mut pick = u.int_in_range(0..=total - 1)?;
    for (i, weight) in weights.iter().enumerate() {
        if pick < *weight {
            return Ok(i);
        }
        pick -= weight;
    }
    Ok(weights.len() - 1)
}

/// A string of `min..=max` characters of `alphabet`.
pub fn text(u: &mut Unstructured<'_>, alphabet: &str, min: usize, max: usize) -> Result<String> {
    let chars: Vec<char> = alphabet.chars().collect();
    let len = u.int_in_range(min..=max)?;
    (0..len).map(|_| one_of(u, &chars)).collect()
}

/// Any string, at most `max` characters.
pub fn any_string(u: &mut Unstructured<'_>, max: usize) -> Result<String> {
    let s: String = u.arbitrary()?;
    Ok(s.chars().take(max).collect())
}

/// Any bytes, at most `max`.
pub fn any_bytes(u: &mut Unstructured<'_>, max: usize) -> Result<Vec<u8>> {
    let len = u.int_in_range(0..=max)?;
    Ok(u.bytes(len.min(u.len()))?.to_vec())
}

/// At most `max` items of `item`.
pub fn list<T>(
    u: &mut Unstructured<'_>,
    max: usize,
    mut item: impl FnMut(&mut Unstructured<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let len = u.int_in_range(0..=max)?;
    (0..len).map(|_| item(u)).collect()
}

/// `Some` of `item` or `None`.
pub fn option<T>(
    u: &mut Unstructured<'_>,
    item: impl FnOnce(&mut Unstructured<'_>) -> Result<T>,
) -> Result<Option<T>> {
    Ok(if u.arbitrary()? { Some(item(u)?) } else { None })
}

/// A JSON number: any `i64`, `u64` or `f64` (a non-finite one is `null`, as serde makes it).
pub fn number(u: &mut Unstructured<'_>) -> Result<Value> {
    Ok(match u.int_in_range(0..=3)? {
        0 => Value::from(u.int_in_range(-3i64..=9)?),
        1 => Value::from(u.arbitrary::<i64>()?),
        2 => Value::from(u.arbitrary::<u64>()?),
        _ => Value::from(u.arbitrary::<f64>()?),
    })
}

/// Any JSON value at most `depth` levels deep, with objects keyed mostly by `keys`, and
/// strings from `string`.
pub fn json(
    u: &mut Unstructured<'_>,
    depth: usize,
    keys: &[&str],
    string: &dyn Fn(&mut Unstructured<'_>) -> Result<String>,
) -> Result<Value> {
    let kinds = if depth == 0 { 4 } else { 6 };
    Ok(match u.int_in_range(0..=kinds - 1)? {
        0 => Value::Null,
        1 => Value::Bool(u.arbitrary()?),
        2 => number(u)?,
        3 => Value::String(string(u)?),
        4 => Value::Array(list(u, 3, |u| json(u, depth - 1, keys, string))?),
        _ => Value::Object(object(u, 3, depth - 1, keys, string)?),
    })
}

/// A JSON object of at most `max` fields, keyed mostly by `keys`.
pub fn object(
    u: &mut Unstructured<'_>,
    max: usize,
    depth: usize,
    keys: &[&str],
    string: &dyn Fn(&mut Unstructured<'_>) -> Result<String>,
) -> Result<Map<String, Value>> {
    let mut map = Map::new();
    for _ in 0..u.int_in_range(0..=max)? {
        let key = if !keys.is_empty() && weighted(u, &[3, 1])? == 0 {
            word(u, keys)?
        } else {
            text(u, "abcdefghijklmnopqrstuvwxyz_", 1, 4)?
        };
        map.insert(key, json(u, depth, keys, string)?);
    }
    Ok(map)
}

/// What starts a seed: an input written as the raw vector a target's tests use (a query
/// string, a header, a token, a DER certificate) rather than as `arbitrary` bytes.
pub const SEED: &[u8] = b"seed:";

/// The raw vector after [`SEED`], when the input is one; the input types that have a
/// raw form read it in `arbitrary_take_rest`, which libFuzzer's targets call.
pub fn seed<'a>(u: &mut Unstructured<'a>) -> Option<&'a [u8]> {
    if u.peek_bytes(SEED.len()) != Some(SEED) {
        return None;
    }
    let rest = u.bytes(u.len()).expect("as many bytes as there are");
    Some(&rest[SEED.len()..])
}

/// `raw`'s first line and the rest, as text.
pub fn first_line(raw: &[u8]) -> (String, &[u8]) {
    match raw.iter().position(|b| *b == b'\n') {
        Some(at) => (
            String::from_utf8_lossy(&raw[..at]).into_owned(),
            &raw[at + 1..],
        ),
        None => (String::from_utf8_lossy(raw).into_owned(), &[]),
    }
}

/// Implements `arbitrary_take_rest` for an input type with a raw form: a seed goes
/// through `$from_seed`, anything else through `arbitrary`.
#[macro_export]
macro_rules! seeded {
    ($from_seed:path) => {
        fn arbitrary_take_rest(mut u: arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            match $crate::generate::seed(&mut u) {
                Some(raw) => $from_seed(raw),
                None => Self::arbitrary(&mut u),
            }
        }
    };
}
