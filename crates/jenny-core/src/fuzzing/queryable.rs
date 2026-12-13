//! `Queryable::select`, how `Memory` and `NatsKv` list by criteria (ADR-010): over any
//! documents and criteria, it refuses what Postgres refuses and never panics.

use serde_json::Value;

use crate::domain::{Criteria, ValueKind};
use crate::memory::Queryable;
use crate::port::Version;

use super::assert_refused_as_invalid;

/// The allowlist every listing target uses, one path per kind, one of them nested.
/// `jenny-persistence`'s target maps the same paths to columns.
pub const ALLOWED: [(&str, ValueKind); 7] = [
    ("title", ValueKind::Text),
    ("author.name", ValueKind::Text),
    ("priority", ValueKind::Integer),
    ("score", ValueKind::Float),
    ("done", ValueKind::Bool),
    ("id", ValueKind::Uuid),
    ("at", ValueKind::Timestamp),
];

/// The allowlist as `Memory` holds it.
pub fn queryable() -> Queryable {
    Queryable::new(ALLOWED)
}

/// Whether `criteria` is one a store must accept: every path allowed, every filter's
/// check and value fit for the path's kind. Anything else is refused as invalid, by
/// every store (`jenny-persistence`'s target holds Postgres to the same rule).
pub fn acceptable(criteria: &Criteria) -> bool {
    let kind = |path: &str| ALLOWED.iter().find(|(p, _)| *p == path).map(|(_, k)| *k);
    criteria.paths().all(|path| kind(path).is_some())
        && criteria
            .filter
            .iter()
            .all(|filter| kind(filter.path()).is_some_and(|k| k.accept(filter).is_ok()))
}

/// Listing criteria read from a query string, over `documents`.
pub fn select_from_query(documents: &[Value], query: &str) {
    if let Ok(criteria) = Criteria::from_query(query) {
        select(documents, &criteria);
    }
}

/// `Queryable::select` over `documents`: refused exactly when the criteria are not
/// [`acceptable`], and otherwise a page of the documents, each at most once, in their
/// own order when nothing is sorted.
pub fn select(documents: &[Value], criteria: &Criteria) {
    // The version is the document's position, so what comes back can be traced.
    let indexed: Vec<(Version, &Value)> = documents
        .iter()
        .enumerate()
        .map(|(i, document)| (Version::new(i as u64 + 1), document))
        .collect();

    let selected = match queryable().select(criteria, indexed) {
        Ok(selected) => selected,
        Err(error) => {
            assert_refused_as_invalid(&error);
            assert!(
                !acceptable(criteria),
                "{criteria:?} refused although every path is queryable: {error}"
            );
            return;
        }
    };
    assert!(acceptable(criteria), "{criteria:?} was not refused");

    assert!(selected.len() <= criteria.page.limit() as usize);
    let mut positions: Vec<u64> = selected.iter().map(|(v, _)| v.get()).collect();
    for ((version, document), position) in selected.iter().zip(&positions) {
        let original = &documents[*position as usize - 1];
        assert!(
            std::ptr::eq(*document, original),
            "{version:?} is not its own"
        );
    }
    if criteria.sort.is_empty() {
        assert!(
            positions.is_sorted(),
            "unsorted order changed: {positions:?}"
        );
    }
    positions.sort_unstable();
    positions.dedup();
    assert_eq!(
        positions.len(),
        selected.len(),
        "a document came back twice"
    );
}

#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::ALLOWED;
    use crate::fuzzing::criteria::strategy as criteria;

    /// Any JSON value, a few levels deep.
    pub fn json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            criteria::value().prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map("[a-z_]{0,6}", inner, 0..4)
                    .prop_map(|map| Value::Object(map.into_iter().collect())),
            ]
        })
    }

    /// A document with the allowed paths, holding values of their kind or another.
    pub fn document() -> impl Strategy<Value = Value> {
        let field = prop_oneof![3 => json(), 1 => Just(Value::Null)];
        (
            prop::collection::vec(prop::option::of(field), ALLOWED.len()),
            json(),
        )
            .prop_map(|(fields, extra)| {
                let mut document = Map::new();
                for ((path, _), value) in ALLOWED.iter().zip(fields) {
                    let Some(value) = value else { continue };
                    match path.split_once('.') {
                        Some((outer, inner)) => {
                            document.insert(outer.to_string(), json!({ inner: value }));
                        }
                        None => {
                            document.insert(path.to_string(), value);
                        }
                    }
                }
                document.insert("extra".to_string(), extra);
                Value::Object(document)
            })
    }

    pub fn documents() -> impl Strategy<Value = Vec<Value>> {
        prop::collection::vec(prop_oneof![4 => document(), 1 => json()], 0..12)
    }

    /// A query string whose paths are mostly the allowed ones, so most criteria get
    /// past the allowlist and reach evaluation.
    pub fn query() -> impl Strategy<Value = String> {
        let path = prop_oneof![
            4 => prop::sample::select(ALLOWED.iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>()),
            1 => criteria::path(),
        ];
        let param = prop_oneof![
            4 => (path.clone(), criteria::check(), criteria::value())
                .prop_map(|(p, c, v)| ("filter".to_string(), format!("{p}:{c}:{v}"))),
            2 => (path.clone(), criteria::value())
                .prop_map(|(p, v)| ("filter".to_string(), format!("{p}:{v}"))),
            2 => (path, prop::bool::ANY)
                .prop_map(|(p, desc)| ("sort".to_string(), if desc { format!("-{p}") } else { p })),
            1 => criteria::param(),
        ];
        prop::collection::vec(param, 0..5).prop_map(|params| {
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(params)
                .finish()
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn criteria_over_any_documents_select_or_are_refused_like_postgres(
            documents in strategy::documents(),
            query in strategy::query(),
        ) {
            select_from_query(&documents, &query);
        }
    }

    #[test]
    fn a_path_outside_the_allowlist_is_refused() {
        let documents = [json!({ "secret": "x", "title": "a" })];
        select_from_query(&documents, "filter=secret:eq:x");
        select_from_query(&documents, "sort=secret");
        let criteria = Criteria::from_query("filter=secret:eq:x").unwrap();
        assert!(!acceptable(&criteria));
    }
}
