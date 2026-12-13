//! The scenarios, as data: a store, security off or on, a workload, and the protocol it
//! runs over; and the streams scenarios: a stream source, a subscriber kind and how many
//! subscribers.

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
    /// The protocols each workload runs over. With more than REST, the binary is built
    /// with `grpc`, both run against it, and the protocol is part of the name.
    pub protocols: &'static [Protocol],
}

/// Every store the matrix covers, in report order.
pub const STORES: [Store; 6] = [
    Store {
        name: "memory",
        features: &[],
        env: &[],
        backend: None,
        protocols: &[Protocol::Rest],
    },
    Store {
        name: "postgres",
        features: &["persistence"],
        env: &[],
        backend: Some(Backend::Postgres),
        protocols: &[Protocol::Rest],
    },
    Store {
        name: "postgres-outbox",
        features: &["persistence", "messaging"],
        env: &[("JENNY__PERSISTENCE__POSTGRES__OUTBOX", "true")],
        backend: Some(Backend::Postgres),
        protocols: &[Protocol::Rest],
    },
    Store {
        name: "nats",
        features: &["messaging"],
        env: &[],
        backend: Some(Backend::Nats),
        protocols: &[Protocol::Rest],
    },
    Store {
        name: "memory-grpc",
        features: &["grpc"],
        env: &[],
        backend: None,
        protocols: &[Protocol::Rest, Protocol::Grpc],
    },
    Store {
        name: "postgres-grpc",
        features: &["persistence", "grpc"],
        env: &[],
        backend: Some(Backend::Postgres),
        protocols: &[Protocol::Rest, Protocol::Grpc],
    },
];

/// What the clients speak: REST (JSON over HTTP/1.1) or gRPC (`notes.v1.Notes` over
/// h2c, on the same port).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Rest,
    Grpc,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Rest => "rest",
            Protocol::Grpc => "grpc",
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How a REST `update` writes: bench 1/4's JSON Patch of the body, or, beside a gRPC
/// twin, a `PUT` of the whole note, which is what gRPC's `Update` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestUpdate {
    Patch,
    Put,
}

/// What the clients do, each on its own connection, in a closed loop. Over gRPC the same
/// operations are `Create`, `Get`, `List` (the default page) and `Update` (with
/// `expected_version`, the note's whole contents rather than a patch).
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
    /// Subscribers on an event stream and writers whose writes it carries: the streams
    /// scenarios, whose shape is in [`Scenario::streams`]. Never in [`Workload::ALL`].
    Fanout,
    /// Every client replaces one note (`PUT`) without `if-match`: the contention
    /// scenarios, as many clients as [`Scenario::contenders`] says. Never in
    /// [`Workload::ALL`].
    Contend,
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
            Workload::Fanout => "fanout",
            Workload::Contend => "contend",
        }
    }
}

impl fmt::Display for Workload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Where a streams scenario's service gets the events its streams carry
/// (`server.streams.source`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The in-process bus, the notes in memory.
    Bus,
    /// `{ nats: { stream } }`: what the gateway forwards to a JetStream stream, through a
    /// NATS that requires authentication; the notes in its key-value store.
    Nats,
}

/// What a subscriber opens, and what the writers write for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subscriber {
    /// `GET /api/notes/events?scope=notes` as Server-Sent Events; the writers create
    /// notes, each a `note.created` there.
    Sse,
    /// `GET /api/notes/{id}/events` as Server-Sent Events on one note; the writers rename
    /// that note (`PUT`), each a `note.updated` there: the same events and filter as
    /// [`Subscriber::Ws`], so the two compare the transports alone.
    SseNote,
    /// `GET /api/notes/{id}/socket` as a WebSocket on one note; the writers rename that
    /// note (`PUT`), each a `note.updated` there.
    Ws,
}

impl Subscriber {
    pub fn name(self) -> &'static str {
        match self {
            Subscriber::Sse => "sse",
            Subscriber::SseNote => "sse-note",
            Subscriber::Ws => "ws",
        }
    }

    /// Whether the subscribers follow one note, which the writers rename, rather than
    /// the notes' scope, where they create notes.
    pub fn follows_note(self) -> bool {
        matches!(self, Subscriber::SseNote | Subscriber::Ws)
    }
}

/// The subscribers each streams scenario runs with, unless `--subscribers` says otherwise.
pub const DEFAULT_SUBSCRIBERS: [usize; 3] = [1, 100, 1000];

