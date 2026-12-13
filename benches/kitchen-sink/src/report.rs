//! The report: JSON to compare, Markdown to read.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::scenario::Protocol;
use crate::stats::Summary;
use crate::streams::StreamsSummary;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub meta: Meta,
    pub parameters: Parameters,
    pub scenarios: Vec<ScenarioResult>,
}

/// Where and on what the numbers were taken.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    /// UTC, RFC 3339.
    pub started_at: String,
    pub git_sha: String,
    pub git_dirty: bool,
    pub cpus: usize,
    pub rustc: String,
    pub os: String,
    /// Backend name to the image it ran, as `just bench` started it.
    pub images: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parameters {
    pub concurrency: usize,
    pub duration_seconds: f64,
    pub warmup_seconds: f64,
    pub seed_size: usize,
    /// Writers of the streams scenarios; reports written before them have none.
    #[serde(default)]
    pub writers: usize,
    /// Subscriber counts of the streams scenarios.
    #[serde(default)]
    pub subscribers: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub name: String,
    pub store: String,
    pub security: String,
    pub workload: String,
    /// `rest` or `grpc`; reports written before gRPC scenarios existed are all REST.
    #[serde(default)]
    pub protocol: Protocol,
    pub features: String,
    /// An objects scenario's attachment size, in bytes; absent for the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_bytes: Option<u64>,
    /// The numbers, unless the scenario failed before or while measuring: the requests,
    /// or a streams scenario's writes.
    pub summary: Option<Summary>,
    /// A streams scenario's deliveries; absent for the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streams: Option<StreamsSummary>,
    /// Why the scenario has no numbers.
    pub failure: Option<String>,
}

fn errors(summary: &Summary) -> String {
    if summary.errors.is_empty() {
        return "0".to_string();
    }
    summary
        .errors
        .iter()
        .map(|(kind, count)| format!("{count}× {kind}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn seconds(value: f64) -> String {
    format!("{value}s")
}

/// The Markdown report: the stamp, then one table per store, a row per scenario.
pub fn render_markdown(report: &Report) -> String {
    let meta = &report.meta;
    let parameters = &report.parameters;
    let mut out = String::from("# jenny-bench: the kitchen sink over the wire\n\n");
    let dirty = if meta.git_dirty { " (dirty)" } else { "" };
    let _ = writeln!(out, "- started: {}", meta.started_at);
    let _ = writeln!(out, "- commit: {}{dirty}", meta.git_sha);
    let _ = writeln!(out, "- host: {} CPUs, {}", meta.cpus, meta.os);
    let _ = writeln!(out, "- toolchain: {}", meta.rustc);
    if !meta.images.is_empty() {
        let images: Vec<_> = meta
            .images
            .iter()
            .map(|(backend, image)| format!("{backend} `{image}`"))
            .collect();
        let _ = writeln!(out, "- backends: {}", images.join(", "));
    }
    let _ = write!(
        out,
        "- parameters: concurrency {}, duration {}, warm-up {}, seed {} notes",
        parameters.concurrency,
        seconds(parameters.duration_seconds),
        seconds(parameters.warmup_seconds),
        parameters.seed_size
    );
    if report.scenarios.iter().any(|s| s.workload == "fanout") {
        let counts: Vec<_> = parameters
            .subscribers
            .iter()
            .map(usize::to_string)
            .collect();
        let _ = write!(
            out,
            "; streams: {} writers, subscribers {}",
            parameters.writers,
            counts.join(", ")
        );
    }
    out.push('\n');
    out.push_str(
        "\nLatencies in µs; req/s counts 2xx answers and gRPC `OK`s only. Numbers compare commits on one machine, not machines.\n",
    );

    let mut stores: Vec<&str> = Vec::new();
    for scenario in &report.scenarios {
        if !stores.contains(&scenario.store.as_str()) {
            stores.push(&scenario.store);
        }
    }
    for store in stores {
        if report
            .scenarios
            .iter()
            .any(|s| s.store == store && s.workload == "fanout")
        {
            render_streams(&mut out, report, store);
            continue;
        }
        if report
            .scenarios
            .iter()
            .any(|s| s.store == store && s.payload_bytes.is_some())
        {
            render_objects(&mut out, report, store);
            continue;
        }
        let _ = write!(
            out,
            "\n## {store}\n\n\
             | scenario | requests | req/s | p50 | p90 | p99 | p99.9 | max | errors |\n\
             |---|---:|---:|---:|---:|---:|---:|---:|---|\n"
        );
        for scenario in report.scenarios.iter().filter(|s| s.store == store) {
            match &scenario.summary {
                Some(s) => {
                    let l = &s.latency_us;
                    let _ = writeln!(
                        out,
                        "| {} | {} | {:.1} | {} | {} | {} | {} | {} | {} |",
                        scenario.name,
                        s.requests,
                        s.requests_per_second,
                        l.p50,
                        l.p90,
                        l.p99,
                        l.p99_9,
                        l.max,
                        errors(s)
                    );
                }
                None => {
                    let reason = scenario
                        .failure
                        .as_deref()
                        .unwrap_or("no result")
                        .replace(['\n', '|'], " ");
                    let _ = writeln!(
                        out,
                        "| {} | – | – | – | – | – | – | – | failed: {reason} |",
                        scenario.name
                    );
                }
            }
        }
        render_pairs(&mut out, report, store);
    }
    render_object_backends(&mut out, report);
    out
}

/// Throughput in MiB/s: `per_second` successful transfers of `bytes` each.
pub fn mib_per_second(per_second: f64, bytes: u64) -> f64 {
    per_second * bytes as f64 / (1024.0 * 1024.0)
}

/// An attachment size as the scenarios name it: `1 KiB`, `64 KiB`, `1 MiB`.
fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 && b % (1024 * 1024) == 0 => format!("{} MiB", b / (1024 * 1024)),
        b if b >= 1024 && b % 1024 == 0 => format!("{} KiB", b / 1024),
        b => format!("{b} B"),
    }
}

