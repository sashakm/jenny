//! Generic listing criteria: paging, sorting, filtering.
//!
//! Collection endpoints all want the same three things, and writing them per resource
//! gets old. This module is the transport-neutral vocabulary for them, so a REST
//! adapter and a future gRPC adapter produce the same [`Criteria`] and a repository
//! accepts it once.
//!
//! ### This vocabulary is stringly-typed on purpose, and that has a cost
//!
//! A [`Filter`] names its target as a string path, because the whole point is to accept
//! criteria a client composed. Nothing here can check that `"author.name"` is a real
//! attribute, and **an unchecked path that reaches a query language is an injection
//! vector**. Two things guard against that:
//!
//! 1. Parsing rejects anything that is not a dotted identifier path, so quotes,
//!    whitespace and punctuation never get past the front door.
//! 2. [`Criteria::ensure_allowed`] — and, in `jenny-persistence`, a mandatory allowlist
//!    argument — makes the *set of queryable attributes* an explicit decision at the
//!    place that knows the storage. There is deliberately no API that executes a
//!    filter without one.
//!
//! Where the set of useful queries is small and known, prefer a typed domain query
//! (`NoteQuery { archived: Option<bool> }`) over this. Generic criteria are for
//! genuinely open-ended list endpoints, and they trade type safety for that openness.

use std::fmt::Display;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::error::{DomainError, DomainResult};

/// What an attribute holds, so that a filter value can be checked before it reaches
/// storage.
///
/// An allowlist names each queryable path with its kind — `("priority",
/// ValueKind::Integer)` — and every store checks filters against it the same way:
/// `priority:gt:banana` is a 400 at the edge, not a 500 from a database or a filter that
/// silently matches nothing.
///
/// ```
/// use jenny_core::domain::query::{Check, ValueKind};
///
/// assert!(ValueKind::Integer.check("priority", "10").is_ok());
/// assert!(ValueKind::Integer.check("priority", "banana").is_err());
/// assert!(!ValueKind::Bool.supports(Check::Gt));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    Text,
    Integer,
    Float,
    Bool,
    Uuid,
    Timestamp,
}

impl ValueKind {
    /// Refuse a filter value this kind cannot hold. `path` names it in the message.
    pub fn check(&self, path: &str, value: &str) -> DomainResult<()> {
        let ok = match self {
            ValueKind::Text => true,
            ValueKind::Integer => value.parse::<i64>().is_ok(),
            ValueKind::Float => value.parse::<f64>().is_ok(),
            ValueKind::Bool => matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "false" | "t" | "f" | "1" | "0"
            ),
            ValueKind::Uuid => uuid::Uuid::parse_str(value).is_ok(),
            // Left to the store: date formats are many, and a database is better at
            // them than a hand-rolled check would be.
            ValueKind::Timestamp => true,
        };
        if ok {
            Ok(())
        } else {
            Err(DomainError::invalid(format!(
                "`{value}` is not a valid value for `{path}`"
            )))
        }
    }

    /// Whether a check means anything for this kind: substring checks only for text,
    /// ordering for anything but booleans.
    pub fn supports(&self, check: Check) -> bool {
        match check {
            Check::Begins | Check::Ends | Check::Contains => *self == ValueKind::Text,
            Check::Eq => true,
            Check::Gt | Check::St => *self != ValueKind::Bool,
        }
    }

    /// [`check`](Self::check) and [`supports`](Self::supports) together, for a whole
    /// filter.
    pub fn accept(&self, filter: &Filter) -> DomainResult<()> {
        if !self.supports(filter.check()) {
            return Err(DomainError::invalid(format!(
                "`{}` does not support the `{}` check",
                filter.path(),
                filter.check()
            )));
        }
        self.check(filter.path(), filter.value())
    }
}

/// Which way a [`Sort`] runs.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Ordering {
    #[default]
    Asc,
    Desc,
}

impl Display for Ordering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Ordering::Asc => "asc",
            Ordering::Desc => "desc",
        })
    }
}

impl FromStr for Ordering {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "asc" => Ok(Ordering::Asc),
            "desc" => Ok(Ordering::Desc),
            other => Err(DomainError::invalid(format!(
                "unknown ordering `{other}`; expected one of: asc, desc"
            ))),
        }
    }
}

