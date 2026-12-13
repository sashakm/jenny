//! `Criteria::from_query` and `Criteria::from_params`, the listing parser every
//! protocol reads client criteria with (ADR-010).

use crate::domain::query::MAX_PAGE_SIZE;
use crate::domain::{Criteria, DomainResult};

use super::assert_refused_as_invalid;

/// A query string, as REST hands it over.
pub fn from_query(query: &str) {
    check(Criteria::from_query(query));
}

/// Parameters already split into names and values, as gRPC hands them over. They read
/// as the same criteria as the query string that encodes them.
pub fn from_params(params: &[(String, String)]) {
    let parsed = Criteria::from_params(params.iter().map(|(k, v)| (k, v)));
    let encoded = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish();
    let from_query = Criteria::from_query(&encoded);
    match (&parsed, &from_query) {
        (Ok(parsed), Ok(from_query)) => assert_eq!(parsed, from_query, "{encoded}"),
        (Err(_), Err(_)) => {}
        _ => panic!("{params:?} parse as {parsed:?}, their query `{encoded}` as {from_query:?}"),
    }
    check(parsed);
}

/// Invariants of whatever the parser returned: a refusal is a `400`; what parses names
/// dotted identifier paths only, pages within the bounds, and survives a round trip
/// through its query form and through serde.
pub fn check(parsed: DomainResult<Criteria>) {
    let criteria = match parsed {
        Ok(criteria) => criteria,
        Err(error) => return assert_refused_as_invalid(&error),
    };

    for path in criteria.paths() {
        assert!(is_identifier_path(path), "path `{path}` was accepted");
    }
    assert!((1..=MAX_PAGE_SIZE).contains(&criteria.page.limit()));
    if let Some(size) = criteria.page.size() {
        assert!((1..=MAX_PAGE_SIZE).contains(&size), "page size {size}");
    }

    let query = query_form(&criteria);
    let again = Criteria::from_query(&query)
        .unwrap_or_else(|e| panic!("{criteria:?} as `{query}` no longer parses: {e}"));
    assert_eq!(again, criteria, "through `{query}`");

    let json = serde_json::to_value(&criteria).expect("criteria serialise");
    let back: Criteria = serde_json::from_value(json.clone())
        .unwrap_or_else(|e| panic!("{json} no longer deserialises: {e}"));
    assert_eq!(back, criteria, "through {json}");
}

/// The query string that reads back as `criteria`.
pub fn query_form(criteria: &Criteria) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    if let Some(number) = criteria.page.number() {
        query.append_pair("page", &number.to_string());
    }
    if let Some(size) = criteria.page.size() {
        query.append_pair("page_size", &size.to_string());
    }
    for sort in &criteria.sort {
        query.append_pair("sort", &sort.to_string());
    }
    for filter in &criteria.filter {
        query.append_pair("filter", &filter.to_string());
    }
    query.finish()
}

/// What may name an attribute, checked here independently of the parser: ASCII
/// identifiers joined by single dots. Nothing that could carry a fragment of a query
/// language.
pub fn is_identifier_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('.').all(|segment| {
            let mut chars = segment.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Generators that reach past the first check: query strings built from the
/// parameters and syntax the parser knows, mixed with arbitrary text. The other
/// crates' targets reuse them.
#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;

    /// A path: mostly identifiers, sometimes one that must be refused.
    pub fn path() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => "[a-z_][a-z0-9_]{0,6}(\\.[a-z_][a-z0-9_]{0,6}){0,2}",
            1 => Just("title".to_string()),
            1 => Just("author.name".to_string()),
            1 => any::<String>(),
            1 => "[a-z.\"' ;%_*()-]{0,12}",
        ]
    }

    /// A check keyword, in any case, or something that is none.
    pub fn check() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => prop::sample::select(vec!["eq", "begins", "ends", "contains", "gt", "st", "lt"])
                .prop_map(str::to_string),
            1 => "(?i)(eq|gt|lt|st|begins)",
            1 => "[a-z]{0,6}",
        ]
    }

    /// A filter or comparison value: numbers, booleans, UUIDs, text with SQL and LIKE
    /// metacharacters, and anything at all.
    pub fn value() -> impl Strategy<Value = String> {
        prop_oneof![
            2 => any::<i64>().prop_map(|n| n.to_string()),
            1 => any::<f64>().prop_map(|n| n.to_string()),
            1 => prop::sample::select(vec!["true", "false", "T", "0", "1", "yes"])
                .prop_map(str::to_string),
            1 => any::<u128>().prop_map(|n| uuid::Uuid::from_u128(n).to_string()),
            2 => "[a-zA-Z0-9 '\";:%_\\\\$()=<>.-]{0,16}",
            2 => any::<String>(),
        ]
    }

    /// One `filter=` value: `path:check:value`, `path:value`, or no shape at all.
    pub fn filter() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => (path(), check(), value()).prop_map(|(p, c, v)| format!("{p}:{c}:{v}")),
            2 => (path(), value()).prop_map(|(p, v)| format!("{p}:{v}")),
            1 => any::<String>(),
        ]
    }

    /// One `sort=` value: `path`, `-path`, `path:order`.
    pub fn sort() -> impl Strategy<Value = String> {
        prop_oneof![
            2 => path(),
            2 => path().prop_map(|p| format!("-{p}")),
            2 => (path(), "(?i)(asc|desc)|[a-z]{0,5}").prop_map(|(p, o)| format!("{p}:{o}")),
            1 => any::<String>(),
        ]
    }

    /// A page number or size: in range, at the edges, out of range, not a number.
    pub fn number() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => (0u32..1200).prop_map(|n| n.to_string()),
            1 => any::<u32>().prop_map(|n| n.to_string()),
            1 => any::<i64>().prop_map(|n| n.to_string()),
            1 => "[0-9a-z+ -]{0,12}",
        ]
    }

    /// One parameter, mostly one the parser reads.
    pub fn param() -> impl Strategy<Value = (String, String)> {
        prop_oneof![
            4 => filter().prop_map(|v| ("filter".to_string(), v)),
            3 => sort().prop_map(|v| ("sort".to_string(), v)),
            1 => number().prop_map(|v| ("page".to_string(), v)),
            1 => number().prop_map(|v| ("page_size".to_string(), v)),
            1 => (any::<String>(), any::<String>()),
        ]
    }

    pub fn params() -> impl Strategy<Value = Vec<(String, String)>> {
        prop::collection::vec(param(), 0..6)
    }

    /// A query string: parameters urlencoded, or raw text with the separators the
    /// parser splits on.
    pub fn query() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => params().prop_map(|params| form_urlencoded::Serializer::new(String::new())
                .extend_pairs(params)
                .finish()),
            1 => "[a-z_=&:%+.0-9-]{0,40}",
            1 => any::<String>(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(crate::fuzzing::config(512))]

        #[test]
        fn a_query_string_parses_or_is_refused_as_invalid(query in strategy::query()) {
            from_query(&query);
        }

        #[test]
        fn parameters_parse_as_their_query_string_does(params in strategy::params()) {
            from_params(&params);
        }
    }

    #[test]
    fn the_target_accepts_what_the_examples_parse() {
        from_query("page=2&page_size=20&sort=-created_at&filter=status:eq:active");
        from_query("filter=at:eq:12:30&filter=title:contains:%25");
        from_query("filter=a%27%3B--:eq:x");
        from_params(&[("filter".into(), "author.name:begins:Ad".into())]);
    }
}
