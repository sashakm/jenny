//! Stored scopes in the authorizer's snapshot (ADR-025): its configuration, the index it
//! holds, and the readiness check that reports how fresh it is.
//!
//! See [Scopes](super#scopes) in the authorizer's documentation for what a request sees.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use thiserror::Error;

use jenny_core::domain::DomainError;
use jenny_core::domain::policy_link::PolicyLink;
use jenny_core::domain::scope::{Member, Scope, ScopeId};
use jenny_core::port::outbound::HealthCheck;
use jenny_core::port::{PolicyLinks, ScopeTree, Scopes, ScopesStale};

use crate::authentication::signed_key::deserialize_duration;

/// How often the snapshot re-reads scopes unless `refresh_interval` says otherwise: 10 s.
pub const DEFAULT_SCOPE_REFRESH_INTERVAL: Duration = Duration::from_secs(10);

/// How long without a successful refresh before every request is unavailable, unless
/// `max_staleness` says otherwise: 5 min.
pub const DEFAULT_SCOPE_MAX_STALENESS: Duration = Duration::from_secs(5 * 60);

/// Where `security.scopes` keeps scopes and memberships. `jenny-server` builds the
/// stores from its own configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopeStore {
    /// In the process: one replica, or tests. Lost on restart.
    Memory,
    /// The tables `jenny_scopes` and `jenny_scope_memberships` in `persistence.postgres`.
    Postgres,
    /// The buckets `<namespace>-scopes` and `<namespace>-scope-memberships` over
    /// `messaging.nats`.
    Nats,
}

/// `security.scopes`.
///
/// ```yaml
/// security:
///   scopes:
///     store: postgres          # memory | postgres | nats; or JennyServer::with_scopes
///     refresh_interval: 10s
///     max_staleness: 5m
///     max_links_per_scope: 100 # policy links a delegate may make in one scope
/// ```
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ScopesConfig {
    /// Where they live. Unset, the service hands its own store to
    /// `JennyServer::with_scopes`.
    #[serde(default)]
    pub store: Option<ScopeStore>,
    /// How often every replica re-reads them: `10s`, `1m` or seconds. Default: 10 s.
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub refresh_interval: Option<Duration>,
    /// How long without a successful refresh before every request is answered unavailable
    /// (503 with `Retry-After`) and readiness fails. Default: 5 min.
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub max_staleness: Option<Duration>,
    /// How many policy links one scope may hold (ADR-025, #46). Default: 100. Checked
    /// before each link is written, so links made at the same moment may exceed it by a
    /// few.
    #[serde(default)]
    pub max_links_per_scope: Option<usize>,
}

impl ScopesConfig {
    /// The settings, with defaults filled in.
    pub fn settings(&self) -> Result<ScopeSettings, ScopesConfigError> {
        ScopeSettings::new(
            self.refresh_interval
                .unwrap_or(DEFAULT_SCOPE_REFRESH_INTERVAL),
            self.max_staleness.unwrap_or(DEFAULT_SCOPE_MAX_STALENESS),
        )
    }

    /// `max_links_per_scope`, or its default,
    /// [`DEFAULT_MAX_LINKS_PER_SCOPE`](jenny_core::delegation::DEFAULT_MAX_LINKS_PER_SCOPE).
    pub fn links_per_scope(&self) -> usize {
        self.max_links_per_scope
            .unwrap_or(jenny_core::delegation::DEFAULT_MAX_LINKS_PER_SCOPE)
    }
}

/// Why `security.scopes` is refused.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopesConfigError {
    #[error("`refresh_interval` must be longer than zero")]
    RefreshInterval,
    #[error(
        "`max_staleness` ({}s) must be longer than `refresh_interval` ({}s)",
        max_staleness.as_secs(),
        refresh_interval.as_secs()
    )]
    MaxStaleness {
        refresh_interval: Duration,
        max_staleness: Duration,
    },
}

/// How often scopes are re-read, and how stale they may get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeSettings {
    refresh_interval: Duration,
    max_staleness: Duration,
}

impl Default for ScopeSettings {
    /// 10 s and 5 min.
    fn default() -> Self {
        Self {
            refresh_interval: DEFAULT_SCOPE_REFRESH_INTERVAL,
            max_staleness: DEFAULT_SCOPE_MAX_STALENESS,
        }
    }
}

impl ScopeSettings {
    /// Fails when `refresh_interval` is zero or `max_staleness` is not longer than it:
    /// every refresh would come too late.
    pub fn new(
        refresh_interval: Duration,
        max_staleness: Duration,
    ) -> Result<Self, ScopesConfigError> {
        if refresh_interval.is_zero() {
            return Err(ScopesConfigError::RefreshInterval);
        }
        if max_staleness <= refresh_interval {
            return Err(ScopesConfigError::MaxStaleness {
                refresh_interval,
                max_staleness,
            });
        }
        Ok(Self {
            refresh_interval,
            max_staleness,
        })
    }

