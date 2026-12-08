//! A bookmark and its value objects. Invariants live in the types.
//!
//! Each value object deserialises through its constructor (`#[serde(try_from = …)]`),
//! so a stored value that breaks a rule fails to load instead of becoming a bookmark the
//! domain would never have built.

use chrono::{DateTime, Utc};
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A bookmark's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BookmarkId(Uuid);

impl BookmarkId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for BookmarkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An absolute `http` or `https` URL with a host, at most [`BookmarkUrl::MAX_LEN`]
/// characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BookmarkUrl(String);

impl BookmarkUrl {
    pub const MAX_LEN: usize = 2048;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let url = raw.trim();
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .ok_or_else(|| DomainError::invalid("url must start with http:// or https://"))?;
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.is_empty() {
            return Err(DomainError::invalid("url must name a host"));
        }
        if url.chars().any(char::is_whitespace) {
            return Err(DomainError::invalid("url must not contain whitespace"));
        }
        if url.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "url must be at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(url.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BookmarkUrl {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<BookmarkUrl> for String {
    fn from(url: BookmarkUrl) -> Self {
        url.0
    }
}

/// A bookmark's title: not blank, at most [`BookmarkTitle::MAX_LEN`] characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BookmarkTitle(String);

impl BookmarkTitle {
    pub const MAX_LEN: usize = 200;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::invalid("title must not be empty"));
        }
        if trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "title must be at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BookmarkTitle {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<BookmarkTitle> for String {
    fn from(title: BookmarkTitle) -> Self {
        title.0
    }
}

/// A bookmark's tags: lower case, without blanks or repeats, sorted, at most
/// [`Tags::MAX`] of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct Tags(Vec<String>);

impl Tags {
    pub const MAX: usize = 20;
    pub const MAX_LEN: usize = 40;

    pub fn new(raw: impl IntoIterator<Item = String>) -> DomainResult<Self> {
        let mut tags = Vec::new();
        for tag in raw {
            let tag = tag.trim().to_lowercase();
            if tag.is_empty() {
                return Err(DomainError::invalid("a tag must not be empty"));
            }
            if tag.chars().count() > Self::MAX_LEN {
                return Err(DomainError::invalid(format!(
                    "a tag must be at most {} characters",
                    Self::MAX_LEN
                )));
            }
            tags.push(tag);
        }
        tags.sort();
        tags.dedup();
        if tags.len() > Self::MAX {
            return Err(DomainError::invalid(format!(
                "a bookmark has at most {} tags",
                Self::MAX
            )));
        }
        Ok(Self(tags))
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl TryFrom<Vec<String>> for Tags {
    type Error = DomainError;

    fn try_from(raw: Vec<String>) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Tags> for Vec<String> {
    fn from(tags: Tags) -> Self {
        tags.0
    }
}

/// The aggregate: a link worth keeping.
///
/// `#[derive(Aggregate)]` makes `id` its identity and `"bookmark"` its kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Bookmark {
    id: BookmarkId,
    url: BookmarkUrl,
    title: BookmarkTitle,
    tags: Tags,
    created: DateTime<Utc>,
}

impl Bookmark {
    /// A new bookmark, created now.
    pub fn create(url: BookmarkUrl, title: BookmarkTitle, tags: Tags) -> Self {
        Self {
            id: BookmarkId::generate(),
            url,
            title,
            tags,
            created: Utc::now(),
        }
    }

    /// Replace what a client may change; the id and the creation time stay.
    pub fn edit(&mut self, url: BookmarkUrl, title: BookmarkTitle, tags: Tags) {
        self.url = url;
        self.title = title;
        self.tags = tags;
    }

    pub fn id(&self) -> BookmarkId {
        self.id
    }

    pub fn url(&self) -> &BookmarkUrl {
        &self.url
    }

    pub fn title(&self) -> &BookmarkTitle {
        &self.title
    }

    pub fn tags(&self) -> &Tags {
        &self.tags
    }

    pub fn created(&self) -> DateTime<Utc> {
        self.created
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_is_absolute_http_with_a_host() {
        assert_eq!(
            BookmarkUrl::new(" https://example.com/a?b#c ")
                .unwrap()
                .as_str(),
            "https://example.com/a?b#c"
        );
        assert!(BookmarkUrl::new("http://localhost:8000").is_ok());
        for bad in [
            "example.com",
            "ftp://example.com",
            "https://",
            "https:///path",
            "https://exa mple.com",
        ] {
            assert!(BookmarkUrl::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_title_is_trimmed_and_not_blank() {
        assert_eq!(BookmarkTitle::new("  Rust  ").unwrap().as_str(), "Rust");
        assert!(BookmarkTitle::new("   ").is_err());
        assert!(BookmarkTitle::new("x".repeat(BookmarkTitle::MAX_LEN + 1)).is_err());
    }

    #[test]
    fn tags_are_lower_case_sorted_and_unique() {
        let tags = Tags::new(["Rust".into(), "grpc".into(), " rust ".into()]).unwrap();
        assert_eq!(tags.as_slice(), ["grpc", "rust"]);
        assert!(Tags::new([" ".to_string()]).is_err());
        assert!(Tags::new((0..=Tags::MAX).map(|n| format!("t{n}"))).is_err());
    }

    #[test]
    fn a_stored_bookmark_that_breaks_a_rule_does_not_load() {
        let stored = serde_json::json!({
            "id": Uuid::new_v4(),
            "url": "not a url",
            "title": "Broken",
            "tags": [],
            "created": "2026-12-08T10:00:00Z",
        });
        assert!(serde_json::from_value::<Bookmark>(stored).is_err());
    }
}
