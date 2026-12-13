//! jenny-persistence's fuzz targets (ADR-036).
//!
//! Each target is a function that takes raw input and asserts its invariants by
//! panicking; the property tests below and `cargo-fuzz`'s libFuzzer targets call the
//! same functions. The table of every target is ADR-036's.
//!
//! `SqlCriteria::build` turns client criteria into SQL text (ADR-010, ADR-015). Its
//! target reads that text and never runs it, so it needs no database.

use jenny_core::domain::{Check, Criteria, DomainError, ValueKind};
use jenny_core::memory::Queryable;
use serde_json::Value;

use crate::criteria::{Columns, SqlCriteria};

/// The allowlist: attribute path, column, kind. Several columns differ from their
/// path, so a path copied into the SQL is told apart from its column.
pub const ALLOWED: [(&str, &str, ValueKind); 7] = [
    ("title", "title", ValueKind::Text),
    ("author.name", "a.name", ValueKind::Text),
    ("priority", "priority", ValueKind::Integer),
    ("score", "n.score", ValueKind::Float),
    ("done", "is_done", ValueKind::Bool),
    ("id", "id", ValueKind::Uuid),
    ("at", "created_at", ValueKind::Timestamp),
];

/// The key column every ordering ends with.
pub const KEY: &str = "id";

pub fn columns() -> Columns {
    Columns::new(KEY, ALLOWED)
}

/// Criteria read from a query string, as REST hands them to a Postgres store.
pub fn build_from_query(query: &str) {
    if let Ok(criteria) = Criteria::from_query(query) {
        build(&criteria);
    }
}

/// `SqlCriteria::build` over `criteria` and [`ALLOWED`]:
///
/// - a path outside the allowlist, or a value its kind cannot hold, is refused as
///   invalid, never ignored or passed through; and Postgres refuses exactly what
///   `Queryable` (`Memory`, `NatsKv`) refuses;
/// - every identifier in the clauses is a column of the allowlist, read by tokenising
///   them against the grammar `build` writes;
/// - no filter value is in the SQL text: every value is a binding, one per
///   placeholder, numbered from `$1` in order.
pub fn build(criteria: &Criteria) {
    let built = SqlCriteria::build(criteria, &columns());

    let memory = Queryable::new(ALLOWED.map(|(path, _, kind)| (path, kind)))
        .select(criteria, Vec::<(jenny_core::port::Version, Value)>::new());
    assert_eq!(
        built.is_ok(),
        memory.is_ok(),
        "{criteria:?}: Postgres {built:?}, memory {memory:?}"
    );

    let sql = match built {
        Ok(sql) => sql,
        Err(error) => {
            assert!(
                matches!(error, DomainError::Invalid { .. }),
                "refused with {error:?}"
            );
            return;
        }
    };
    assert!(
        criteria
            .paths()
            .all(|path| ALLOWED.iter().any(|(p, _, _)| *p == path)),
        "{criteria:?} built although a path is not allowed"
    );

    let placeholders = where_clause(sql.where_clause(), criteria, sql.bindings());
    order_by(sql.order_by(), criteria);
    assert_eq!(
        sql.page_clause(),
        format!(
            " LIMIT {} OFFSET {}",
            criteria.page.limit(),
            criteria.page.offset()
        )
    );

    assert_eq!(
        placeholders,
        sql.bindings().len(),
        "placeholders and bindings"
    );
    assert_eq!(sql.bindings().len(), criteria.filter.len());

    // Tokenising proves the text holds nothing but the grammar. This says it again,
    // more bluntly, for every value with a character the grammar never writes: a
    // quote, a semicolon, a percent sign. (A value made of its words alone, `id ASC`,
    // may well occur: it is the tie-breaker.)
    let tail = sql.tail();
    for filter in &criteria.filter {
        let value = filter.value();
        if value.chars().any(|c| !is_grammar(c)) {
            assert!(!tail.contains(value), "the value `{value}` is in `{tail}`");
        }
    }
}

/// The characters `build` writes: identifiers, placeholders, casts, operators.
fn is_grammar(c: char) -> bool {
    c.is_ascii_alphanumeric() || " _.$:=<>,".contains(c)
}

