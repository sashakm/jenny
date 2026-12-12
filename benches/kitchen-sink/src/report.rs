//! The report: JSON to compare, Markdown to read.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::scenario::Protocol;
use crate::stats::Summary;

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
    /// The numbers, unless the scenario failed before or while measuring.
    pub summary: Option<Summary>,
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
    let _ = writeln!(
        out,
        "- parameters: concurrency {}, duration {}, warm-up {}, seed {} notes",
        parameters.concurrency,
        seconds(parameters.duration_seconds),
        seconds(parameters.warmup_seconds),
        parameters.seed_size
    );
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
    out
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
         Δ is gRPC against REST, on the same binary. `update` is a JSON Patch over REST \
         and a whole-note `Update` over gRPC, not the same work on the server.\n\n\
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
}
