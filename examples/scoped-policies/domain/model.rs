//! An issue: a title, whether it is open, and the project it was filed in.

use jenny::domain::ScopeId;
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// An issue's identity, given when it is filed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IssueId(Uuid);

impl IssueId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for IssueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The id a path names. One that is not a UUID names no issue.
impl std::str::FromStr for IssueId {
    type Err = DomainError;

    fn from_str(raw: &str) -> DomainResult<Self> {
        Uuid::parse_str(raw)
            .map(Self)
            .map_err(|_| DomainError::not_found())
    }
}

/// What an issue is about: 1 to [`MAX_LEN`](Self::MAX_LEN) characters, not all blank.
/// It deserialises through [`new`](Self::new), so a stored title that breaks this fails
/// to load.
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

/// Whether an issue still needs work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Open,
    Closed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl std::str::FromStr for Status {
    type Err = DomainError;

    fn from_str(raw: &str) -> DomainResult<Self> {
        match raw {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            other => Err(DomainError::invalid(format!(
                "`{other}` is not a status: `open` or `closed`"
            ))),
        }
    }
}

/// The aggregate. `scopes = project`: its change events say which scope it is in, so a
/// feed filtered by scope would see them (ADR-022); this example streams nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
#[aggregate(scopes = project)]
pub struct Issue {
    id: IssueId,
    /// The project it was filed in, a scope. It never changes: moving an issue would be
    /// a write in two projects, and this example has no use for it.
    project: ScopeId,
    title: Title,
    status: Status,
}

impl Issue {
    /// A new, open issue in `project`.
    pub fn file(project: ScopeId, title: Title) -> Self {
        Self {
            id: IssueId::generate(),
            project,
            title,
            status: Status::Open,
        }
    }

    pub fn id(&self) -> IssueId {
        self.id
    }

    pub fn project(&self) -> &ScopeId {
        &self.project
    }

    pub fn title(&self) -> &Title {
        &self.title
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// Retitle it, and open or close it.
    pub fn edit(&mut self, title: Title, status: Status) {
        self.title = title;
        self.status = status;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_neither_blank_nor_too_long() {
        assert!(Title::new("Login fails on Safari").is_ok());
        for bad in [String::new(), "   ".into(), "x".repeat(Title::MAX_LEN + 1)] {
            assert!(Title::new(bad.clone()).is_err(), "{bad:?}");
        }
        let stored = serde_json::json!({
            "id": Uuid::new_v4(), "project": "acme.platform.api", "title": " ", "status": "open"
        });
        assert!(serde_json::from_value::<Issue>(stored).is_err());
    }

    #[test]
    fn an_issue_is_filed_open_in_its_project_and_says_so_to_feeds() {
        let project = ScopeId::new("acme.platform.api").unwrap();
        let mut issue = Issue::file(project.clone(), Title::new("Flaky test").unwrap());
        assert_eq!(issue.status(), Status::Open);
        assert_eq!(Aggregate::scopes(&issue), vec![project]);
        issue.edit(Title::new("Flaky test, fixed").unwrap(), Status::Closed);
        assert_eq!(issue.status(), Status::Closed);
        assert_eq!(issue.title().as_str(), "Flaky test, fixed");
    }

    #[test]
    fn a_status_is_open_or_closed() {
        assert_eq!("open".parse::<Status>().unwrap(), Status::Open);
        assert_eq!("closed".parse::<Status>().unwrap(), Status::Closed);
        assert!("done".parse::<Status>().is_err());
    }
}
