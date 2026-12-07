//! The issue use cases, and the one step a scoped service must not forget: telling
//! Cedar where each issue is.
//!
//! Every use case asks Cedar first, through [`Context::authorize`], about the issue (or,
//! for a listing, the project's [`ISSUES_KIND`]) as [`resource`] builds it: inside its
//! project's `Scope`, so that jenny can add the team and the tenant above it from the
//! stored scopes. An issue left out of its scope is in no scope at all: no member's
//! permit reaches it, no scoped key covers it, and no `forbid … resource in Scope::…`
//! guards it.
//!
//! For an existing issue the project is the one the store says it is in, never one a
//! request names, so a caller cannot borrow another project's rights by asking through
//! it. Filing and listing ask about the project the path names, which is the question
//! they put.
//!
//! Issues are filed in projects only: a scope two levels down, whose parents (its
//! teams) are not tenants, and whose id is lower-case. A team or a tenant holds none,
//! so `resource.teams` is always a team, and a listing's filter matches its project's
//! id alone.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use jenny::domain::scope::SCOPE_KIND;
use jenny::domain::{Check, Filter, Scope, ScopeId};
use jenny::{
    AccessRequest, Context, Criteria, DomainError, DomainResult, Loaded, Resource, Store, StoreExt,
    Version, use_cases,
};
use serde_json::{Value, json};

use crate::domain::model::{Issue, IssueId, Status, Title};
use crate::domain::port::{IssueStore, Scopes};

/// The Cedar type of an issue.
pub const ISSUE_KIND: &str = "Issue";
/// The Cedar type of a project's issues as a whole, which listing asks about.
pub const ISSUES_KIND: &str = "Issues";

/// Reading an issue.
pub const READ: &str = "read-issue";
/// Listing a project's issues.
pub const LIST: &str = "list-issues";
/// Filing and editing an issue.
pub const WRITE: &str = "write-issue";
/// Deleting an issue.
pub const DELETE: &str = "delete-issue";

/// Where a project sits in the stored scope tree, for the policies' `resource.teams` and
/// `resource.tenants`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Placement {
    /// The scopes the project is directly nested in.
    pub teams: BTreeSet<ScopeId>,
    /// The root scopes above it: its tenants (the project itself, if it is one).
    pub tenants: BTreeSet<ScopeId>,
}

impl Placement {
    /// Whether it is a project: it has parents, and none of them is a tenant.
    pub fn is_project(&self) -> bool {
        !self.teams.is_empty() && self.teams.is_disjoint(&self.tenants)
    }
}

/// Refuse a project id with an upper-case letter. Scope ids are case-sensitive, and the
/// store's text filters are not: with lower-case ids only, `project = acme.platform.api`
/// matches that project's issues and no others, and a listing's pages are exact.
fn lower_case(project: &ScopeId) -> DomainResult<()> {
    if project.as_str().bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(DomainError::invalid(format!(
            "`{project}` is not a project: project ids are lower-case"
        )));
    }
    Ok(())
}

/// The request's resource for an issue (or a project's issues) in `project`.
///
/// **This is the line.** `within(Scope project)` puts the resource inside its project:
/// Cedar then sees it `in` the project, and, as jenny adds each stored scope's parents,
/// in the team and the tenant above it. That is what `resource in Scope::"…"` in a
/// forbid, `resource in ?resource` in a linked template, and a key scoped to the project
/// (ADR-023) all test. The attributes give the policies the scopes above the project
/// without naming them (see `policies/schema.cedarschema`).
pub fn resource(kind: &str, id: &str, project: &ScopeId, placement: &Placement) -> Resource {
    Resource::new(kind, id)
        .within(Resource::new(SCOPE_KIND, project))
        .with_attribute("teams", entities(&placement.teams))
        .with_attribute("tenants", entities(&placement.tenants))
}

/// A set of `Scope` entity references, in Cedar's JSON form.
fn entities(scopes: &BTreeSet<ScopeId>) -> Value {
    Value::Array(
        scopes
            .iter()
            .map(|id| json!({ "__entity": { "type": SCOPE_KIND, "id": id.as_str() } }))
            .collect(),
    )
}

/// What an edit sets.
pub struct EditIssue {
    pub title: Title,
    pub status: Status,
}

/// Everything the tracker does with issues.
#[derive(Clone)]
pub struct Issues {
    store: Arc<IssueStore>,
    scopes: Arc<dyn Scopes>,
}