/// Order a listing by one attribute.
///
/// Parses from `path`, `path:asc`, `path:desc`, or the `-path` shorthand for
/// descending:
///
/// ```
/// use jenny_core::domain::query::{Ordering, Sort};
///
/// let s: Sort = "created_at:desc".parse()?;
/// assert_eq!(s.path(), "created_at");
/// assert_eq!(s.ordering(), Ordering::Desc);
///
/// assert_eq!("-created_at".parse::<Sort>()?, s);
/// assert_eq!("title".parse::<Sort>()?.ordering(), Ordering::Asc);
/// # Ok::<(), jenny_core::domain::DomainError>(())
/// ```
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "SortFields")]
pub struct Sort {
    path: String,
    #[serde(default)]
    ordering: Ordering,
}

/// What a [`Sort`] deserialises from, so that the path is validated on that way in too.
#[derive(Deserialize)]
struct SortFields {
    path: String,
    #[serde(default)]
    ordering: Ordering,
}

impl TryFrom<SortFields> for Sort {
    type Error = DomainError;

    fn try_from(fields: SortFields) -> DomainResult<Self> {
        Sort::new(fields.path, fields.ordering)
    }
}

impl Sort {
    /// Fails when `path` is not a dotted identifier path.
    pub fn new(path: impl Into<String>, ordering: Ordering) -> DomainResult<Self> {
        Ok(Self {
            path: validate_path(path.into())?,
            ordering,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn ordering(&self) -> Ordering {
        self.ordering
    }
}

impl Display for Sort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.path, self.ordering)
    }
}

impl FromStr for Sort {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(path) = s.strip_prefix('-') {
            return Sort::new(path, Ordering::Desc);
        }
        match s.split_once(':') {
            Some((path, ordering)) => Sort::new(path, ordering.parse()?),
            None => Sort::new(s, Ordering::Asc),
        }
    }
}

/// How a [`Filter`] compares.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Check {
    /// Equal to the value.
    #[default]
    Eq,
    /// Starts with the value.
    Begins,
    /// Ends with the value.
    Ends,
    /// Contains the value.
    Contains,
    /// Greater than the value.
    Gt,
    /// Smaller than the value.
    St,
}

impl Check {
    /// The canonical keyword, as it appears in a query string.
    pub fn as_str(&self) -> &'static str {
        match self {
            Check::Eq => "eq",
            Check::Begins => "begins",
            Check::Ends => "ends",
            Check::Contains => "contains",
            Check::Gt => "gt",
            Check::St => "st",
        }
    }

    /// Every keyword a client may write, for error messages.
    pub const KEYWORDS: &'static [&'static str] =
        &["eq", "begins", "ends", "contains", "gt", "st", "lt"];
}

impl Display for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Check {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "eq" => Ok(Check::Eq),
            "begins" => Ok(Check::Begins),
            "ends" => Ok(Check::Ends),
            "contains" => Ok(Check::Contains),
            "gt" => Ok(Check::Gt),
            // `st` is canonical; `lt` is accepted because it is what most people type.
            "st" | "lt" => Ok(Check::St),
            other => Err(DomainError::invalid(format!(
                "unknown check `{other}`; expected one of: {}",
                Check::KEYWORDS.join(", ")
            ))),
        }
    }
}

/// Narrow a listing to entries whose `path` satisfies `check` against `value`.
///
/// Parses from `path:check:value`, or `path:value` when the check is left out:
///
/// ```
/// use jenny_core::domain::query::{Check, Filter};
///
/// let f: Filter = "status:eq:active".parse()?;
/// assert_eq!((f.path(), f.check(), f.value()), ("status", Check::Eq, "active"));
///
/// // Two parts: the check defaults to `eq`.
/// assert_eq!("name:Bob".parse::<Filter>()?.check(), Check::Eq);
///
/// // The split is bounded, so a value may contain colons.
/// assert_eq!("at:eq:12:30".parse::<Filter>()?.value(), "12:30");
///
/// // A middle token that is not a check is an error, never a silent misparse.
/// assert!("a:nope:b".parse::<Filter>().is_err());
/// # Ok::<(), jenny_core::domain::DomainError>(())
/// ```
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "FilterFields")]
pub struct Filter {
    path: String,
    #[serde(default)]
    check: Check,
    value: String,
}

/// What a [`Filter`] deserialises from, so that the path is validated on that way in too.
#[derive(Deserialize)]
struct FilterFields {
    path: String,
    #[serde(default)]
    check: Check,
    value: String,
}

impl TryFrom<FilterFields> for Filter {
    type Error = DomainError;

    fn try_from(fields: FilterFields) -> DomainResult<Self> {
        Filter::new(fields.path, fields.check, fields.value)
    }
}

