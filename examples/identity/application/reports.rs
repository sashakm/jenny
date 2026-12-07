//! The report use cases. Each asks Cedar first, through [`Context::authorize`], about
//! the report (or, for a listing, the department's [`REPORTS_KIND`]) with its
//! `department` as an attribute. The policies compare it with the caller's trusted
//! `department`, which came from the identity provider's token, never from anything
//! the caller typed (`policies/reports.cedar`).
//!
//! Filing also reads the caller's claimed `display_name` to sign the report with: a
//! claimed value is fine for a label a person reads, and a policy requires one to be
//! set, which is all a value anyone can claim is good for.

use std::sync::Arc;

use jenny::{
    AccessRequest, Context, Criteria, DomainResult, Loaded, Resource, StoreExt, use_cases,
};

use jenny::domain::{Check, Filter};

use crate::domain::model::{Author, Department, Report, ReportId, Title};
use crate::domain::port::ReportStore;

/// The Cedar type of a report.
pub const REPORT_KIND: &str = "Report";
/// The Cedar type of a department's reports as a whole, which listing asks about.
pub const REPORTS_KIND: &str = "Reports";

/// Reading a report.
pub const READ: &str = "read-report";
/// Listing a department's reports.
pub const LIST: &str = "list-reports";
/// Filing a report.
pub const FILE: &str = "file-report";

/// The request's resource: a report (or a department's reports) with its department.
pub fn resource(kind: &str, id: &str, department: &Department) -> Resource {
    Resource::new(kind, id).with_attribute("department", department.as_str())
}

/// Everything the service does with reports.
#[derive(Clone)]
pub struct Reports {
    store: Arc<ReportStore>,
}

#[use_cases]
impl Reports {
    pub fn new(store: Arc<ReportStore>) -> Self {
        Self { store }
    }

    /// File a report in `department`, signed with the caller's display name.
    pub async fn file(
        &self,
        department: Department,
        title: Title,
        cx: &Context,
    ) -> DomainResult<Loaded<Report>> {
        let principal = cx.require_principal()?;
        // Cedar refuses a caller without one (`policies/reports.cedar`), so this is a
        // fallback only for a policy set that does not.
        let name = principal
            .claimed()
            .get("display_name")
            .and_then(|name| name.as_str())
            .unwrap_or(principal.id())
            .to_string();
        let author = Author {
            id: principal.id().to_string(),
            name,
        };
        let report = Report::file(department, title, author);
        let asked = resource(REPORT_KIND, &report.id().to_string(), report.department());
        cx.authorize(&AccessRequest::new(FILE, asked)).await?;
        self.store.insert(report).await
    }

    /// The reports of `department`, filtered, sorted and paged as `criteria` says. One
    /// question for the whole listing: every report in it is in that department.
    pub async fn list(
        &self,
        department: Department,
        criteria: Criteria,
        cx: &Context,
    ) -> DomainResult<Vec<Report>> {
        let asked = resource(REPORTS_KIND, department.as_str(), &department);
        cx.authorize(&AccessRequest::new(LIST, asked)).await?;
        let criteria =
            criteria.with_filter(Filter::new("department", Check::Eq, department.as_str())?);
        let mut found = self.store.list(&criteria).await?;
        // Belt and braces: the filter above already did this.
        found.retain(|report| report.department() == &department);
        Ok(found)
    }

    /// One report, asked about with the department it is stored in, never one the
    /// request names. Loaded first, so an unknown id is 404 and another department's
    /// 403: ids are random UUIDs, so that tells a caller nothing worth hiding.
    pub async fn fetch(&self, id: ReportId, cx: &Context) -> DomainResult<Loaded<Report>> {
        let report = self.store.load(&id).await?;
        let asked = resource(REPORT_KIND, &id.to_string(), report.department());
        cx.authorize(&AccessRequest::new(READ, asked)).await?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use jenny::memory::Memory;
    use jenny::{DomainError, Principal, Store};

    use super::*;

    /// Without a caller each use case is unauthenticated, and with a caller but no
    /// authorizer it fails rather than allow.
    #[tokio::test]
    async fn every_use_case_asks_cedar_and_fails_closed_without_it() {
        let store = Arc::new(Memory::<Report>::new());
        let stored = Report::file(
            Department::new("finance").unwrap(),
            Title::new("Stored").unwrap(),
            Author {
                id: "a".into(),
                name: "A".into(),
            },
        );
        let id = stored.id();
        store.insert(stored).await.unwrap();
        let reports = Reports::new(store.clone());
        let anonymous = Context::new();
        let unasked = Context::new().with_principal(Principal::builder("eve").build());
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
            let finance = Department::new("finance").unwrap();
            let outcomes = [
                reports
                    .file(finance.clone(), Title::new("x").unwrap(), cx)
                    .await
                    .err(),
                reports.list(finance, Criteria::new(), cx).await.err(),
                reports.fetch(id, cx).await.err(),
            ];
            for outcome in outcomes {
                assert!(outcome.as_ref().is_some_and(fails), "{outcome:?}");
            }
        }
        assert_eq!(
            Store::<Report>::list(store.as_ref(), &Criteria::new())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn the_resource_carries_its_department() {
        let finance = Department::new("finance").unwrap();
        let asked = resource(REPORT_KIND, "r-1", &finance);
        assert_eq!(asked.attributes()["department"], "finance");
    }
}