impl Issues {
    /// Where `project` sits, read from the stored scopes; `None` when it does not exist.
    ///
    /// Read on every request rather than kept on the issue: a scope moved or merged
    /// (`PUT /j/scopes/{id}/parents`, `POST /j/scopes/{id}/merge`) moves its issues with
    /// it at once.
    pub async fn placement(&self, project: &ScopeId) -> DomainResult<Option<Placement>> {
        let Some(found) = Store::<Scope>::find(self.scopes.as_ref(), project).await? else {
            return Ok(None);
        };
        let teams = found.parents().clone();
        let mut tenants = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut pending = vec![found.into_inner()];
        while let Some(scope) = pending.pop() {
            if !seen.insert(scope.id().clone()) {
                continue;
            }
            if scope.is_root() {
                tenants.insert(scope.id().clone());
                continue;
            }
            for parent in scope.parents() {
                if let Some(parent) = Store::<Scope>::find(self.scopes.as_ref(), parent).await? {
                    pending.push(parent.into_inner());
                }
            }
        }
        Ok(Some(Placement { teams, tenants }))
    }

    /// Ask Cedar whether the caller may `action` the `kind` `id` in `project`. Answers
    /// where the project is, `None` when it does not exist, which is only said once Cedar
    /// has allowed the request, so a caller learns nothing of projects it may not see.
    async fn authorize(
        &self,
        action: &str,
        kind: &str,
        id: &str,
        project: &ScopeId,
        cx: &Context,
    ) -> DomainResult<Option<Placement>> {
        let placement = self.placement(project).await?;
        let asked = resource(
            kind,
            id,
            project,
            placement.as_ref().unwrap_or(&Placement::default()),
        );
        cx.authorize(&AccessRequest::new(action, asked)).await?;
        Ok(placement)
    }

    /// [`authorize`](Self::authorize) for filing and listing in `project`, which must be
    /// a project.
    async fn authorize_project(
        &self,
        action: &str,
        kind: &str,
        id: &str,
        project: &ScopeId,
        cx: &Context,
    ) -> DomainResult<()> {
        lower_case(project)?;
        match self.authorize(action, kind, id, project, cx).await? {
            None => Err(DomainError::not_found()),
            Some(placement) if !placement.is_project() => Err(DomainError::invalid(format!(
                "`{project}` is not a project: issues are filed in a scope under a team"
            ))),
            Some(_) => Ok(()),
        }
    }
}

#[use_cases]
impl Issues {
    pub fn new(store: Arc<IssueStore>, scopes: Arc<dyn Scopes>) -> Self {
        Self { store, scopes }
    }

    /// File a new issue in `project`, which must exist.
    pub async fn file(
        &self,
        project: ScopeId,
        title: Title,
        cx: &Context,
    ) -> DomainResult<Loaded<Issue>> {
        let issue = Issue::file(project.clone(), title);
        let id = issue.id().to_string();
        self.authorize_project(WRITE, ISSUE_KIND, &id, &project, cx)
            .await?;
        self.store.insert(issue).await
    }

    /// The issues of `project`, filtered, sorted and paged as `criteria` says.
    ///
    /// One question for the whole listing, about the project's [`ISSUES_KIND`]: every
    /// issue in it sits where the project does, so no item needs a question of its own.
    pub async fn list(
        &self,
        project: ScopeId,
        criteria: Criteria,
        cx: &Context,
    ) -> DomainResult<Vec<Issue>> {
        self.authorize_project(LIST, ISSUES_KIND, project.as_str(), &project, cx)
            .await?;
        // Exact, as every project id is lower-case (`lower_case`).
        let criteria = criteria.with_filter(Filter::new("project", Check::Eq, project.as_str())?);
        let mut found = self.store.list(&criteria).await?;
        // Belt and braces: an issue stored by other means keeps to its own project.
        found.retain(|issue| issue.project() == &project);
        Ok(found)
    }

    pub async fn fetch(&self, id: IssueId, cx: &Context) -> DomainResult<Loaded<Issue>> {
        let issue = self.store.load(&id).await?;
        self.authorize(READ, ISSUE_KIND, &id.to_string(), issue.project(), cx)
            .await?;
        Ok(issue)
    }