impl Filter {
    /// Fails when `path` is not a dotted identifier path.
    pub fn new(
        path: impl Into<String>,
        check: Check,
        value: impl Into<String>,
    ) -> DomainResult<Self> {
        Ok(Self {
            path: validate_path(path.into())?,
            check,
            value: value.into(),
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn check(&self) -> Check {
        self.check
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

impl Display for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.path, self.check, self.value)
    }
}

impl FromStr for Filter {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // At most two splits, so the value keeps any colons of its own.
        let mut parts = s.splitn(3, ':');
        let path = parts.next().unwrap_or_default();
        let Some(second) = parts.next() else {
            return Err(DomainError::invalid(format!(
                "filter `{s}` is missing a value; expected `path:value` or `path:check:value`"
            )));
        };

        match parts.next() {
            // Three parts: the middle one must be a check. Guessing here would turn a
            // typo into a filter that silently matches the wrong thing.
            Some(value) => Filter::new(path, second.parse()?, value),
            None => Filter::new(path, Check::Eq, second),
        }
    }
}

/// How many entries a page holds when the client did not say.
pub const DEFAULT_PAGE_SIZE: u32 = 50;
/// The most entries a page may hold. A listing is never unbounded: a table that grows
/// must not turn one request into a full scan shipped over the wire.
pub const MAX_PAGE_SIZE: u32 = 1000;

/// Which slice of a listing to return. Pages are 1-based.
///
/// Every listing is paged: without a size it is [`DEFAULT_PAGE_SIZE`] entries, and no
/// size goes above [`MAX_PAGE_SIZE`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Page {
    #[serde(default)]
    number: Option<u32>,
    #[serde(default)]
    size: Option<u32>,
}

impl Page {
    pub fn new(number: Option<u32>, size: Option<u32>) -> Self {
        Self { number, size }
    }

    /// How many entries to skip. Page `0` is treated as page `1` rather than
    /// underflowing.
    pub fn offset(&self) -> u32 {
        self.limit()
            .saturating_mul(self.number.unwrap_or(1).saturating_sub(1))
    }

    /// How many entries to return: the requested size, [`DEFAULT_PAGE_SIZE`] when none
    /// (or zero) was requested, and never more than [`MAX_PAGE_SIZE`].
    pub fn limit(&self) -> u32 {
        self.size
            .filter(|size| *size > 0)
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .min(MAX_PAGE_SIZE)
    }

    pub fn number(&self) -> Option<u32> {
        self.number
    }

    pub fn size(&self) -> Option<u32> {
        self.size
    }

    /// `true` when the client asked for neither a page nor a size.
    pub fn is_unset(&self) -> bool {
        self.number.is_none() && self.size.is_none()
    }
}

/// Everything a client asked for about a listing.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Criteria {
    #[serde(default)]
    pub page: Page,
    #[serde(default)]
    pub sort: Vec<Sort>,
    #[serde(default)]
    pub filter: Vec<Filter>,
}

impl Criteria {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_page(mut self, page: Page) -> Self {
        self.page = page;
        self
    }

    pub fn with_sort(mut self, sort: Sort) -> Self {
        self.sort.push(sort);
        self
    }

    pub fn with_filter(mut self, filter: Filter) -> Self {
        self.filter.push(filter);
        self
    }

    /// Parse listing parameters out of a urlencoded query string, the spelling REST
    /// uses (`page=2&page_size=20&sort=-created_at&filter=status:eq:active`).
    ///
    /// | Parameter | Repeatable | Form |
    /// |---|---|---|
    /// | `page` | no | 1-based page number |
    /// | `page_size` | no | entries per page, 1 to [`MAX_PAGE_SIZE`] |
    /// | `sort` | **yes** | `path`, `path:asc`, `path:desc`, or `-path` |
    /// | `filter` | **yes** | `path:check:value`, or `path:value` for equality |
    ///
    /// Parameters it does not recognise are left alone, so a caller can read its own
    /// from the same query. Malformed input is [`DomainError::Invalid`] with the
    /// reason, never a silent misparse.
    ///
    /// ```
    /// use jenny_core::domain::query::Criteria;
    ///
    /// let criteria = Criteria::from_query("page=2&sort=-created_at&filter=title:contains:milk")?;
    /// assert_eq!(criteria.page.number(), Some(2));
    /// assert_eq!(criteria.filter[0].value(), "milk");
    /// # Ok::<(), jenny_core::domain::DomainError>(())
    /// ```
    pub fn from_query(query: &str) -> DomainResult<Self> {
        Self::from_params(form_urlencoded::parse(query.as_bytes()))
    }