    pub fn refresh_interval(&self) -> Duration {
        self.refresh_interval
    }

    pub fn max_staleness(&self) -> Duration {
        self.max_staleness
    }
}

/// Why scopes could not be loaded into the snapshot.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ScopesError {
    /// The store could not be read.
    #[error("could not read the scopes or policy links: {0}")]
    Store(#[from] DomainError),
    /// The stored hierarchy has a cycle, written around the use cases.
    #[error("the stored scopes have a cycle: {}", .0.join(" → "))]
    Cycle(Vec<String>),
    /// The authorizer has no scopes source.
    #[error("no scopes are configured")]
    NotConfigured,
    /// Reading them took longer than `refresh_interval`.
    #[error("reading the scopes took longer than {}s", .0.as_secs_f32())]
    Timeout(Duration),
}

/// Every scope's stored parents, and every principal's direct scopes: what the snapshot
/// adds to requests. Ids are the scope ids as stored, before any namespace. With policy
/// links attached, every link too, which the snapshot checks and links into its policy
/// set.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScopeIndex {
    pub(crate) parents: HashMap<String, Vec<String>>,
    pub(crate) memberships: HashMap<Member, Vec<String>>,
    /// The scopes with `open_grants`.
    pub(crate) open_grants: HashSet<String>,
    /// Every stored link, in id order.
    pub(crate) links: Vec<PolicyLink>,
}

impl ScopeIndex {
    /// Everything in `scopes`, and in `links` when given; a cycle fails.
    pub(crate) async fn load(
        scopes: &dyn Scopes,
        links: Option<&dyn PolicyLinks>,
    ) -> Result<Self, ScopesError> {
        let all = scopes.all_scopes().await?;
        let memberships = scopes.all_memberships().await?;
        let mut links = match links {
            Some(links) => links.all_links().await?,
            None => Vec::new(),
        };
        links.sort_by(|a, b| a.id().cmp(b.id()));
        let index = Self {
            parents: all
                .iter()
                .map(|scope| (scope.id().to_string(), names(scope.parents())))
                .collect(),
            memberships: memberships
                .into_iter()
                .filter(|membership| !membership.scopes().is_empty())
                .map(|membership| (membership.member().clone(), names(membership.scopes())))
                .collect(),
            open_grants: all
                .iter()
                .filter(|scope| scope.open_grants())
                .map(|scope| scope.id().to_string())
                .collect(),
            links,
        };
        if let Some(cycle) = find_cycle(&all) {
            return Err(ScopesError::Cycle(cycle));
        }
        Ok(index)
    }

    /// `start` and every scope above it, each once, however the stored data is shaped.
    pub(crate) fn ancestors<'a>(
        &'a self,
        start: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<&'a str> {
        let mut seen = BTreeSet::new();
        let mut pending: Vec<&str> = start.into_iter().collect();
        while let Some(next) = pending.pop() {
            if !seen.insert(next) {
                continue;
            }
            if let Some(parents) = self.parents.get(next) {
                pending.extend(parents.iter().map(String::as_str));
            }
        }
        seen
    }
}

fn names(ids: &BTreeSet<ScopeId>) -> Vec<String> {
    ids.iter().map(ToString::to_string).collect()
}

/// A cycle among `scopes`' parent links, as the path that closes it, if there is one.
fn find_cycle(scopes: &[Scope]) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    let parents: BTreeMap<&str, Vec<&str>> = scopes
        .iter()
        .map(|scope| {
            (
                scope.id().as_str(),
                scope.parents().iter().map(ScopeId::as_str).collect(),
            )
        })
        .collect();
    let mut marks: HashMap<&str, Mark> = HashMap::new();
    for &root in parents.keys() {
        if marks.contains_key(root) {
            continue;
        }
        // Depth first, without recursion: (scope, index of its next parent).
        let mut path: Vec<(&str, usize)> = vec![(root, 0)];
        marks.insert(root, Mark::Open);
        while let Some((scope, next)) = path.last_mut() {
            let scope = *scope;
            let Some(&parent) = parents.get(scope).and_then(|p| p.get(*next)) else {
                marks.insert(scope, Mark::Done);
                path.pop();
                continue;
            };
            *next += 1;
            match marks.get(parent) {
                Some(Mark::Done) => {}
                Some(Mark::Open) => {
                    let start = path.iter().position(|(s, _)| *s == parent).unwrap_or(0);
                    let mut cycle: Vec<String> =
                        path[start..].iter().map(|(s, _)| s.to_string()).collect();
                    cycle.push(parent.to_string());
                    return Some(cycle);
                }
                None => {
                    marks.insert(parent, Mark::Open);
                    path.push((parent, 0));
                }
            }
        }
    }
    None
}