/// A streams scenario's shape: `subscribers` streams of `kind` on a service whose
/// streams follow `source`, opened before the writers start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Streams {
    pub source: Source,
    pub kind: Subscriber,
    pub subscribers: usize,
}

/// The streams scenarios' stores: one per source, the binary built with `streams` and
/// `websocket` (and always secured: opening a stream asks Cedar's `subscribe`).
pub const STREAM_STORES: [(Source, Store); 2] = [
    (
        Source::Bus,
        Store {
            name: "streams-bus",
            features: &["streams", "websocket"],
            env: &[],
            backend: None,
            protocols: &[Protocol::Rest],
        },
    ),
    (
        Source::Nats,
        Store {
            name: "streams-nats",
            features: &["streams", "websocket"],
            env: &[],
            backend: Some(Backend::Nats),
            protocols: &[Protocol::Rest],
        },
    ),
];

/// The writer counts each contention scenario runs with, unless `--contenders` says
/// otherwise.
pub const DEFAULT_CONTENDERS: [usize; 4] = [1, 2, 4, 8];

/// The stores the contention scenarios run on: one per way a save is versioned.
pub const CONTENDED_STORES: [&str; 4] = ["memory", "postgres", "postgres-outbox", "nats"];

/// One run of the service: `<store>-<open|secured>-<workload>`, or
/// `<store>-<open|secured>-<rest|grpc>-<workload>` on a store with both protocols.
#[derive(Debug)]
pub struct Scenario {
    pub name: String,
    pub store: &'static Store,
    pub secured: bool,
    pub workload: Workload,
    pub protocol: Protocol,
    /// The shape of a streams scenario (`Workload::Fanout`); `None` for the others.
    pub streams: Option<Streams>,
    /// The writers of a contention scenario (`Workload::Contend`), which replace
    /// `--concurrency`; `None` for the others.
    pub contenders: Option<usize>,
}

impl Scenario {
    fn new(store: &'static Store, secured: bool, workload: Workload, protocol: Protocol) -> Self {
        let security = if secured { "secured" } else { "open" };
        let name = if store.protocols == [Protocol::Rest] {
            format!("{}-{security}-{workload}", store.name)
        } else {
            format!("{}-{security}-{protocol}-{workload}", store.name)
        };
        Self {
            name,
            store,
            secured,
            workload,
            protocol,
            streams: None,
            contenders: None,
        }
    }

    /// `<store>-open-contend-w<writers>`.
    fn contend(store: &'static Store, writers: usize) -> Self {
        Self {
            name: format!("{}-open-contend-w{writers}", store.name),
            contenders: Some(writers),
            ..Self::new(store, false, Workload::Contend, Protocol::Rest)
        }
    }