    /// Parse listing parameters already split into names and values, with the rules of
    /// [`from_query`](Self::from_query). A driving adapter that carries them some
    /// other way (gRPC's `repeated string filter`) passes them here, so every protocol
    /// reads the same syntax into the same `Criteria`.
    pub fn from_params<K, V>(params: impl IntoIterator<Item = (K, V)>) -> DomainResult<Self>
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut criteria = Criteria::new();
        let mut number = None;
        let mut size = None;

        for (key, value) in params {
            let (key, value) = (key.as_ref(), value.as_ref());
            match key {
                "page" => number = Some(parse_number(key, value)?),
                "page_size" => {
                    let requested = parse_number(key, value)?;
                    if !(1..=MAX_PAGE_SIZE).contains(&requested) {
                        return Err(DomainError::invalid(format!(
                            "`page_size` must be between 1 and {MAX_PAGE_SIZE}, got {requested}"
                        )));
                    }
                    size = Some(requested);
                }
                "sort" => criteria.sort.push(value.parse()?),
                "filter" => criteria.filter.push(value.parse()?),
                // Not ours: the caller may have its own parameters.
                _ => {}
            }
        }

        Ok(criteria.with_page(Page::new(number, size)))
    }

    /// Every attribute path mentioned, sorted or filtered.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.sort
            .iter()
            .map(Sort::path)
            .chain(self.filter.iter().map(Filter::path))
    }

    /// Reject any path that is not in `allowed`.
    ///
    /// Call this — or let `jenny-persistence` do it, since its translator requires the
    /// allowlist as an argument — before a criteria set reaches storage. The error
    /// names the offending path and lists what *is* queryable, because a client that
    /// guessed wrong needs to know what to guess instead.
    ///
    /// ```
    /// use jenny_core::domain::query::Criteria;
    ///
    /// let criteria = Criteria::new().with_sort("title".parse()?);
    /// assert!(criteria.ensure_allowed(&["title", "created_at"]).is_ok());
    /// assert!(criteria.ensure_allowed(&["created_at"]).is_err());
    /// # Ok::<(), jenny_core::domain::DomainError>(())
    /// ```
    pub fn ensure_allowed(&self, allowed: &[&str]) -> DomainResult<()> {
        for path in self.paths() {
            if !allowed.contains(&path) {
                return Err(DomainError::invalid(format!(
                    "`{path}` is not queryable; try one of: {}",
                    allowed.join(", ")
                )));
            }
        }
        Ok(())
    }
}

fn parse_number(key: &str, value: &str) -> DomainResult<u32> {
    value
        .parse()
        .map_err(|_| DomainError::invalid(format!("`{key}` must be a whole number, got `{value}`")))
}

