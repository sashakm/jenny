//! People, and the one rule following has.
//!
//! A person is an aggregate, stored as a document. A follow is not: it is a relationship
//! between two people, which lives in the graph and has no state of its own to version.
//! What the domain guards is who may follow whom.

use jenny::port::UseCaseError;
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};

/// A person's handle: `ada`, `grace_h`. Their identity, the key their document is stored
/// under, and how the graph knows them.
///
/// Lower-case ASCII letters, digits and `_`, starting with a letter, at most
/// [`MAX_LEN`](Self::MAX_LEN) characters. It deserialises through [`new`](Self::new), so
/// a stored handle that breaks the rule fails to load.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Handle(String);

impl Handle {
    pub const MAX_LEN: usize = 30;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let mut chars = raw.chars();
        let well_formed = chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && raw.len() <= Self::MAX_LEN;
        if !well_formed {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not a handle: use at most {} lower-case letters, digits and `_`, \
                 starting with a letter",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Handle {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Handle> for String {
    fn from(handle: Handle) -> Self {
        handle.0
    }
}

impl std::fmt::Display for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a person is called: not blank, at most [`MAX_LEN`](Self::MAX_LEN) characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DisplayName(String);

impl DisplayName {
    pub const MAX_LEN: usize = 80;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::invalid("a display name must not be empty"));
        }
        if trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a display name is at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DisplayName {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<DisplayName> for String {
    fn from(name: DisplayName) -> Self {
        name.0
    }
}

/// The aggregate: a person, stored as one `jsonb` document under their handle. Whom
/// they follow is not here: that is the graph's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Person {
    #[aggregate(id)]
    handle: Handle,
    display_name: DisplayName,
}

impl Person {
    pub fn new(handle: Handle, display_name: DisplayName) -> Self {
        Self {
            handle,
            display_name,
        }
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn display_name(&self) -> &DisplayName {
        &self.display_name
    }
}

/// One person following another: never themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Follow {
    who: Handle,
    whom: Handle,
}

impl Follow {
    /// `who` following `whom`, or [`FollowError::Yourself`] when they are the same.
    pub fn new(who: Handle, whom: Handle) -> Result<Self, FollowError> {
        if who == whom {
            return Err(FollowError::Yourself);
        }
        Ok(Self { who, whom })
    }

    pub fn who(&self) -> &Handle {
        &self.who
    }

    pub fn whom(&self) -> &Handle {
        &self.whom
    }
}

/// Why a follow or an unfollow failed.
///
/// Following yourself is a request that is well formed and still cannot be applied, which
/// no [`DomainError`] says (`Invalid` is a malformed request, 400), so it is an error of
/// the domain's own, and the REST adapter answers it 422.
#[derive(Debug)]
pub enum FollowError {
    /// Someone tried to follow (or unfollow) themselves.
    Yourself,
    /// Anything else: an unknown person (404), a store or graph that failed (500).
    Domain(DomainError),
}

impl From<DomainError> for FollowError {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl std::fmt::Display for FollowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Yourself => f.write_str("nobody can follow themselves"),
            Self::Domain(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for FollowError {}

/// So `#[use_cases]` can label a failed follow in its span and metrics.
impl UseCaseError for FollowError {
    fn kind(&self) -> &'static str {
        match self {
            Self::Yourself => "yourself",
            Self::Domain(error) => error.kind(),
        }
    }
}

/// How many suggestions to make: 1 to [`MAX`](Self::MAX), [`DEFAULT`](Self::DEFAULT)
/// unless asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuggestionLimit(u32);

impl SuggestionLimit {
    pub const DEFAULT: u32 = 10;
    pub const MAX: u32 = 50;

    pub fn new(limit: u32) -> DomainResult<Self> {
        if !(1..=Self::MAX).contains(&limit) {
            return Err(DomainError::invalid(format!(
                "a limit is between 1 and {}",
                Self::MAX
            )));
        }
        Ok(Self(limit))
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl Default for SuggestionLimit {
    fn default() -> Self {
        Self(Self::DEFAULT)
    }
}

/// Someone two hops away, and through how many of the people you follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub handle: Handle,
    pub via: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(raw: &str) -> Handle {
        Handle::new(raw).unwrap()
    }

    #[test]
    fn a_handle_is_a_plain_lower_case_identifier() {
        assert_eq!(handle("grace_h2").as_str(), "grace_h2");
        for bad in [
            "",
            "Ada",
            "2ada",
            "_ada",
            "a da",
            "ad-a",
            "ädä",
            &"a".repeat(Handle::MAX_LEN + 1),
        ] {
            assert!(Handle::new(bad).is_err(), "{bad}");
        }
        let stored: Result<Handle, _> = serde_json::from_str("\"Not A Handle\"");
        assert!(stored.is_err());
    }

    #[test]
    fn a_display_name_is_trimmed_and_must_carry_something() {
        assert_eq!(DisplayName::new("  Ada ").unwrap().as_str(), "Ada");
        assert!(DisplayName::new("  ").is_err());
        assert!(DisplayName::new("x".repeat(DisplayName::MAX_LEN + 1)).is_err());
    }

    #[test]
    fn nobody_follows_themselves() {
        let follow = Follow::new(handle("ada"), handle("bob")).unwrap();
        assert_eq!(
            (follow.who().as_str(), follow.whom().as_str()),
            ("ada", "bob")
        );
        assert!(matches!(
            Follow::new(handle("ada"), handle("ada")),
            Err(FollowError::Yourself)
        ));
    }

    #[test]
    fn a_limit_is_bounded() {
        assert_eq!(SuggestionLimit::default().get(), SuggestionLimit::DEFAULT);
        assert_eq!(SuggestionLimit::new(1).unwrap().get(), 1);
        assert!(SuggestionLimit::new(0).is_err());
        assert!(SuggestionLimit::new(SuggestionLimit::MAX + 1).is_err());
    }
}