/// The columns of the allowlist, the identifiers SQL may name.
fn is_column(identifier: &str) -> bool {
    identifier == KEY || ALLOWED.iter().any(|(_, column, _)| *column == identifier)
}

/// The column the allowlist maps `path` to.
fn column_of(path: &str) -> &'static str {
    ALLOWED
        .iter()
        .find(|(p, _, _)| *p == path)
        .map(|(_, column, _)| *column)
        .expect("an allowed path")
}

/// The casts `build` may put on a placeholder.
const CASTS: [&str; 6] = [
    "",
    "::bigint",
    "::double precision",
    "::boolean",
    "::uuid",
    "::timestamptz",
];

/// Reads `" WHERE <column> <op> $<n>[<cast>] AND …"`, one condition per filter in
/// order, each with the operator of its check and its value bound as `$<n>`, and
/// returns how many placeholders it holds.
fn where_clause(clause: &str, criteria: &Criteria, bindings: &[String]) -> usize {
    if criteria.filter.is_empty() {
        assert_eq!(clause, "", "a WHERE without filters");
        return 0;
    }
    let conditions = clause
        .strip_prefix(" WHERE ")
        .unwrap_or_else(|| panic!("`{clause}` does not start with WHERE"));
    let conditions: Vec<&str> = conditions.split(" AND ").collect();
    assert_eq!(conditions.len(), criteria.filter.len(), "`{clause}`");

    for (n, (condition, filter)) in conditions.iter().zip(&criteria.filter).enumerate() {
        let mut tokens = condition.splitn(3, ' ');
        let (Some(column), Some(op), Some(placeholder)) =
            (tokens.next(), tokens.next(), tokens.next())
        else {
            panic!("condition `{condition}` is not `<column> <op> <placeholder>`");
        };
        assert!(is_column(column), "`{column}` is not an allowed column");
        assert_eq!(column, column_of(filter.path()), "in `{condition}`");
        let expected = match filter.check() {
            Check::Eq => "=",
            Check::Gt => ">",
            Check::St => "<",
            Check::Begins | Check::Ends | Check::Contains => "ILIKE",
        };
        assert_eq!(op, expected, "the operator of {filter:?} in `{condition}`");
        let binding = bindings
            .get(n)
            .unwrap_or_else(|| panic!("no binding for ${}", n + 1));
        assert_eq!(
            bound_value(filter.check(), binding),
            filter.value(),
            "${} binds `{binding}` for {filter:?}",
            n + 1
        );
        let number = format!("${}", n + 1);
        let cast = placeholder
            .strip_prefix(&number)
            .unwrap_or_else(|| panic!("placeholder `{placeholder}` is not `{number}`"));
        assert!(CASTS.contains(&cast), "`{cast}` after {number}");
    }
    conditions.len()
}

/// What a binding says about its filter's value: the value itself for `eq`, `gt` and
/// `st`; for a `LIKE` pattern, the value once the `%` the check adds are taken off and
/// the escapes undone, every wildcard of the value's own escaped (else it would match
/// more than the value).
fn bound_value(check: Check, binding: &str) -> String {
    let pattern = match check {
        Check::Eq | Check::Gt | Check::St => return binding.to_string(),
        Check::Begins => binding.strip_suffix('%'),
        Check::Ends => binding.strip_prefix('%'),
        Check::Contains => binding
            .strip_prefix('%')
            .and_then(|rest| rest.strip_suffix('%')),
    }
    .unwrap_or_else(|| panic!("`{binding}` lacks the wildcards of {check:?}"));
    let mut value = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => value.push(chars.next().expect("an escape before the end")),
            '%' | '_' => panic!("an unescaped `{c}` in `{binding}`"),
            c => value.push(c),
        }
    }
    value
}