/// A dotted identifier path — `title`, `author.name`.
///
/// The first line of defence. Rejecting quotes, whitespace, wildcards and punctuation
/// here means a path can never carry a fragment of a query language, whatever the
/// allowlist downstream does or does not do.
fn validate_path(path: String) -> DomainResult<String> {
    if path.is_empty() {
        return Err(DomainError::invalid("attribute path must not be empty"));
    }
    let valid = path.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    if valid {
        Ok(path)
    } else {
        Err(DomainError::invalid(format!(
            "`{path}` is not a valid attribute path; expected dotted identifiers like `author.name`"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_parses_every_accepted_spelling() {
        assert_eq!(
            "created_at".parse::<Sort>().unwrap(),
            Sort::new("created_at", Ordering::Asc).unwrap()
        );
        assert_eq!(
            "created_at:asc".parse::<Sort>().unwrap().ordering(),
            Ordering::Asc
        );
        assert_eq!(
            "created_at:DESC".parse::<Sort>().unwrap().ordering(),
            Ordering::Desc
        );
        assert_eq!(
            "-created_at".parse::<Sort>().unwrap().ordering(),
            Ordering::Desc
        );
    }

    #[test]
    fn an_unknown_ordering_names_the_alternatives() {
        let err = "title:sideways".parse::<Sort>().unwrap_err();
        assert!(err.to_string().contains("asc, desc"), "{err}");
    }

    #[test]
    fn filters_default_to_equality() {
        let f = "name:Bob".parse::<Filter>().unwrap();
        assert_eq!(f.path(), "name");
        assert_eq!(f.check(), Check::Eq);
        assert_eq!(f.value(), "Bob");
    }

    #[test]
    fn every_check_keyword_parses() {
        for (input, expected) in [
            ("eq", Check::Eq),
            ("begins", Check::Begins),
            ("ends", Check::Ends),
            ("contains", Check::Contains),
            ("gt", Check::Gt),
            ("st", Check::St),
            ("lt", Check::St),
            ("CONTAINS", Check::Contains),
        ] {
            assert_eq!(input.parse::<Check>().unwrap(), expected, "parsing {input}");
        }
    }

    #[test]
    fn a_value_may_contain_colons() {
        let f = "at:eq:12:30:00".parse::<Filter>().unwrap();
        assert_eq!(f.value(), "12:30:00");
        assert_eq!(f.check(), Check::Eq);
    }

    #[test]
    fn an_unknown_check_is_an_error_not_a_guess() {
        let err = "a:nope:b".parse::<Filter>().unwrap_err();
        assert!(err.to_string().contains("unknown check"), "{err}");
        assert!(matches!(err, DomainError::Invalid { .. }));
    }

    #[test]
    fn a_filter_without_a_value_is_rejected() {
        let err = "justapath".parse::<Filter>().unwrap_err();
        assert!(err.to_string().contains("missing a value"), "{err}");
    }

    #[test]
    fn paths_that_could_carry_injection_are_rejected_at_parse_time() {
        for hostile in [
            "title; DROP TABLE notes",
            "title'",
            "title\"",
            "1=1",
            "ti tle",
            "title--",
            "*",
            "",
            "author..name",
            ".name",
        ] {
            assert!(
                Sort::new(hostile, Ordering::Asc).is_err(),
                "`{hostile}` should not parse as an attribute path"
            );
            assert!(
                Filter::new(hostile, Check::Eq, "x").is_err(),
                "`{hostile}` should not parse as an attribute path"
            );
        }
    }

    #[test]
    fn ordinary_paths_are_accepted() {
        for good in ["title", "created_at", "author.name", "_internal", "a1.b2"] {
            assert!(
                Sort::new(good, Ordering::Asc).is_ok(),
                "`{good}` should parse"
            );
        }
    }

    #[test]
    fn paging_is_one_based_and_does_not_underflow() {
        assert_eq!(Page::default().offset(), 0);
        assert!(Page::default().is_unset());

        assert_eq!(Page::new(Some(2), Some(40)).offset(), 40);
        assert_eq!(Page::new(Some(1), Some(40)).offset(), 0);
        assert_eq!(Page::new(Some(0), Some(40)).offset(), 0);
        assert_eq!(Page::new(Some(3), Some(40)).limit(), 40);
    }

    #[test]
    fn the_allowlist_rejects_anything_it_does_not_name() {
        let criteria = Criteria::new()
            .with_sort("title".parse().unwrap())
            .with_filter("author.name:contains:bo".parse().unwrap());

        assert!(criteria.ensure_allowed(&["title", "author.name"]).is_ok());

        let err = criteria.ensure_allowed(&["title"]).unwrap_err();
        assert!(err.to_string().contains("author.name"), "{err}");
        assert!(err.to_string().contains("not queryable"), "{err}");
    }

    #[test]
    fn criteria_report_every_path_they_mention() {
        let criteria = Criteria::new()
            .with_sort("title".parse().unwrap())
            .with_filter("status:eq:active".parse().unwrap());
        assert_eq!(criteria.paths().collect::<Vec<_>>(), ["title", "status"]);
    }

    #[test]
    fn sort_and_filter_round_trip_through_display() {
        for input in ["created_at:desc", "title:asc"] {
            let parsed: Sort = input.parse().unwrap();
            assert_eq!(parsed.to_string(), input);
            assert_eq!(parsed.to_string().parse::<Sort>().unwrap(), parsed);
        }
        for input in ["status:eq:active", "title:contains:milk"] {
            let parsed: Filter = input.parse().unwrap();
            assert_eq!(parsed.to_string(), input);
            assert_eq!(parsed.to_string().parse::<Filter>().unwrap(), parsed);
        }
    }

    #[test]
    fn deserialising_validates_paths_like_parsing_does() {
        let criteria: Criteria = serde_json::from_str(
            r#"{ "sort": [{ "path": "title", "ordering": "desc" }], "filter": [{ "path": "author.name", "value": "x" }] }"#,
        )
        .unwrap();
        assert_eq!(criteria.sort[0].path(), "title");
        assert_eq!(criteria.filter[0].check(), Check::Eq);

        for hostile in [
            r#"{ "sort": [{ "path": "title; DROP TABLE notes" }] }"#,
            r#"{ "filter": [{ "path": "a'--", "value": "x" }] }"#,
            r#"{ "filter": [{ "path": "", "value": "x" }] }"#,
        ] {
            assert!(
                serde_json::from_str::<Criteria>(hostile).is_err(),
                "{hostile} must not deserialise"
            );
        }
    }

    #[test]
    fn every_page_is_bounded() {
        assert_eq!(Page::default().limit(), DEFAULT_PAGE_SIZE);
        assert_eq!(Page::new(None, Some(0)).limit(), DEFAULT_PAGE_SIZE);
        assert_eq!(Page::new(None, Some(20)).limit(), 20);
        assert_eq!(Page::new(None, Some(u32::MAX)).limit(), MAX_PAGE_SIZE);
        assert_eq!(Page::new(Some(3), None).offset(), 2 * DEFAULT_PAGE_SIZE);
        assert_eq!(
            Page::new(Some(u32::MAX), Some(MAX_PAGE_SIZE)).offset(),
            u32::MAX
        );
    }

    #[test]
    fn a_query_parses_paging_sorting_and_filtering() {
        let criteria = Criteria::from_query(
            "page=2&page_size=20&sort=-created_at&sort=title\
             &filter=status:eq:active&filter=title:contains:milk",
        )
        .unwrap();

        assert_eq!(criteria.page.number(), Some(2));
        assert_eq!(criteria.page.size(), Some(20));
        assert_eq!(criteria.page.offset(), 20);

        assert_eq!(criteria.sort.len(), 2);
        assert_eq!(criteria.sort[0].path(), "created_at");
        assert_eq!(criteria.sort[0].ordering(), Ordering::Desc);
        assert_eq!(criteria.sort[1].ordering(), Ordering::Asc);

        assert_eq!(criteria.filter.len(), 2);
        assert_eq!(criteria.filter[0].check(), Check::Eq);
        assert_eq!(criteria.filter[1].check(), Check::Contains);
        assert_eq!(criteria.filter[1].value(), "milk");
    }

    #[test]
    fn an_empty_query_is_an_empty_listing() {
        let criteria = Criteria::from_query("").unwrap();
        assert!(criteria.page.is_unset());
        assert!(criteria.sort.is_empty());
        assert!(criteria.filter.is_empty());
    }

    #[test]
    fn unrecognised_parameters_are_left_for_the_caller() {
        let criteria = Criteria::from_query("q=milk&tenant=acme&sort=title").unwrap();
        assert_eq!(criteria.sort.len(), 1);
        assert!(criteria.filter.is_empty());
    }

    #[test]
    fn percent_encoded_values_are_decoded() {
        let criteria = Criteria::from_query("filter=title%3Acontains%3Ahello%20world").unwrap();
        assert_eq!(criteria.filter[0].path(), "title");
        assert_eq!(criteria.filter[0].value(), "hello world");
    }

    #[test]
    fn a_malformed_query_is_invalid_with_the_reason() {
        for (query, expected) in [
            ("sort=title:sideways", "asc, desc"),
            ("filter=a:nope:b", "unknown check"),
            ("filter=justapath", "missing a value"),
            ("page=many", "whole number"),
            ("page_size=0", "between 1 and 1000"),
            ("page_size=5000", "between 1 and 1000"),
            // The injection attempt never reaches an allowlist: it fails at parsing.
            ("sort=title;DROP%20TABLE%20notes", "attribute path"),
        ] {
            match Criteria::from_query(query) {
                Err(DomainError::Invalid { detail, .. }) => assert!(
                    detail.contains(expected),
                    "for {query}: expected {expected:?} in {detail}"
                ),
                other => panic!("for {query}: {other:?}"),
            }
        }
    }

    #[test]
    fn params_split_already_read_the_same_syntax() {
        let criteria = Criteria::from_params([
            ("page", "3"),
            ("page_size", "10"),
            ("sort", "-title"),
            ("filter", "status:active"),
        ])
        .unwrap();
        assert_eq!(criteria.page.offset(), 20);
        assert_eq!(criteria.sort[0].ordering(), Ordering::Desc);
        assert_eq!(criteria.filter[0].check(), Check::Eq);
        assert!(Criteria::from_params([("page_size", "0")]).is_err());
    }
}