fn failure(scenario: &ScenarioResult) -> String {
    scenario
        .failure
        .as_deref()
        .unwrap_or("no result")
        .replace(['\n', '|'], " ")
}

/// An objects store's table: the generic one, with each scenario's attachment size and
/// its throughput in MiB/s beside req/s.
fn render_objects(out: &mut String, report: &Report, store: &str) {
    let _ = write!(
        out,
        "\n## {store}\n\n\
         MiB/s is req/s times the attachment's size: uploaded for `attach`, downloaded for `download`.\n\n\
         | scenario | size | requests | req/s | MiB/s | p50 | p90 | p99 | p99.9 | max | errors |\n\
         |---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|\n"
    );
    for scenario in report.scenarios.iter().filter(|s| s.store == store) {
        let bytes = scenario.payload_bytes.unwrap_or(0);
        match &scenario.summary {
            Some(s) => {
                let l = &s.latency_us;
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {:.1} | {:.1} | {} | {} | {} | {} | {} | {} |",
                    scenario.name,
                    size(bytes),
                    s.requests,
                    s.requests_per_second,
                    mib_per_second(s.requests_per_second, bytes),
                    l.p50,
                    l.p90,
                    l.p99,
                    l.p99_9,
                    l.max,
                    errors(s)
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "| {} | {} | – | – | – | – | – | – | – | – | failed: {} |",
                    scenario.name,
                    size(bytes),
                    failure(scenario)
                );
            }
        }
    }
}

/// The objects scenarios side by side: per workload and size, the MiB/s of each blob
/// store, in report order. A store whose run is missing or failed shows `–`.
fn render_object_backends(out: &mut String, report: &Report) {
    let objects: Vec<_> = report
        .scenarios
        .iter()
        .filter(|s| s.payload_bytes.is_some())
        .collect();
    let mut stores: Vec<&str> = Vec::new();
    let mut rows: Vec<(&str, u64)> = Vec::new();
    for scenario in &objects {
        if !stores.contains(&scenario.store.as_str()) {
            stores.push(&scenario.store);
        }
        let row = (
            scenario.workload.as_str(),
            scenario.payload_bytes.unwrap_or(0),
        );
        if !rows.contains(&row) {
            rows.push(row);
        }
    }
    if stores.len() < 2 {
        return;
    }
    let _ = write!(
        out,
        "\n## objects: MiB/s by store\n\n| workload | size | {} |\n|---|---:|{}\n",
        stores.join(" | "),
        "---:|".repeat(stores.len())
    );
    for (workload, bytes) in rows {
        let cells: Vec<String> = stores
            .iter()
            .map(|store| {
                objects
                    .iter()
                    .find(|s| {
                        s.store == *store
                            && s.workload == workload
                            && s.payload_bytes == Some(bytes)
                    })
                    .and_then(|s| s.summary.as_ref())
                    .map_or_else(
                        || "–".to_string(),
                        |s| format!("{:.1}", mib_per_second(s.requests_per_second, bytes)),
                    )
            })
            .collect();
        let _ = writeln!(
            out,
            "| {workload} | {} | {} |",
            size(bytes),
            cells.join(" | ")
        );
    }
}