    /// `streams-<source>-<sse|ws>-s<subscribers>`, always secured.
    fn streams(store: &'static Store, streams: Streams) -> Self {
        Self {
            name: format!(
                "{}-{}-s{}",
                store.name,
                streams.kind.name(),
                streams.subscribers
            ),
            store,
            secured: true,
            workload: Workload::Fanout,
            protocol: Protocol::Rest,
            streams: Some(streams),
            contenders: None,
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

    /// `PUT` on a store whose workloads have gRPC twins, so both sides of `update`
    /// replace the note; a JSON Patch elsewhere.
    pub fn rest_update(&self) -> RestUpdate {
        if self.store.protocols.contains(&Protocol::Grpc) {
            RestUpdate::Put
        } else {
            RestUpdate::Patch
        }
    }

    /// The configuration file, relative to `benches/kitchen-sink/config/`.
    pub fn config_file(&self) -> &'static str {
        if let Some(streams) = self.streams {
            return match streams.source {
                Source::Bus => "streams-bus.yaml",
                Source::Nats => "streams-nats.yaml",
            };
        }
        if self.secured {
            "secured.yaml"
        } else {
            "open.yaml"
        }
    }
}

/// Every scenario with the default subscriber and writer counts.
#[cfg(test)]
pub fn matrix() -> Vec<Scenario> {
    matrix_with(&DEFAULT_SUBSCRIBERS, &DEFAULT_CONTENDERS)
}

/// Counts in any order, repeated or not, fewest first and once each: the names must be
/// unique.
fn ascending(counts: &[usize]) -> Vec<usize> {
    let mut counts = counts.to_vec();
    counts.sort_unstable();
    counts.dedup();
    counts
}

/// Every scenario, stores in report order, then security, then workload, then protocol,
/// so a REST run and its gRPC twin follow each other; then the contention scenarios, by
/// store and each of `contenders`, fewest first; then the streams scenarios, by source,
/// subscriber kind and each of `subscribers`, fewest first.
pub fn matrix_with(subscribers: &[usize], contenders: &[usize]) -> Vec<Scenario> {
    let mut scenarios = Vec::new();
    for store in &STORES {
        for secured in [false, true] {
            for workload in Workload::ALL {
                for protocol in store.protocols {
                    scenarios.push(Scenario::new(store, secured, workload, *protocol));
                }
            }
        }
    }
    for store in STORES.iter().filter(|s| CONTENDED_STORES.contains(&s.name)) {
        for writers in ascending(contenders) {
            scenarios.push(Scenario::contend(store, writers));
        }
    }
    // Fewest subscribers first: the report compares every row with its kind's first.
    let counts = ascending(subscribers);
    for (source, store) in &STREAM_STORES {
        for kind in [Subscriber::Sse, Subscriber::SseNote, Subscriber::Ws] {
            for &count in &counts {
                let streams = Streams {
                    source: *source,
                    kind,
                    subscribers: count,
                };
                scenarios.push(Scenario::streams(store, streams));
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
        // Four REST-only stores, and two with both protocols; then the contention
        // scenarios, four stores by four writer counts; then the streams scenarios, two
        // sources by three subscriber kinds by three subscriber counts.
        assert_eq!(all.len(), 4 * 2 * 5 + 2 * 2 * 5 * 2 + 4 * 4 + 2 * 3 * 3);
        let unique: BTreeSet<_> = names(&all).into_iter().collect();
        assert_eq!(unique.len(), all.len());
        assert_eq!(all[0].name, "memory-open-create");
        assert_eq!(all[39].name, "nats-secured-mixed");
        assert_eq!(all[79].name, "postgres-grpc-secured-grpc-mixed");
        assert_eq!(all.last().unwrap().name, "streams-nats-ws-s1000");
    }

    #[test]
    fn a_grpc_store_runs_each_workload_over_rest_then_grpc() {
        let twins = select(matrix(), &["memory-grpc-open".into()]);
        assert_eq!(
            names(&twins)[..4],
            [
                "memory-grpc-open-rest-create",
                "memory-grpc-open-grpc-create",
                "memory-grpc-open-rest-get",
                "memory-grpc-open-grpc-get",
            ]
        );
        assert_eq!(twins.len(), 10);
        // Both twins run against the same binary.
        assert!(twins.iter().all(|s| s.features() == "server,grpc"));
        assert_eq!(twins[1].protocol, Protocol::Grpc);
        // The REST twin of `update` replaces the note as gRPC does; bench 1/4's patches.
        assert!(twins.iter().all(|s| s.rest_update() == RestUpdate::Put));
        assert!(
            select(matrix(), &["memory-open-update".into()])
                .iter()
                .all(|s| s.rest_update() == RestUpdate::Patch)
        );
        assert_eq!(twins[0].protocol, Protocol::Rest);
        assert!(
            matrix()
                .iter()
                .filter(|s| !s.store.name.ends_with("-grpc"))
                .all(|s| s.protocol == Protocol::Rest)
        );
    }

    #[test]
    fn grpc_selects_the_grpc_stores_rest_and_grpc_and_nothing_else() {
        let grpc = select(matrix(), &["grpc".into()]);
        assert_eq!(grpc.len(), 40);
        assert!(grpc.iter().all(|s| s.store.protocols.len() == 2));
        assert_eq!(
            grpc.iter().filter(|s| s.protocol == Protocol::Grpc).count(),
            20
        );
        // A workload's gRPC runs alone: `grpc-get` is not in a REST twin's name.
        assert_eq!(
            names(&select(matrix(), &["grpc-get".into()])),
            [
                "memory-grpc-open-grpc-get",
                "memory-grpc-secured-grpc-get",
                "postgres-grpc-open-grpc-get",
                "postgres-grpc-secured-grpc-get"
            ]
        );
        assert_eq!(
            find_features("postgres-grpc-secured-rest-update"),
            "server,persistence,grpc,security"
        );
    }

    fn find_features(name: &str) -> String {
        matrix()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .features()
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
        assert_eq!(select(matrix(), &[]).len(), 114);
        let open_postgres = select(matrix(), &["postgres-open-".to_string()]);
        assert_eq!(
            names(&open_postgres),
            [
                "postgres-open-create",
                "postgres-open-get",
                "postgres-open-list",
                "postgres-open-update",
                "postgres-open-mixed",
                "postgres-open-contend-w1",
                "postgres-open-contend-w2",
                "postgres-open-contend-w4",
                "postgres-open-contend-w8",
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
    fn contention_scenarios_are_each_contended_store_and_writer_count() {
        let contend = select(matrix_with(&[1], &[4, 1, 4]), &["-contend-".into()]);
        assert_eq!(
            names(&contend),
            [
                "memory-open-contend-w1",
                "memory-open-contend-w4",
                "postgres-open-contend-w1",
                "postgres-open-contend-w4",
                "postgres-outbox-open-contend-w1",
                "postgres-outbox-open-contend-w4",
                "nats-open-contend-w1",
                "nats-open-contend-w4",
            ]
        );
        // Open, over REST (the only protocol `Workload::Contend` speaks), each on its
        // store's own binary and configuration.
        assert!(contend.iter().all(|s| !s.secured
            && s.protocol == Protocol::Rest
            && s.store.protocols == [Protocol::Rest]
            && s.workload == Workload::Contend
            && s.streams.is_none()
            && s.config_file() == "open.yaml"));
        assert_eq!(contend[1].contenders, Some(4));
        assert_eq!(contend[5].features(), "server,persistence,messaging");
        assert_eq!(
            backends(&contend),
            BTreeSet::from([Backend::Postgres, Backend::Nats])
        );
        // No other scenario has contenders, and none of them is in `Workload::ALL`.
        assert!(
            matrix()
                .iter()
                .filter(|s| s.workload != Workload::Contend)
                .all(|s| s.contenders.is_none())
        );
        assert!(!Workload::ALL.contains(&Workload::Contend));
    }

    #[test]
    fn streams_scenarios_are_each_source_kind_and_subscriber_count() {
        let streams = select(
            matrix_with(&[1, 10], &DEFAULT_CONTENDERS),
            &["streams".into()],
        );
        assert_eq!(
            names(&streams),
            [
                "streams-bus-sse-s1",
                "streams-bus-sse-s10",
                "streams-bus-sse-note-s1",
                "streams-bus-sse-note-s10",
                "streams-bus-ws-s1",
                "streams-bus-ws-s10",
                "streams-nats-sse-s1",
                "streams-nats-sse-s10",
                "streams-nats-sse-note-s1",
                "streams-nats-sse-note-s10",
                "streams-nats-ws-s1",
                "streams-nats-ws-s10",
            ]
        );
        // One binary for all of them, secured: opening a stream asks Cedar's `subscribe`.
        assert!(
            streams
                .iter()
                .all(|s| s.secured && s.workload == Workload::Fanout)
        );
        assert!(
            streams
                .iter()
                .all(|s| s.features() == "server,streams,websocket,security")
        );
        let shape = streams[5].streams.unwrap();
        assert_eq!(
            shape,
            Streams {
                source: Source::Bus,
                kind: Subscriber::Ws,
                subscribers: 10
            }
        );
        // Counts in any order, repeated or not, run fewest first and once each.
        assert_eq!(
            names(&select(
                matrix_with(&[10, 1, 10], &DEFAULT_CONTENDERS),
                &["streams-bus-sse-s".into()]
            )),
            ["streams-bus-sse-s1", "streams-bus-sse-s10"]
        );
        // `sse-note` subscribes to one note, as `ws` does; `sse` to the notes' scope.
        assert_eq!(streams[2].streams.unwrap().kind, Subscriber::SseNote);
        assert!(Subscriber::SseNote.follows_note() && Subscriber::Ws.follows_note());
        assert!(!Subscriber::Sse.follows_note());
        assert_eq!(streams[0].config_file(), "streams-bus.yaml");
        assert_eq!(streams[6].config_file(), "streams-nats.yaml");
        // Only the NATS source needs a backend; no load scenario is a streams one.
        assert!(backends(&select(matrix(), &["streams-bus".into()])).is_empty());
        assert_eq!(
            backends(&select(matrix(), &["streams-nats".into()])),
            BTreeSet::from([Backend::Nats])
        );
        assert!(
            matrix()
                .iter()
                .filter(|s| !s.name.starts_with("streams-"))
                .all(|s| s.streams.is_none() && s.workload != Workload::Fanout)
        );
    }

    #[test]
    fn backends_are_only_those_the_selection_needs() {
        assert!(backends(&select(matrix(), &["memory".into()])).is_empty());
        assert_eq!(
            backends(&select(matrix(), &["grpc".into()])),
            BTreeSet::from([Backend::Postgres])
        );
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
