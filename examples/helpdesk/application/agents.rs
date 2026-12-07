//! The agent use cases: a tenant admin keeps the roster of each team.

use std::sync::Arc;

use jenny::domain::{Check, Filter, ScopeId};
use jenny::{Context, Criteria, DomainResult, Loaded, StoreExt, use_cases};

use super::access::{self, AGENT, AGENTS, action};
use crate::domain::model::agent::{Agent, AgentId, AgentName, RosterKey};
use crate::domain::port::{AgentStore, Scopes};

/// Everything the helpdesk does with agents.
#[derive(Clone)]
pub struct Agents {
    agents: Arc<AgentStore>,
    scopes: Arc<dyn Scopes>,
}

#[use_cases]
impl Agents {
    pub fn new(agents: Arc<AgentStore>, scopes: Arc<dyn Scopes>) -> Self {
        Self { agents, scopes }
    }

    /// Put `id` on the roster of `team` as `name`, or rename them there.
    ///
    /// The roster entry is keyed by team and person, so this reads and writes `team`'s
    /// entry only: what another tenant's roster holds is never looked at, nor revealed.
    pub async fn register(
        &self,
        team: ScopeId,
        id: AgentId,
        name: AgentName,
        cx: &Context,
    ) -> DomainResult<Loaded<Agent>> {
        access::authorize_in_team(
            self.scopes.as_ref(),
            action::MANAGE_AGENT,
            AGENT,
            id.as_str(),
            &team,
            cx,
        )
        .await?;
        let key = RosterKey::of(&team, &id);
        if self.agents.find(&key).await?.is_none() {
            return self.agents.insert(Agent::new(id, team, name)).await;
        }
        let changed = self
            .agents
            .change(&key, |agent| {
                agent.rename(name);
                Ok(())
            })
            .await?;
        Ok(changed.aggregate)
    }

    /// The agents of `team`, filtered, sorted and paged as `criteria` says.
    pub async fn list(
        &self,
        team: ScopeId,
        criteria: Criteria,
        cx: &Context,
    ) -> DomainResult<Vec<Agent>> {
        access::authorize_in_team(
            self.scopes.as_ref(),
            action::LIST_AGENTS,
            AGENTS,
            team.as_str(),
            &team,
            cx,
        )
        .await?;
        let criteria = criteria.with_filter(Filter::new("team", Check::Eq, team.as_str())?);
        let mut found = self.agents.list(&criteria).await?;
        found.retain(|agent| agent.team() == &team);
        Ok(found)
    }
}