/// A streams store's table: per scenario the writers' throughput (and its change from the
/// group's first, fewest-subscriber row: what the subscribers cost), the write → delivery
/// latency, the events expected and delivered, and the streams that ended early.
fn render_streams(out: &mut String, report: &Report, store: &str) {
    let _ = write!(
        out,
        "\n## {store}\n\n\
         Writers run a closed loop while every subscriber listens; delivery is write sent → event received, in µs. \
         Δ writes/s is against the same subscriber kind's first row.\n\n\
         | scenario | subscribers | writes/s | Δ writes/s | write p50 | write p99 | delivery p50 | p90 | p99 | max | expected | delivered | lagged | dropped | disconnects | conflicts | write errors |\n\
         |---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|\n"
    );
    let mut baselines: Vec<(String, f64)> = Vec::new();
    for scenario in report.scenarios.iter().filter(|s| s.store == store) {
        let (Some(w), Some(d)) = (&scenario.summary, &scenario.streams) else {
            let reason = scenario
                .failure
                .as_deref()
                .unwrap_or("no result")
                .replace(['\n', '|'], " ");
            let _ = writeln!(
                out,
                "| {} | – | – | – | – | – | – | – | – | – | – | – | – | – | – | – | failed: {reason} |",
                scenario.name
            );
            continue;
        };
        // The subscriber kind: the name without its `-s<count>`.
        let kind = scenario
            .name
            .rsplit_once("-s")
            .map_or(scenario.name.as_str(), |(kind, _)| kind)
            .to_string();
        let change = match baselines.iter().find(|(k, _)| *k == kind) {
            Some((_, base)) => delta(*base, w.requests_per_second),
            None => {
                baselines.push((kind, w.requests_per_second));
                "–".to_string()
            }
        };
        let l = &d.delivery_us;
        let _ = writeln!(
            out,
            "| {} | {} | {:.1} | {change} | {} | {} | {} | {} | {} | {} | {} | {} ({:.1}%) | {} | {} | {} | {} | {} |",
            scenario.name,
            d.subscribers,
            w.requests_per_second,
            w.latency_us.p50,
            w.latency_us.p99,
            l.p50,
            l.p90,
            l.p99,
            l.max,
            d.expected,
            d.delivered,
            d.delivered_percent(),
            d.lagged,
            d.dropped,
            d.disconnects,
            d.conflicts,
            errors(w),
        );
    }
}

/// For a store whose scenarios run over gRPC too, each REST run beside its gRPC twin:
/// req/s, p50 and p99 of both and the change from REST to gRPC, and their errors. A twin
/// that is missing (filtered out) or failed shows `–`.
fn render_pairs(out: &mut String, report: &Report, store: &str) {
    let of_store: Vec<_> = report
        .scenarios
        .iter()
        .filter(|s| s.store == store)
        .collect();
    if !of_store.iter().any(|s| s.protocol == Protocol::Grpc) {
        return;
    }
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for scenario in &of_store {
        let key = (scenario.security.as_str(), scenario.workload.as_str());
        if !pairs.contains(&key) {
            pairs.push(key);
        }
    }
    let _ = write!(
        out,
        "\n### {store}: REST vs gRPC\n\n\
         Δ is gRPC against REST, on the same binary.\n\n\
         | security | workload | req/s REST | req/s gRPC | Δ | p50 REST | p50 gRPC | Δ | p99 REST | p99 gRPC | Δ | errors REST | errors gRPC |\n\
         |---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---|\n"
    );
    for (security, workload) in pairs {
        let side = |protocol: Protocol| {
            of_store
                .iter()
                .find(|s| {
                    s.security == security && s.workload == workload && s.protocol == protocol
                })
                .and_then(|s| s.summary.as_ref())
        };
        let (rest, grpc) = (side(Protocol::Rest), side(Protocol::Grpc));
        let cell = |summary: Option<&Summary>, value: fn(&Summary) -> String| {
            summary.map_or_else(|| "–".to_string(), value)
        };
        let change = |value: fn(&Summary) -> f64| match (rest, grpc) {
            (Some(r), Some(g)) => delta(value(r), value(g)),
            _ => "–".to_string(),
        };
        let _ = writeln!(
            out,
            "| {security} | {workload} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(rest, |s| format!("{:.1}", s.requests_per_second)),
            cell(grpc, |s| format!("{:.1}", s.requests_per_second)),
            change(|s| s.requests_per_second),
            cell(rest, |s| s.latency_us.p50.to_string()),
            cell(grpc, |s| s.latency_us.p50.to_string()),
            change(|s| s.latency_us.p50 as f64),
            cell(rest, |s| s.latency_us.p99.to_string()),
            cell(grpc, |s| s.latency_us.p99.to_string()),
            change(|s| s.latency_us.p99 as f64),
            cell(rest, errors),
            cell(grpc, errors),
        );
    }
}

