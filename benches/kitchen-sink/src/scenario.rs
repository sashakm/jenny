//! The scenarios, as data: a store, security off or on, and a workload.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// A backend the harness needs running, started once by `just bench`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Backend {
    Postgres,
    Nats,
}

impl Backend {
    /// The name `jenny-bench backends` prints, and `just bench` reads.
    pub fn name(self) -> &'static str {
        match self {
            Backend::Postgres => "postgres",
            Backend::Nats => "nats",
        }
    }

    /// The variable `just bench` passes the backend's URL in.
    pub fn url_variable(self) -> &'static str {
        match self {
            Backend::Postgres => "JENNY_BENCH_POSTGRES_URL",
            Backend::Nats => "JENNY_BENCH_NATS_URL",
        }
    }

    /// The variable `just bench` passes the backend's image in, for the report.
    pub fn image_variable(self) -> &'static str {
        match self {
            Backend::Postgres => "JENNY_BENCH_POSTGRES_IMAGE",
            Backend::Nats => "JENNY_BENCH_NATS_IMAGE",
        }
    }
}

/// Where the notes live, and what the example needs for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Store {
    /// The first part of a scenario's name, and the report's table.
    pub name: &'static str,
    /// Cargo features of the example, beside `server`.
    pub features: &'static [&'static str],
    /// `JENNY__…` settings of the service, beside the backend's URL.
    pub env: &'static [(&'static str, &'static str)],
    pub backend: Option<Backend>,
}

/// Every store the matrix covers, in report order.
pub const STORES: [Store; 4] = [
    Store {
        name: "memory",
        features: &[],
        env: &[],
        backend: None,
    },
    Store {
        name: "postgres",
        features: &["persistence"],
        env: &[],
        backend: Some(Backend::Postgres),
    },
    Store {
        name: "postgres-outbox",
        features: &["persistence", "messaging"],
        env: &[("JENNY__PERSISTENCE__POSTGRES__OUTBOX", "true")],
        backend: Some(Backend::Postgres),
    },
    Store {
        name: "nats",
        features: &["messaging"],
        env: &[],
        backend: Some(Backend::Nats),
    },
];

/// What the clients do, each on its own connection, in a closed loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Workload {
    /// `POST /api/notes`.
    Create,
    /// `GET /api/notes/{id}`, a random seeded note.
    Get,
    /// `GET /api/notes`, the default page.
    List,
    /// A JSON Patch with `if-match` on the note's current ETag, each client on notes of
    /// its own.
    Update,
    /// 80% get, 10% list, 10% create.
    Mixed,
}

impl Workload {
    pub const ALL: [Workload; 5] = [
        Workload::Create,
        Workload::Get,
        Workload::List,
        Workload::Update,
        Workload::Mixed,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Workload::Create => "create",
            Workload::Get => "get",
            Workload::List => "list",
            Workload::Update => "update",
            Workload::Mixed => "mixed",
        }
    }
}

impl fmt::Display for Workload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One run of the service: `<store>-<open|secured>-<workload>`.
#[derive(Debug)]
pub struct Scenario {
    pub name: String,
    pub store: &'static Store,
    pub secured: bool,
    pub workload: Workload,
}

impl Scenario {
    fn new(store: &'static Store, secured: bool, workload: Workload) -> Self {
        let security = if secured { "secured" } else { "open" };
        Self {
            name: format!("{}-{security}-{workload}", store.name),
            store,
            secured,
            workload,
        }
    }

    /// `open` or `secured`.
    pub fn security(&self) -> &'static str {
        if self.secured { "secured" } else { "open" }
    }

    /// The example's feature set, as `--features` takes it.
    pub fn features(&self) -> String {
        let mut features = vec!["server"];
        features.extend(self.store.features);
        if self.secured {
            features.push("security");
        }
        features.join(",")
    }

    /// The configuration file, relative to `benches/kitchen-sink/config/`.
    pub fn config_file(&self) -> &'static str {
        if self.secured {
            "secured.yaml"
        } else {
            "open.yaml"
        }
    }
}

/// Every scenario, stores in report order, then security, then workload.
pub fn matrix() -> Vec<Scenario> {
    let mut scenarios = Vec::new();
    for store in &STORES {
        for secured in [false, true] {
            for workload in Workload::ALL {
                scenarios.push(Scenario::new(store, secured, workload));
            }
        }
    }
    scenarios
}

/// The scenarios whose name contains any of the filters; all of them without one.
pub fn select(scenarios: Vec<Scenario>, filters: &[String]) -> Vec<Scenario> {
    if filters.is_empty() {
        return scenarios;
    }
    scenarios
        .into_iter()
        .filter(|scenario| filters.iter().any(|f| scenario.name.contains(f.as_str())))
        .collect()
}

/// The backends a set of scenarios needs.
pub fn backends(scenarios: &[Scenario]) -> BTreeSet<Backend> {
    scenarios.iter().filter_map(|s| s.store.backend).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(scenarios: &[Scenario]) -> Vec<&str> {
        scenarios.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn the_matrix_is_every_store_security_and_workload_once() {
        let all = matrix();
        assert_eq!(all.len(), 4 * 2 * 5);
        let unique: BTreeSet<_> = names(&all).into_iter().collect();
        assert_eq!(unique.len(), all.len());
        assert_eq!(all[0].name, "memory-open-create");
        assert_eq!(all.last().unwrap().name, "nats-secured-mixed");
    }

    #[test]
    fn features_follow_the_store_and_security() {
        let all = matrix();
        let find = |name: &str| all.iter().find(|s| s.name == name).unwrap();
        assert_eq!(find("memory-open-get").features(), "server");
        assert_eq!(
            find("postgres-outbox-secured-list").features(),
            "server,persistence,messaging,security"
        );
        assert_eq!(find("nats-secured-get").config_file(), "secured.yaml");
        assert_eq!(find("nats-open-get").config_file(), "open.yaml");
    }

    #[test]
    fn a_filter_selects_by_substring_and_none_selects_all() {
        assert_eq!(select(matrix(), &[]).len(), 40);
        let open_postgres = select(matrix(), &["postgres-open".to_string()]);
        assert_eq!(
            names(&open_postgres),
            [
                "postgres-open-create",
                "postgres-open-get",
                "postgres-open-list",
                "postgres-open-update",
                "postgres-open-mixed"
            ]
        );
        let either = select(
            matrix(),
            &["memory-open-get".into(), "nats-secured-get".into()],
        );
        assert_eq!(names(&either), ["memory-open-get", "nats-secured-get"]);
        assert!(select(matrix(), &["nothing".into()]).is_empty());
    }

    #[test]
    fn backends_are_only_those_the_selection_needs() {
        assert!(backends(&select(matrix(), &["memory".into()])).is_empty());
        assert_eq!(
            backends(&select(matrix(), &["outbox".into()])),
            BTreeSet::from([Backend::Postgres])
        );
        assert_eq!(
            backends(&matrix()),
            BTreeSet::from([Backend::Postgres, Backend::Nats])
        );
    }
}
