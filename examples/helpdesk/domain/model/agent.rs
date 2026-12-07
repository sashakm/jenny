//! An agent: a person who answers tickets, in one team.
//!
//! Its shape is fixed and other tools read it (a roster, a staffing report, a join with
//! the HR system), so it is kept in a table with a column per field (`main.rs`,
//! `migrations/`). Nothing here says so: the aggregate is the same plain serde type as
//! one kept in a `jsonb` document.
//!
//! Who an agent *is* to Cedar is not here: that is the person's token (its `sub` is the
//! agent's principal id) and their membership of the team's scope. This is what the
//! helpdesk itself keeps about them in one team: a name to show there, and that they
//! hear of its escalations. A person on two teams has a row in each, keyed by team and
//! principal, so no tenant's roster ever reads or blocks another's.

use jenny::domain::ScopeId;
use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};

/// The principal an agent is: the id their token names (`sub`). 1 to 128 characters, no
/// whitespace or `/`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        if raw.is_empty()
            || raw.chars().count() > 128
            || raw
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '/')
        {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not an agent id: 1 to 128 characters, no whitespace or `/`"
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for AgentId {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<AgentId> for String {
    fn from(id: AgentId) -> Self {
        id.0
    }
}

/// The name an agent is shown by: 1 to [`MAX_LEN`](Self::MAX_LEN) characters, trimmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentName(String);

impl AgentName {
    pub const MAX_LEN: usize = 120;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a name has 1 to {} characters, not all blank",
                Self::MAX_LEN
            )));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AgentName {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<AgentName> for String {
    fn from(name: AgentName) -> Self {
        name.0
    }
}

/// A roster entry's identity: `<team>/<principal>`, one per person per team.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RosterKey(String);

impl RosterKey {
    pub fn of(team: &ScopeId, principal: &AgentId) -> Self {
        Self(format!("{team}/{principal}"))
    }
}

impl std::fmt::Display for RosterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The aggregate: one row of `agents`, a person on one team's roster.
// ANCHOR: agent
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Agent {
    id: RosterKey,
    principal: AgentId,
    team: ScopeId,
    name: AgentName,
}
// ANCHOR_END: agent

impl Agent {
    pub fn new(principal: AgentId, team: ScopeId, name: AgentName) -> Self {
        Self {
            id: RosterKey::of(&team, &principal),
            principal,
            team,
            name,
        }
    }

    /// Show them as `name`.
    pub fn rename(&mut self, name: AgentName) {
        self.name = name;
    }

    /// The person.
    pub fn id(&self) -> &AgentId {
        &self.principal
    }

    pub fn team(&self) -> &ScopeId {
        &self.team
    }

    pub fn name(&self) -> &AgentName {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_names_are_checked_on_the_way_in_and_out() {
        assert!(AgentId::new("alice").is_ok());
        for bad in ["", "a b", "a/b"] {
            assert!(AgentId::new(bad).is_err(), "{bad:?}");
        }
        assert_eq!(AgentName::new(" Alice ").unwrap().as_str(), "Alice");
        assert!(AgentName::new("  ").is_err());
        let stored = serde_json::json!({
            "id": "acme.support/alice", "principal": "alice", "team": "acme.support", "name": ""
        });
        assert!(serde_json::from_value::<Agent>(stored).is_err());
    }

    #[test]
    fn a_person_has_an_entry_per_team() {
        let alice = AgentId::new("alice").unwrap();
        let name = AgentName::new("Alice").unwrap();
        let support = Agent::new(
            alice.clone(),
            ScopeId::new("acme.support").unwrap(),
            name.clone(),
        );
        let billing = Agent::new(alice, ScopeId::new("globex.billing").unwrap(), name);
        let key = |agent: &Agent| serde_json::to_value(agent).unwrap()["id"].clone();
        assert_eq!(key(&support), "acme.support/alice");
        assert_eq!(key(&billing), "globex.billing/alice");
    }
}