/// `b` against `a`, in percent, or `–` when `a` is zero.
fn delta(a: f64, b: f64) -> String {
    if a == 0.0 {
        return "–".to_string();
    }
    format!("{:+.1}%", (b - a) / a * 100.0)
}

/// Per scenario in both reports: req/s, p50 and p99 of each, and the change from `a` to
/// `b`. Scenarios in one report only, or without numbers in either, are listed below.
pub fn compare(a: &Report, b: &Report) -> String {
    let find = |report: &'_ Report, name: &str| {
        report
            .scenarios
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.summary.clone())
    };
    let mut out = format!(
        "# jenny-bench: {} → {}\n\n\
         | scenario | req/s a | req/s b | Δ | p50 a | p50 b | Δ | p99 a | p99 b | Δ |\n\
         |---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
        short(&a.meta),
        short(&b.meta)
    );
    let mut only_a = Vec::new();
    let mut failed = Vec::new();
    for scenario in &a.scenarios {
        if !b.scenarios.iter().any(|s| s.name == scenario.name) {
            only_a.push(scenario.name.as_str());
            continue;
        }
        let (Some(x), Some(y)) = (find(a, &scenario.name), find(b, &scenario.name)) else {
            failed.push(scenario.name.as_str());
            continue;
        };
        let (lx, ly) = (&x.latency_us, &y.latency_us);
        let _ = writeln!(
            out,
            "| {} | {:.1} | {:.1} | {} | {} | {} | {} | {} | {} | {} |",
            scenario.name,
            x.requests_per_second,
            y.requests_per_second,
            delta(x.requests_per_second, y.requests_per_second),
            lx.p50,
            ly.p50,
            delta(lx.p50 as f64, ly.p50 as f64),
            lx.p99,
            ly.p99,
            delta(lx.p99 as f64, ly.p99 as f64),
        );
    }
    let deliveries: Vec<_> = a
        .scenarios
        .iter()
        .filter_map(|x| {
            let y = b.scenarios.iter().find(|y| y.name == x.name)?;
            Some((x.name.as_str(), x.streams.as_ref()?, y.streams.as_ref()?))
        })
        .collect();
    if !deliveries.is_empty() {
        out.push_str(
            "\nStreams: req/s and latency above are the writers'; delivery (write → event) here.\n\n\
             | scenario | delivery p50 a | p50 b | Δ | delivery p99 a | p99 b | Δ | delivered a | delivered b |\n\
             |---|---:|---:|---:|---:|---:|---:|---:|---:|\n",
        );
        for (name, x, y) in deliveries {
            let (lx, ly) = (&x.delivery_us, &y.delivery_us);
            let _ = writeln!(
                out,
                "| {name} | {} | {} | {} | {} | {} | {} | {:.1}% | {:.1}% |",
                lx.p50,
                ly.p50,
                delta(lx.p50 as f64, ly.p50 as f64),
                lx.p99,
                ly.p99,
                delta(lx.p99 as f64, ly.p99 as f64),
                x.delivered_percent(),
                y.delivered_percent(),
            );
        }
    }
    let only_b: Vec<_> = b
        .scenarios
        .iter()
        .filter(|s| !a.scenarios.iter().any(|t| t.name == s.name))
        .map(|s| s.name.as_str())
        .collect();
    for (label, names) in [
        ("Only in a", only_a),
        ("Only in b", only_b),
        ("Without numbers in a or b", failed),
    ] {
        if !names.is_empty() {
            let _ = write!(out, "\n{label}: {}\n", names.join(", "));
        }
    }
    out
}