    /// Retitle, open or close an issue; with `expected` (an `If-Match`), only the issue
    /// at that version.
    pub async fn edit(
        &self,
        id: IssueId,
        cmd: EditIssue,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<Loaded<Issue>> {
        let issue = self.store.load(&id).await?;
        self.authorize(WRITE, ISSUE_KIND, &id.to_string(), issue.project(), cx)
            .await?;
        let changed = self
            .store
            .change(&id, |issue| {
                issue.edit(cmd.title, cmd.status);
                Ok(())
            })
            .expecting(expected)
            .await?;
        Ok(changed.aggregate)
    }

    pub async fn delete(
        &self,
        id: IssueId,
        expected: Option<Version>,
        cx: &Context,
    ) -> DomainResult<()> {
        let issue = self.store.load(&id).await?;
        self.authorize(DELETE, ISSUE_KIND, &id.to_string(), issue.project(), cx)
            .await?;
        self.store.remove(&id, expected).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use jenny::domain::Membership;
    use jenny::memory::Memory;
    use jenny::port::StoreScopes;

    use super::*;

    fn sid(id: &str) -> ScopeId {
        ScopeId::new(id).unwrap()
    }

    async fn tree() -> Issues {
        let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
        for scope in [
            Scope::new(sid("acme")),
            Scope::new(sid("partners")),
            Scope::new(sid("acme.platform")).with_parent(sid("acme")),
            Scope::new(sid("acme.platform.api")).with_parent(sid("acme.platform")),
            // Associated with a second tree: two teams, two tenants.
            Scope::new(sid("acme.shared"))
                .with_parent(sid("acme.platform"))
                .with_parent(sid("partners")),
        ] {
            Store::<Scope>::insert(&scopes, scope).await.unwrap();
        }
        Issues::new(Arc::new(Memory::<Issue>::new()), Arc::new(scopes))
    }

    /// The tree, and an issue already in `acme.platform.api`, stored behind Cedar's back.
    async fn tree_with_an_issue() -> (Issues, IssueId) {
        let issues = tree().await;
        let issue = Issue::file(sid("acme.platform.api"), Title::new("Stored").unwrap());
        let id = issue.id();
        issues.store.insert(issue).await.unwrap();
        (issues, id)
    }

    #[tokio::test]
    async fn a_project_is_placed_under_its_teams_and_tenants() {
        let issues = tree().await;
        let placement = issues.placement(&sid("acme.platform.api")).await.unwrap();
        assert_eq!(
            placement,
            Some(Placement {
                teams: [sid("acme.platform")].into(),
                tenants: [sid("acme")].into(),
            })
        );
        let shared = issues
            .placement(&sid("acme.shared"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shared.teams, [sid("acme.platform"), sid("partners")].into());
        assert_eq!(shared.tenants, [sid("acme"), sid("partners")].into());
        let tenant = issues.placement(&sid("acme")).await.unwrap().unwrap();
        assert_eq!(tenant.tenants, [sid("acme")].into());
        assert!(tenant.teams.is_empty());
        assert_eq!(issues.placement(&sid("nowhere")).await.unwrap(), None);

        // Only a scope under a team is a project.
        assert!(placement.unwrap().is_project());
        // One of its parents is a tenant: it is a team there, so it holds no issues.
        assert!(!shared.is_project());
        assert!(!tenant.is_project());
        let team = issues
            .placement(&sid("acme.platform"))
            .await
            .unwrap()
            .unwrap();
        assert!(!team.is_project());
    }

    #[test]
    fn a_project_id_is_lower_case() {
        assert!(lower_case(&sid("acme.platform.api")).is_ok());
        assert!(lower_case(&sid("ACME.platform.api")).is_err());
    }

    #[test]
    fn the_resource_is_inside_its_project_with_the_scopes_above_as_entities() {
        let placement = Placement {
            teams: [sid("acme.platform")].into(),
            tenants: [sid("acme")].into(),
        };
        let resource = resource(ISSUE_KIND, "i-1", &sid("acme.platform.api"), &placement);
        assert_eq!(
            resource.parents(),
            [Resource::new("Scope", "acme.platform.api")]
        );
        assert_eq!(
            resource.attributes()["tenants"],
            json!([{ "__entity": { "type": "Scope", "id": "acme" } }])
        );
    }

    /// Each use case asks before it reads or writes anything else: without a caller it is
    /// unauthenticated, and with a caller but no authorizer it fails rather than allow.
    #[tokio::test]
    async fn every_use_case_asks_cedar_and_fails_closed_without_it() {
        let (issues, id) = tree_with_an_issue().await;
        let anonymous = Context::new();
        let unasked = Context::new().with_principal(jenny::Principal::builder("eve").build());
        for (cx, fails) in [
            (
                &anonymous,
                (|e: &DomainError| matches!(e, DomainError::Unauthenticated { .. }))
                    as fn(&DomainError) -> bool,
            ),
            (&unasked, |e: &DomainError| {
                matches!(e, DomainError::Internal { .. })
            }),
        ] {
            let project = sid("acme.platform.api");
            let edit = EditIssue {
                title: Title::new("x").unwrap(),
                status: Status::Closed,
            };
            let outcomes = [
                issues
                    .file(project.clone(), Title::new("x").unwrap(), cx)
                    .await
                    .err(),
                issues.list(project, Criteria::new(), cx).await.err(),
                issues.fetch(id, cx).await.err(),
                issues.edit(id, edit, None, cx).await.err(),
                issues.delete(id, None, cx).await.err(),
            ];
            for outcome in outcomes {
                assert!(outcome.as_ref().is_some_and(fails), "{outcome:?}");
            }
        }
        // Nothing was written, nothing removed.
        assert_eq!(
            issues.store.load(&id).await.unwrap().version(),
            Version::FIRST
        );
    }
}