/// Reads `" ORDER BY <column> ASC|DESC, …"`: one ordering per sort, then exactly one
/// on the key, unless a sort already named it.
fn order_by(clause: &str, criteria: &Criteria) {
    let orderings = clause
        .strip_prefix(" ORDER BY ")
        .unwrap_or_else(|| panic!("`{clause}` does not start with ORDER BY"));
    let orderings: Vec<&str> = orderings.split(", ").collect();
    let mut sorts = criteria.sort.iter();
    for ordering in &orderings {
        let Some((column, direction)) = ordering.split_once(' ') else {
            panic!("ordering `{ordering}` is not `<column> <direction>`");
        };
        assert!(is_column(column), "`{column}` is not an allowed column");
        assert!(["ASC", "DESC"].contains(&direction), "`{ordering}`");
        if let Some(sort) = sorts.next() {
            assert_eq!(column, column_of(sort.path()), "in `{clause}`");
        } else {
            assert_eq!(*ordering, format!("{KEY} ASC"), "the tie-breaker");
        }
    }
    assert!(sorts.next().is_none(), "a sort is missing from `{clause}`");
    let sorted_by_key = criteria
        .sort
        .iter()
        .any(|sort| column_of(sort.path()) == KEY);
    let tie_breaker = usize::from(!sorted_by_key);
    assert_eq!(
        orderings.len(),
        criteria.sort.len() + tie_breaker,
        "`{clause}` for {} sorts",
        criteria.sort.len()
    );
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn config(default: u32) -> proptest::test_runner::Config {
        let cases = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|cases| cases.parse().ok())
            .unwrap_or(default);
        proptest::test_runner::Config {
            cases,
            ..proptest::test_runner::Config::default()
        }
    }

    /// Paths: the allowed ones, their columns (which are not paths), near misses.
    fn path() -> impl Strategy<Value = String> {
        let allowed: Vec<String> = ALLOWED.iter().map(|(p, _, _)| p.to_string()).collect();
        prop_oneof![
            6 => prop::sample::select(allowed),
            1 => prop::sample::select(vec!["is_done", "created_at", "a.name", "n.score", "author", "author.name.first", "Title"])
                .prop_map(str::to_string),
            1 => "[a-z_][a-z0-9_]{0,6}(\\.[a-z_][a-z0-9_]{0,6}){0,1}",
        ]
    }

    /// Values that are injections, wildcards, numbers, booleans, UUIDs, or anything.
    fn value() -> impl Strategy<Value = String> {
        prop_oneof![
            2 => any::<i64>().prop_map(|n| n.to_string()),
            1 => any::<f64>().prop_map(|n| n.to_string()),
            1 => prop::sample::select(vec!["true", "f", "1", "yes"]).prop_map(str::to_string),
            1 => any::<u128>().prop_map(|n| uuid::Uuid::from_u128(n).to_string()),
            1 => prop::sample::select(vec![
                "' OR 1=1 --", "x'); DROP TABLE notes; --", "$1", "%", "_", "\\", "a.name",
                "title = title", "1 AND 1", "id ASC", "::text",
            ])
            .prop_map(str::to_string),
            2 => "[a-zA-Z0-9 '\";:%_\\\\$()=<>.,-]{0,16}",
            2 => any::<String>(),
        ]
    }

    fn query() -> impl Strategy<Value = String> {
        let check = prop::sample::select(vec![
            "eq", "begins", "ends", "contains", "gt", "st", "lt", "EQ", "like",
        ]);
        let param = prop_oneof![
            4 => (path(), check, value())
                .prop_map(|(p, c, v)| ("filter".to_string(), format!("{p}:{c}:{v}"))),
            1 => (path(), value()).prop_map(|(p, v)| ("filter".to_string(), format!("{p}:{v}"))),
            2 => (path(), prop::sample::select(vec!["", ":asc", ":desc", ":DESC", ":up"]), any::<bool>())
                .prop_map(|(p, o, minus)| ("sort".to_string(), if minus { format!("-{p}") } else { format!("{p}{o}") })),
            1 => (0u32..3000).prop_map(|n| ("page".to_string(), n.to_string())),
            1 => (0u32..1100).prop_map(|n| ("page_size".to_string(), n.to_string())),
        ];
        prop::collection::vec(param, 0..6).prop_map(|params| {
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(params)
                .finish()
        })
    }

    proptest! {
        #![proptest_config(config(1024))]

        #[test]
        fn any_criteria_build_sql_from_the_allowlist_alone(query in query()) {
            build_from_query(&query);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        build_from_query("filter=title:contains:milk&sort=-at");
        build_from_query("filter=title:eq:%27%20OR%201%3D1%20--&filter=priority:gt:3&sort=id");
        build_from_query("filter=secret:eq:x");
        build_from_query("sort=is_done");
        build_from_query("filter=priority:gt:banana");
    }
}