fn short(meta: &Meta) -> String {
    let sha: String = meta.git_sha.chars().take(10).collect();
    let dirty = if meta.git_dirty { "+dirty" } else { "" };
    format!("{sha}{dirty} ({})", meta.started_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::Latency;

    fn summary(rps: f64, p50: u64, p99: u64) -> Summary {
        Summary {
            requests: (rps * 2.0) as u64,
            requests_per_second: rps,
            latency_us: Latency {
                p50,
                p90: p50 * 2,
                p99,
                p99_9: p99 * 2,
                max: p99 * 3,
            },
            errors: BTreeMap::new(),
        }
    }

    fn result(name: &str, store: &str, summary: Option<Summary>) -> ScenarioResult {
        ScenarioResult {
            name: name.to_string(),
            store: store.to_string(),
            security: "open".to_string(),
            workload: "get".to_string(),
            protocol: Protocol::Rest,
            features: "server".to_string(),
            payload_bytes: None,
            streams: None,
            failure: summary
                .is_none()
                .then(|| "the service never got ready".into()),
            summary,
        }
    }

    fn report(sha: &str, scenarios: Vec<ScenarioResult>) -> Report {
        Report {
            meta: Meta {
                started_at: "2026-12-11T10:00:00Z".to_string(),
                git_sha: sha.to_string(),
                git_dirty: false,
                cpus: 8,
                rustc: "rustc 1.94.0".to_string(),
                os: "linux x86_64".to_string(),
                images: BTreeMap::from([("postgres".to_string(), "postgres:18".to_string())]),
            },
            parameters: Parameters {
                concurrency: 32,
                duration_seconds: 20.0,
                warmup_seconds: 5.0,
                seed_size: 1000,
                writers: 8,
                subscribers: vec![1, 100],
            },
            scenarios,
        }
    }

    #[test]
    fn markdown_has_the_stamp_and_a_table_per_store() {
        let mut with_errors = summary(1000.0, 250, 900);
        with_errors.errors = BTreeMap::from([("412".to_string(), 3), ("transport".into(), 1)]);
        let report = report(
            "abc",
            vec![
                result("memory-open-get", "memory", Some(summary(5000.5, 100, 400))),
                result("postgres-open-get", "postgres", Some(with_errors)),
                result("memory-secured-get", "memory", None),
            ],
        );
        let markdown = render_markdown(&report);
        assert!(markdown.contains("- commit: abc\n"), "{markdown}");
        assert!(markdown.contains("- host: 8 CPUs, linux x86_64"));
        assert!(markdown.contains("- backends: postgres `postgres:18`"));
        assert!(markdown.contains("concurrency 32, duration 20s, warm-up 5s, seed 1000 notes"));
        // One table per store, in the order the scenarios came, rows grouped under it.
        let memory = markdown.find("\n## memory\n").unwrap();
        let postgres = markdown.find("\n## postgres\n").unwrap();
        assert!(memory < postgres);
        assert_eq!(markdown.matches("| scenario | requests |").count(), 2);
        let row = "| memory-open-get | 10001 | 5000.5 | 100 | 200 | 400 | 800 | 1200 | 0 |";
        let failed = "| memory-secured-get | – | – | – | – | – | – | – | failed: the service never got ready |";
        assert!(markdown.find(row).unwrap() < postgres, "{markdown}");
        assert!(markdown.find(failed).unwrap() < postgres, "{markdown}");
        assert!(markdown.contains("| 3× 412, 1× transport |"), "{markdown}");
    }

    fn twin(
        store: &str,
        security: &str,
        workload: &str,
        protocol: Protocol,
        summary: Option<Summary>,
    ) -> ScenarioResult {
        ScenarioResult {
            name: format!("{store}-{security}-{protocol}-{workload}"),
            store: store.to_string(),
            security: security.to_string(),
            workload: workload.to_string(),
            protocol,
            features: "server,grpc".to_string(),
            payload_bytes: None,
            streams: None,
            failure: summary.is_none().then(|| "it broke".into()),
            summary,
        }
    }

    #[test]
    fn a_grpc_store_puts_each_rest_run_beside_its_grpc_twin() {
        let mut stale = summary(800.0, 300, 1200);
        stale.errors = BTreeMap::from([("FAILED_PRECONDITION".to_string(), 2)]);
        let report = report(
            "abc",
            vec![
                result("memory-open-get", "memory", Some(summary(1.0, 1, 1))),
                twin(
                    "memory-grpc",
                    "open",
                    "get",
                    Protocol::Rest,
                    Some(summary(1000.0, 200, 1000)),
                ),
                twin(
                    "memory-grpc",
                    "open",
                    "get",
                    Protocol::Grpc,
                    Some(summary(1500.0, 100, 900)),
                ),
                twin(
                    "memory-grpc",
                    "open",
                    "update",
                    Protocol::Rest,
                    Some(summary(400.0, 400, 2000)),
                ),
                twin("memory-grpc", "open", "update", Protocol::Grpc, Some(stale)),
                twin("memory-grpc", "secured", "get", Protocol::Rest, None),
                twin(
                    "memory-grpc",
                    "secured",
                    "get",
                    Protocol::Grpc,
                    Some(summary(10.0, 5, 5)),
                ),
                twin(
                    "memory-grpc",
                    "secured",
                    "list",
                    Protocol::Grpc,
                    Some(summary(10.0, 5, 5)),
                ),
            ],
        );
        let markdown = render_markdown(&report);
        // No pair table for a REST-only store; one, after its full table, for the other.
        assert_eq!(markdown.matches("REST vs gRPC").count(), 1, "{markdown}");
        let table = markdown.find("\n## memory-grpc\n").unwrap();
        let pairs = markdown.find("\n### memory-grpc: REST vs gRPC\n").unwrap();
        assert!(table < pairs);
        assert!(
            markdown.contains(
                "| open | get | 1000.0 | 1500.0 | +50.0% | 200 | 100 | -50.0% | 1000 | 900 | -10.0% | 0 | 0 |"
            ),
            "{markdown}"
        );
        assert!(
            markdown.contains(
                "| open | update | 400.0 | 800.0 | +100.0% | 400 | 300 | -25.0% | 2000 | 1200 | -40.0% | 0 | 2× FAILED_PRECONDITION |"
            ),
            "{markdown}"
        );
        // A failed twin, and one that did not run, leave their side and the changes empty.
        assert!(
            markdown.contains("| secured | get | – | 10.0 | – | – | 5 | – | – | 5 | – | – | 0 |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| secured | list | – | 10.0 | – | – | 5 | – | – | 5 | – | – | 0 |"),
            "{markdown}"
        );
        // Rows in the order the scenarios ran.
        let open_get = markdown.find("| open | get |").unwrap();
        let open_update = markdown.find("| open | update |").unwrap();
        assert!(pairs < open_get && open_get < open_update);
    }

    #[test]
    fn a_report_without_protocols_reads_as_rest() {
        let report = report(
            "abc",
            vec![result(
                "memory-open-get",
                "memory",
                Some(summary(1.0, 2, 3)),
            )],
        );
        let mut json = serde_json::to_value(&report).unwrap();
        json["scenarios"][0]
            .as_object_mut()
            .unwrap()
            .remove("protocol");
        let read: Report = serde_json::from_value(json).unwrap();
        assert_eq!(read, report);
        let grpc = twin("memory-grpc", "open", "get", Protocol::Grpc, None);
        assert_eq!(serde_json::to_value(&grpc).unwrap()["protocol"], "grpc");
    }

    fn fanout(name: &str, writes: f64, subscribers: usize, delivered: u64) -> ScenarioResult {
        let store = if name.starts_with("streams-nats") {
            "streams-nats"
        } else {
            "streams-bus"
        };
        ScenarioResult {
            name: name.to_string(),
            store: store.to_string(),
            security: "secured".to_string(),
            workload: "fanout".to_string(),
            protocol: Protocol::Rest,
            features: "server,streams,websocket,security".to_string(),
            payload_bytes: None,
            summary: Some(summary(writes, 300, 900)),
            streams: Some(StreamsSummary {
                subscribers,
                writers: 8,
                expected: 1000,
                delivered,
                delivery_us: Latency {
                    p50: 150,
                    p90: 400,
                    p99: 2000,
                    p99_9: 3000,
                    max: 5000,
                },
                lagged: 1,
                dropped: 0,
                disconnects: 2,
                conflicts: 7,
            }),
            failure: None,
        }
    }

    #[test]
    fn a_streams_store_has_a_table_of_writes_deliveries_and_ends() {
        let mut failed = fanout("streams-bus-ws-s100", 1.0, 100, 0);
        failed.summary = None;
        failed.streams = None;
        failed.failure = Some("a subscriber did not open: 429".into());
        let report = report(
            "abc",
            vec![
                result("memory-open-get", "memory", Some(summary(1.0, 1, 1))),
                fanout("streams-bus-sse-s1", 2000.0, 1, 1000),
                fanout("streams-bus-sse-s100", 1500.0, 100, 900),
                fanout("streams-bus-ws-s1", 800.0, 1, 1000),
                failed,
            ],
        );
        let markdown = render_markdown(&report);
        assert!(
            markdown.contains("seed 1000 notes; streams: 8 writers, subscribers 1, 100\n"),
            "{markdown}"
        );
        // Its own table, not the requests one.
        let table = markdown.find("\n## streams-bus\n").unwrap();
        assert_eq!(markdown.matches("| scenario | requests |").count(), 1);
        assert!(markdown[table..].contains("| scenario | subscribers | writes/s | Δ writes/s |"));
        // The first row of each subscriber kind is the baseline the others compare with.
        assert!(
            markdown.contains(
                "| streams-bus-sse-s1 | 1 | 2000.0 | – | 300 | 900 | 150 | 400 | 2000 | 5000 | 1000 | 1000 (100.0%) | 1 | 0 | 2 | 7 | 0 |"
            ),
            "{markdown}"
        );
        assert!(
            markdown.contains(
                "| streams-bus-sse-s100 | 100 | 1500.0 | -25.0% | 300 | 900 | 150 | 400 | 2000 | 5000 | 1000 | 900 (90.0%) |"
            ),
            "{markdown}"
        );
        assert!(
            markdown.contains("| streams-bus-ws-s1 | 1 | 800.0 | – |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| streams-bus-ws-s100 | – |")
                && markdown.contains("failed: a subscriber did not open: 429 |"),
            "{markdown}"
        );
    }

    #[test]
    fn compare_adds_the_streams_deliveries() {
        let a = report("aaaa", vec![fanout("streams-bus-sse-s1", 1000.0, 1, 1000)]);
        let mut slower = fanout("streams-bus-sse-s1", 1000.0, 1, 500);
        slower.streams.as_mut().unwrap().delivery_us.p99 = 3000;
        let b = report("bbbb", vec![slower]);
        let table = compare(&a, &b);
        assert!(
            table.contains(
                "| streams-bus-sse-s1 | 150 | 150 | +0.0% | 2000 | 3000 | +50.0% | 100.0% | 50.0% |"
            ),
            "{table}"
        );
        // Without streams scenarios there is no such section.
        let plain = report(
            "a",
            vec![result(
                "memory-open-get",
                "memory",
                Some(summary(1.0, 1, 1)),
            )],
        );
        assert!(!compare(&plain, &plain).contains("Streams:"));
    }

    #[test]
    fn a_report_from_before_the_streams_scenarios_still_reads() {
        let report = report(
            "abc",
            vec![result(
                "memory-open-get",
                "memory",
                Some(summary(1.0, 2, 3)),
            )],
        );
        let mut json = serde_json::to_value(&report).unwrap();
        // A load scenario writes no `streams`.
        assert!(json["scenarios"][0].get("streams").is_none());
        let parameters = json["parameters"].as_object_mut().unwrap();
        parameters.remove("writers");
        parameters.remove("subscribers");
        let read: Report = serde_json::from_value(json).unwrap();
        assert_eq!(read.parameters.writers, 0);
        assert!(read.parameters.subscribers.is_empty());
        assert_eq!(read.scenarios, report.scenarios);
    }

    #[test]
    fn a_report_round_trips_through_json() {
        let report = report(
            "abc",
            vec![result(
                "memory-open-get",
                "memory",
                Some(summary(1.0, 2, 3)),
            )],
        );
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<Report>(&json).unwrap(), report);
    }

    #[test]
    fn compare_shows_deltas_and_lists_what_only_one_has() {
        let a = report(
            "aaaaaaaaaaaaaaaa",
            vec![
                result(
                    "memory-open-get",
                    "memory",
                    Some(summary(1000.0, 200, 1000)),
                ),
                result("memory-open-list", "memory", Some(summary(0.0, 0, 0))),
                result("nats-open-get", "nats", Some(summary(1.0, 1, 1))),
                result("postgres-open-get", "postgres", None),
            ],
        );
        let b = report(
            "bbbbbbbbbbbbbbbb",
            vec![
                result(
                    "memory-open-get",
                    "memory",
                    Some(summary(1100.0, 150, 1000)),
                ),
                result("memory-open-list", "memory", Some(summary(10.0, 5, 5))),
                result("postgres-open-get", "postgres", Some(summary(1.0, 1, 1))),
                result("memory-secured-get", "memory", Some(summary(1.0, 1, 1))),
            ],
        );
        let table = compare(&a, &b);
        assert!(table.starts_with("# jenny-bench: aaaaaaaaaa (2026-12-11T10:00:00Z) → bbbbbbbbbb"));
        assert!(
            table.contains(
                "| memory-open-get | 1000.0 | 1100.0 | +10.0% | 200 | 150 | -25.0% | 1000 | 1000 | +0.0% |"
            ),
            "{table}"
        );
        assert!(
            table.contains("| memory-open-list | 0.0 | 10.0 | – | 0 | 5 | – | 0 | 5 | – |"),
            "{table}"
        );
        assert!(table.contains("Only in a: nats-open-get\n"), "{table}");
        assert!(table.contains("Only in b: memory-secured-get\n"), "{table}");
        assert!(
            table.contains("Without numbers in a or b: postgres-open-get\n"),
            "{table}"
        );
    }

    #[test]
    fn throughput_in_mib_per_second_is_requests_times_size() {
        assert_eq!(mib_per_second(1024.0, 1024), 1.0);
        assert_eq!(mib_per_second(3.0, 1024 * 1024), 3.0);
        assert_eq!(mib_per_second(100.0, 64 * 1024), 6.25);
        assert_eq!(mib_per_second(0.0, 1024), 0.0);
        assert_eq!(size(1024), "1 KiB");
        assert_eq!(size(64 * 1024), "64 KiB");
        assert_eq!(size(1024 * 1024), "1 MiB");
        assert_eq!(size(1000), "1000 B");
    }

    fn object(store: &str, workload: &str, bytes: u64, summary: Option<Summary>) -> ScenarioResult {
        let label = match bytes {
            1024 => "1k",
            65536 => "64k",
            _ => "1m",
        };
        ScenarioResult {
            name: format!("{store}-open-{workload}-{label}"),
            store: store.to_string(),
            security: "open".to_string(),
            workload: workload.to_string(),
            protocol: Protocol::Rest,
            features: "server,objects".to_string(),
            payload_bytes: Some(bytes),
            streams: None,
            failure: summary.is_none().then(|| "S3 said no".into()),
            summary,
        }
    }

    #[test]
    fn objects_stores_get_mib_per_second_and_a_table_by_store() {
        let report = report(
            "abc",
            vec![
                object(
                    "objects-memory",
                    "attach",
                    1024 * 1024,
                    Some(summary(200.0, 900, 4000)),
                ),
                object(
                    "objects-memory",
                    "download",
                    65536,
                    Some(summary(1600.0, 300, 900)),
                ),
                object(
                    "objects-s3",
                    "attach",
                    1024 * 1024,
                    Some(summary(50.0, 9000, 40000)),
                ),
                object("objects-s3", "download", 65536, None),
                result(
                    "graph-memory-open-links",
                    "graph-memory",
                    Some(summary(9000.0, 50, 200)),
                ),
            ],
        );
        let markdown = render_markdown(&report);
        assert_eq!(
            markdown
                .matches("| scenario | size | requests | req/s | MiB/s |")
                .count(),
            2
        );
        assert!(
            markdown.contains(
                "| objects-memory-open-attach-1m | 1 MiB | 400 | 200.0 | 200.0 | 900 | 1800 | 4000 | 8000 | 12000 | 0 |"
            ),
            "{markdown}"
        );
        assert!(
            markdown
                .contains("| objects-memory-open-download-64k | 64 KiB | 3200 | 1600.0 | 100.0 |"),
            "{markdown}"
        );
        assert!(
            markdown.contains(
                "| objects-s3-open-download-64k | 64 KiB | – | – | – | – | – | – | – | – | failed: S3 said no |"
            ),
            "{markdown}"
        );
        // Side by side, a failed run as `–`.
        let by_store = markdown.find("\n## objects: MiB/s by store\n").unwrap();
        assert!(markdown[by_store..].contains("| workload | size | objects-memory | objects-s3 |"));
        assert!(
            markdown[by_store..].contains("| attach | 1 MiB | 200.0 | 50.0 |"),
            "{markdown}"
        );
        assert!(
            markdown[by_store..].contains("| download | 64 KiB | 100.0 | – |"),
            "{markdown}"
        );
        // A graph store gets the generic table.
        assert!(markdown.contains("\n## graph-memory\n\n| scenario | requests | req/s |"));
        // One objects store alone has nothing to compare with.
        let alone = report_of(vec![object(
            "objects-file",
            "attach",
            1024,
            Some(summary(10.0, 1, 2)),
        )]);
        assert!(!render_markdown(&alone).contains("MiB/s by store"));
        // The size survives the JSON; reports without it still parse.
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<Report>(&json).unwrap(), report);
        assert!(
            !serde_json::to_string(&report.scenarios[4])
                .unwrap()
                .contains("payload_bytes")
        );
    }

    fn report_of(scenarios: Vec<ScenarioResult>) -> Report {
        report("abc", scenarios)
    }
}
