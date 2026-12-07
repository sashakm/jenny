//! A report: a title, the department it belongs to, and who filed it.

use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A report's identity, given when it is filed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReportId(Uuid);

impl ReportId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for ReportId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The id a path names. One that is not a UUID names no report.
impl std::str::FromStr for ReportId {
    type Err = DomainError;

    fn from_str(raw: &str) -> DomainResult<Self> {
        Uuid::parse_str(raw)
            .map(Self)
            .map_err(|_| DomainError::not_found())
    }
}

/// What a report is about: 1 to [`MAX_LEN`](Self::MAX_LEN) characters, not all blank.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Title(String);

impl Title {
    pub const MAX_LEN: usize = 200;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        if raw.trim().is_empty() || raw.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a title has 1 to {} characters, not all blank",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Title {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Title> for String {
    fn from(title: Title) -> Self {
        title.0
    }
}

/// A department's name, as the identity provider spells it (`finance`, `engineering`):
/// lower-case letters and dashes, 1 to 64 of them.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Department(String);

impl Department {
    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let valid = (1..=64).contains(&raw.len())
            && raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
        if !valid {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not a department: 1 to 64 lower-case letters and dashes"
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Department {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<Department> for String {
    fn from(department: Department) -> Self {
        department.0
    }
}

/// Who filed a report: the principal's id, and the name they gave themselves then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    /// The principal's id: the identity provider's `sub`.
    pub id: String,
    /// The display name the author had set in their profile when they filed it. A
    /// claimed value, so it is shown and never trusted.
    pub name: String,
}

/// The aggregate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Report {
    id: ReportId,
    /// The department it belongs to; never changes.
    department: Department,
    title: Title,
    author: Author,
}

impl Report {
    /// A new report in `department`, filed by `author`.
    pub fn file(department: Department, title: Title, author: Author) -> Self {
        Self {
            id: ReportId::generate(),
            department,
            title,
            author,
        }
    }

    pub fn id(&self) -> ReportId {
        self.id
    }

    pub fn department(&self) -> &Department {
        &self.department
    }

    pub fn title(&self) -> &Title {
        &self.title
    }

    pub fn author(&self) -> &Author {
        &self.author
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_neither_blank_nor_too_long() {
        assert!(Title::new("Q3 travel costs").is_ok());
        for bad in [String::new(), "   ".into(), "x".repeat(Title::MAX_LEN + 1)] {
            assert!(Title::new(bad.clone()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_department_is_lower_case_letters_and_dashes() {
        assert!(Department::new("finance").is_ok());
        assert!(Department::new("customer-care").is_ok());
        for bad in ["", "Finance", "fin ance", "fin/ance", &"x".repeat(65)] {
            assert!(Department::new(bad).is_err(), "{bad:?}");
        }
        let stored = serde_json::json!({
            "id": Uuid::new_v4(), "department": "Finance", "title": "x",
            "author": { "id": "a", "name": "A" }
        });
        assert!(serde_json::from_value::<Report>(stored).is_err());
    }
}