/// The authorizer as the [`ScopeTree`] an event feed matches scopes with (ADR-022), from
/// the scope snapshot it authorizes with, so both judge from the same one.
///
/// Without stored scopes, a scope is within itself only, as [`ExactScopes`] says. With
/// them, ancestors follow the stored parents, and before the first load or once no
/// refresh has succeeded for `max_staleness` the answer is [`ScopesStale`], as every
/// request is unavailable then.
///
/// [`ExactScopes`]: jenny_core::port::ExactScopes
impl ScopeTree for super::CedarAuthorizer {
    fn ancestors(&self, scope: &ScopeId) -> Result<Vec<ScopeId>, ScopesStale> {
        if !self.has_scopes() {
            return Ok(vec![scope.clone()]);
        }
        self.scopes_freshness().map_err(ScopesStale::new)?;
        let snapshot = self.current.load();
        let Some(index) = &snapshot.scopes else {
            return Err(ScopesStale::new("the scopes have not loaded yet"));
        };
        let mut ancestors = vec![scope.clone()];
        for id in index.ancestors([scope.as_str()]) {
            if id != scope.as_str()
                && let Ok(ancestor) = ScopeId::new(id)
            {
                ancestors.push(ancestor);
            }
        }
        Ok(ancestors)
    }
}

/// Readiness for an authorizer with scopes, named `scopes`: not ready before the first
/// load, and once no refresh has succeeded for `max_staleness`, as every request is
/// unavailable then.
#[derive(Clone, Debug)]
pub struct ScopesCheck(Arc<super::CedarAuthorizer>);

impl ScopesCheck {
    pub fn new(authorizer: Arc<super::CedarAuthorizer>) -> Self {
        Self(authorizer)
    }
}

#[async_trait]
impl HealthCheck for ScopesCheck {
    fn name(&self) -> &str {
        "scopes"
    }

    fn kind(&self) -> &str {
        "security"
    }

    async fn check(&self) -> Result<(), String> {
        self.0.scopes_freshness()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(id: &str, parents: &[&str]) -> Scope {
        parents
            .iter()
            .fold(Scope::new(ScopeId::new(id).unwrap()), |scope, parent| {
                scope.with_parent(ScopeId::new(*parent).unwrap())
            })
    }

    #[test]
    fn cycles_are_found_and_named_and_a_diamond_is_not_one() {
        let diamond = [
            scope("acme", &[]),
            scope("sales", &["acme"]),
            scope("eng", &["acme"]),
            scope("devrel", &["sales", "eng"]),
        ];
        assert_eq!(find_cycle(&diamond), None);
        assert_eq!(
            find_cycle(&[scope("a", &["a"])]),
            Some(vec!["a".to_string(), "a".to_string()])
        );
        let cycle = find_cycle(&[
            scope("root", &[]),
            scope("a", &["root", "c"]),
            scope("b", &["a"]),
            scope("c", &["b"]),
        ])
        .unwrap();
        assert_eq!(cycle.len(), 4, "{cycle:?}");
        assert_eq!(cycle.first(), cycle.last());
    }

    #[test]
    fn ancestors_stop_at_what_they_have_seen() {
        let index = ScopeIndex {
            parents: [
                ("a".to_string(), vec!["b".to_string()]),
                ("b".to_string(), vec!["a".to_string(), "c".to_string()]),
            ]
            .into(),
            ..ScopeIndex::default()
        };
        assert_eq!(
            index.ancestors(["a"]).into_iter().collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            index.ancestors(["unknown"]).into_iter().collect::<Vec<_>>(),
            ["unknown"]
        );
    }

    #[test]
    fn settings_refuse_a_staleness_shorter_than_the_interval() {
        let config: ScopesConfig = serde_json::from_value(serde_json::json!({
            "store": "nats", "refresh_interval": "30s", "max_staleness": "20s"
        }))
        .unwrap();
        assert_eq!(config.store, Some(ScopeStore::Nats));
        assert!(matches!(
            config.settings(),
            Err(ScopesConfigError::MaxStaleness { .. })
        ));
        let defaults = ScopesConfig::default().settings().unwrap();
        assert_eq!(defaults, ScopeSettings::default());
        assert_eq!(defaults.refresh_interval(), Duration::from_secs(10));
        assert_eq!(defaults.max_staleness(), Duration::from_secs(300));
        assert_eq!(ScopesConfig::default().links_per_scope(), 100);
        let limited: ScopesConfig =
            serde_json::from_value(serde_json::json!({ "max_links_per_scope": 3 })).unwrap();
        assert_eq!(limited.links_per_scope(), 3);
        assert!(
            serde_json::from_value::<ScopesConfig>(serde_json::json!({ "stale": "1m" })).is_err()
        );
    }
}
