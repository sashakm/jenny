//! `jenny-bench`: load benchmarks of the kitchen-sink example over the wire.
//!
//! How to run, filter and compare: `benches/kitchen-sink/README.md`.

mod grpc;
mod http;
mod load;
mod report;
mod scenario;
mod service;
mod stats;
mod streams;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{Args, Parser, Subcommand};
use tokio::sync::watch;

use crate::load::{Fixture, Load};
use crate::report::{Meta, Parameters, Report, ScenarioResult};
use crate::scenario::{Backend, Scenario, Workload};
use crate::service::Launch;
use crate::stats::Summary;
use crate::streams::StreamsSummary;

#[derive(Parser)]
#[command(about = "Load benchmarks of the jenny kitchen-sink example", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Print every scenario's name.
    List,
    /// Run the scenarios whose name contains any FILTER (all without one).
    Run(RunArgs),
    /// Print the backends the selected scenarios need (for `just bench`).
    #[command(hide = true)]
    Backends(RunArgs),
    /// Print per-scenario changes of req/s, p50 and p99 from report A to report B.
    Compare { a: PathBuf, b: PathBuf },
}

#[derive(Args)]
struct RunArgs {
    /// Substrings of scenario names, e.g. `postgres-open` or `-get`.
    filters: Vec<String>,
    /// Concurrent clients, each on a connection of its own.
    #[arg(long, default_value_t = 32)]
    concurrency: usize,
    /// How long each scenario is measured: `20s`, `500ms`, `1m`, or seconds.
    #[arg(long, default_value = "20s", value_parser = parse_duration)]
    duration: Duration,
    /// How long the clients run before measuring starts.
    #[arg(long, default_value = "5s", value_parser = parse_duration)]
    warmup: Duration,
    /// Notes created before each scenario.
    #[arg(long, default_value_t = 1000)]
    seed_size: usize,
    /// Writers of the streams scenarios, each on a connection of its own.
    #[arg(long, default_value_t = 8, value_parser = parse_count)]
    writers: usize,
    /// Subscriber counts of the streams scenarios, one scenario each: `1,100,1000`.
    #[arg(long, value_delimiter = ',', default_values_t = scenario::DEFAULT_SUBSCRIBERS, value_parser = parse_count)]
    subscribers: Vec<usize>,
    /// Writer counts of the contention scenarios, one scenario each: `1,2,4,8`.
    #[arg(long, value_delimiter = ',', default_values_t = scenario::DEFAULT_CONTENDERS, value_parser = parse_count)]
    contenders: Vec<usize>,
}

/// A count of writers or subscribers: at least one.
fn parse_count(text: &str) -> Result<usize, String> {
    match text.trim().parse::<usize>() {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(format!("`{text}` is not a count of at least 1")),
    }
}

fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit() && c != '.') {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let value: f64 = number
        .parse()
        .map_err(|_| format!("`{text}` is not a duration such as 20s, 500ms or 1m"))?;
    let seconds = match unit {
        "ms" => value / 1000.0,
        "s" => value,
        "m" => value * 60.0,
        _ => return Err(format!("`{text}`: the unit must be ms, s or m")),
    };
    Duration::try_from_secs_f64(seconds).map_err(|e| format!("`{text}`: {e}"))
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("jenny-bench: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Commands::List => {
            for scenario in scenario::matrix_with(
                &scenario::DEFAULT_SUBSCRIBERS,
                &scenario::DEFAULT_CONTENDERS,
            ) {
                println!("{}", scenario.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Backends(args) => {
            let selected = scenario::select(
                scenario::matrix_with(&args.subscribers, &args.contenders),
                &args.filters,
            );
            let names: Vec<_> = scenario::backends(&selected)
                .into_iter()
                .map(Backend::name)
                .collect();
            println!("{}", names.join(" "));
            Ok(ExitCode::SUCCESS)
        }
        Commands::Compare { a, b } => {
            let read = |path: &Path| -> anyhow::Result<Report> {
                let text = fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            };
            print!("{}", report::compare(&read(&a)?, &read(&b)?));
            Ok(ExitCode::SUCCESS)
        }
        Commands::Run(args) => run_scenarios(args).await,
    }
}

/// The URL of each backend the scenarios need, from the environment `just bench` sets.
fn backend_urls(needed: &BTreeSet<Backend>) -> anyhow::Result<BTreeMap<Backend, String>> {
    needed
        .iter()
        .map(|backend| {
            let variable = backend.url_variable();
            match std::env::var(variable) {
                Ok(url) if !url.is_empty() => Ok((*backend, url)),
                _ => bail!(
                    "the selected scenarios need {}: run them through `just bench`, or set {variable}",
                    backend.name()
                ),
            }
        })
        .collect()
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(service::workspace_root())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn meta(needed: &BTreeSet<Backend>) -> Meta {
    let images = needed
        .iter()
        .filter_map(|backend| {
            let image = std::env::var(backend.image_variable()).ok()?;
            Some((backend.name().to_string(), image))
        })
        .collect();
    let os = command_output("uname", &["-sr"]).unwrap_or_else(|| std::env::consts::OS.to_string());
    Meta {
        started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        git_sha: command_output("git", &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into()),
        git_dirty: command_output("git", &["status", "--porcelain"])
            .is_some_and(|status| !status.is_empty()),
        cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
        rustc: command_output("rustc", &["-V"]).unwrap_or_else(|| "unknown".into()),
        os: format!("{os} {}", std::env::consts::ARCH),
        images,
    }
}

/// `target/`, or wherever `CARGO_TARGET_DIR` puts it.
fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| service::workspace_root().join("target"))
}

async fn run_scenarios(args: RunArgs) -> anyhow::Result<ExitCode> {
    let selected = scenario::select(
        scenario::matrix_with(&args.subscribers, &args.contenders),
        &args.filters,
    );
    if selected.is_empty() {
        bail!(
            "no scenario matches {:?}; `jenny-bench list` shows them",
            args.filters
        );
    }
    let needed = scenario::backends(&selected);
    let urls = backend_urls(&needed)?;
    let load = Load {
        concurrency: args.concurrency,
        duration: args.duration,
        warmup: args.warmup,
        seed_size: args.seed_size,
    };
    let writers = args.writers;

    let meta = meta(&needed);
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let target = target_dir();
    let out = target.join("bench").join(&stamp);
    let logs = out.join("logs");
    fs::create_dir_all(&logs)?;

    // Every build first, so no compile runs beside a measurement.
    let mut binaries = BTreeMap::new();
    for scenario in &selected {
        let features = scenario.features();
        if let std::collections::btree_map::Entry::Vacant(entry) = binaries.entry(features) {
            let binary = service::build(entry.key(), &target.join("bench").join("bin"))?;
            entry.insert(binary);
        }
    }

    let (interrupt, interrupted) = watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = interrupt.send(true);
        }
    });

    let mut results = Vec::new();
    for (index, scenario) in selected.iter().enumerate() {
        if *interrupted.borrow() {
            break;
        }
        eprintln!(
            "jenny-bench: [{}/{}] {}",
            index + 1,
            selected.len(),
            scenario.name
        );
        let context = Run {
            binary: &binaries[&scenario.features()],
            urls: &urls,
            load,
            writers,
            log: logs.join(format!("{}.log", scenario.name)),
            unique: format!("bench_{stamp}_{index}").to_lowercase(),
        };
        let outcome = context.scenario(scenario, interrupted.clone()).await;
        let (summary, streams, failure) = match outcome {
            Ok((summary, streams)) => {
                eprintln!(
                    "jenny-bench:   {:.1} req/s, p99 {} µs, {} errors",
                    summary.requests_per_second,
                    summary.latency_us.p99,
                    summary.error_count()
                );
                if let Some(streams) = &streams {
                    eprintln!(
                        "jenny-bench:   {}/{} events delivered, p99 {} µs, {} streams ended early",
                        streams.delivered,
                        streams.expected,
                        streams.delivery_us.p99,
                        streams.ended_early()
                    );
                }
                (Some(summary), streams, None)
            }
            Err(error) => {
                let failure = format!("{error:#}");
                eprintln!(
                    "jenny-bench:   failed: {failure} (log: {})",
                    context.log.display()
                );
                (None, None, Some(failure))
            }
        };
        results.push(ScenarioResult {
            name: scenario.name.clone(),
            store: scenario.store.name.to_string(),
            security: scenario.security().to_string(),
            workload: scenario.workload.to_string(),
            protocol: scenario.protocol,
            features: scenario.features(),
            payload_bytes: scenario.payload.map(|bytes| bytes as u64),
            summary,
            streams,
            failure,
        });
    }

    let report = Report {
        meta,
        parameters: Parameters {
            concurrency: load.concurrency,
            duration_seconds: load.duration.as_secs_f64(),
            warmup_seconds: load.warmup.as_secs_f64(),
            seed_size: load.seed_size,
            writers,
            subscribers: args.subscribers.clone(),
        },
        scenarios: results,
    };
    let markdown = report::render_markdown(&report);
    fs::write(
        out.join("report.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    fs::write(out.join("report.md"), &markdown)?;
    println!("{markdown}");
    eprintln!("jenny-bench: wrote {}/report.{{json,md}}", out.display());

    let failed = report
        .scenarios
        .iter()
        .filter(|s| s.failure.is_some())
        .count();
    if *interrupted.borrow() {
        eprintln!("jenny-bench: interrupted");
        return Ok(ExitCode::from(130));
    }
    if failed > 0 {
        eprintln!("jenny-bench: {failed} scenario(s) failed");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// What one scenario runs with.
struct Run<'a> {
    binary: &'a Path,
    urls: &'a BTreeMap<Backend, String>,
    load: Load,
    /// Writers of a streams scenario.
    writers: usize,
    log: PathBuf,
    /// A name no other scenario of any run uses: the database, the NATS namespace.
    unique: String,
}

impl Run<'_> {
    async fn scenario(
        &self,
        scenario: &Scenario,
        mut interrupted: watch::Receiver<bool>,
    ) -> anyhow::Result<(Summary, Option<StreamsSummary>)> {
        let mut env: BTreeMap<String, String> = scenario
            .store
            .env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut database = None;
        let mut jetstream = None;
        let mut directory = None;
        if scenario.store.in_directory() {
            // A fresh directory per scenario, removed after it.
            let path = std::env::temp_dir().join(format!("jenny-{}", self.unique));
            fs::create_dir_all(&path)?;
            let url = url::Url::from_directory_path(&path)
                .map_err(|()| anyhow::anyhow!("{} is not an absolute path", path.display()))?;
            env.insert("JENNY__OBJECTS__URL".into(), url.to_string());
            directory = Some(path);
        }
        match scenario.store.backend {
            Some(backend @ (Backend::Postgres | Backend::Age)) => {
                let server = &self.urls[&backend];
                let url = service::create_database(server, &self.unique).await?;
                env.insert("JENNY__PERSISTENCE__POSTGRES__URL".into(), url);
                database = Some(server);
            }
            Some(Backend::S3) => {
                // A prefix of the scenario's own in `just bench`'s bucket, signed with the
                // credentials it exports (AWS_ACCESS_KEY_ID, …), which the service inherits.
                env.insert(
                    "JENNY__OBJECTS__URL".into(),
                    format!("s3://{}/{}", service::S3_BUCKET, self.unique),
                );
                env.insert("AWS_ENDPOINT".into(), self.urls[&Backend::S3].clone());
                env.insert("AWS_ALLOW_HTTP".into(), "true".into());
            }
            Some(Backend::Nats) => {
                env.insert(
                    "JENNY__MESSAGING__NATS__URL".into(),
                    self.urls[&Backend::Nats].clone(),
                );
                env.insert(
                    "JENNY__MESSAGING__NAMESPACE".into(),
                    self.unique.replace('_', "-"),
                );
                // `just bench`'s NATS requires a token: the NATS stream source refuses
                // to bind without authentication.
                let token = std::env::var(service::NATS_TOKEN_VARIABLE)
                    .ok()
                    .filter(|token| !token.is_empty());
                if let Some(token) = &token {
                    env.insert("JENNY__MESSAGING__NATS__AUTH__TOKEN".into(), token.clone());
                }
                if scenario.streams.is_some() {
                    let url = &self.urls[&Backend::Nats];
                    service::create_stream(url, token.as_deref(), streams::NATS_STREAM).await?;
                    jetstream = Some((url, token));
                }
            }
            None => {}
        }
        let launch = Launch {
            binary: self.binary.to_path_buf(),
            config: service::config_dir().join(scenario.config_file()),
            env,
        };
        let result = self.measure(scenario, &launch, &mut interrupted).await;
        if let Some((url, token)) = jetstream
            && let Err(error) =
                service::delete_stream(url, token.as_deref(), streams::NATS_STREAM).await
        {
            eprintln!(
                "jenny-bench:   could not delete the JetStream stream {}: {error:#}",
                streams::NATS_STREAM
            );
        }
        if let Some(path) = directory
            && let Err(error) = fs::remove_dir_all(&path)
        {
            eprintln!(
                "jenny-bench:   could not remove {}: {error:#}",
                path.display()
            );
        }
        if let Some(server) = database {
            // Best effort: the container is thrown away at the end anyway.
            if let Err(error) = service::drop_database(server, &self.unique).await {
                eprintln!("jenny-bench:   could not drop {}: {error:#}", self.unique);
            }
        }
        result
    }

    async fn measure(
        &self,
        scenario: &Scenario,
        launch: &Launch,
        interrupted: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<(Summary, Option<StreamsSummary>)> {
        if let Some(streams) = scenario.streams {
            return self.streams(streams, launch, interrupted).await;
        }
        // Keys with enough rights for every workload: a `Writer` restricted to the
        // notes' scope, and an `Admin` to make it a member of the stored scope.
        let keys = if scenario.secured {
            let user = launch.mint(
                "bench",
                &["--scope", "notes", "--attr", r#"roles=["Writer"]"#],
            )?;
            let admin = launch.mint("bench-admin", &["--attr", r#"roles=["Admin"]"#])?;
            Some((user, admin))
        } else {
            None
        };
        let mut service = launch.start(&self.log)?;
        let addr = service.addr;
        let drive = async {
            service::ready(addr).await?;
            if let Some((_, admin)) = &keys {
                service::join_scope(addr, admin, "bench").await?;
            }
            let user = keys.as_ref().map(|(user, _)| user.as_str());
            let ids = load::seed(addr, user, self.load.seed_size).await?;
            let fixture = seed_fixture(scenario, addr, user, &ids).await?;
            let load = Load {
                concurrency: scenario.contenders.unwrap_or(self.load.concurrency),
                ..self.load
            };
            load::run(
                addr,
                user,
                scenario.workload,
                scenario.protocol,
                scenario.rest_update(),
                load,
                ids,
                fixture,
            )
            .await
        };
        let result = tokio::select! {
            result = drive => result,
            status = service.exited() => Err(anyhow::anyhow!("the service exited during the scenario ({})",
                status.map_or_else(|e| e.to_string(), |s| s.to_string()))),
            Ok(_) = interrupted.wait_for(|stop| *stop) => Err(anyhow::anyhow!("interrupted")),
        };
        let stopped = service.stop().await;
        let summary = result?;
        stopped?;
        Ok((summary, None))
    }

    /// A streams scenario: one `Writer` key, which the example's `stream-followers`
    /// policy lets subscribe to `Scope::"notes"` and its notes, for every subscriber and
    /// writer (the bench config lifts `max_per_principal` above any subscriber count).
    async fn streams(
        &self,
        streams: scenario::Streams,
        launch: &Launch,
        interrupted: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<(Summary, Option<StreamsSummary>)> {
        let key = launch.mint("bench-streams", &["--attr", r#"roles=["Writer"]"#])?;
        let mut service = launch.start(&self.log)?;
        let addr = service.addr;
        let drive = async {
            service::ready(addr).await?;
            streams::run(addr, &key, streams, self.writers, self.load).await
        };
        let result = tokio::select! {
            result = drive => result,
            status = service.exited() => Err(anyhow::anyhow!("the service exited during the scenario ({})",
                status.map_or_else(|e| e.to_string(), |s| s.to_string()))),
            Ok(_) = interrupted.wait_for(|stop| *stop) => Err(anyhow::anyhow!("interrupted")),
        };
        let stopped = service.stop().await;
        let (summary, streams) = result?;
        stopped?;
        Ok((summary, Some(streams)))
    }
}

/// What the objects and graph scenarios need beyond the seeded notes: the attachment,
/// already on each note `download` reads; the seeded links.
async fn seed_fixture(
    scenario: &Scenario,
    addr: std::net::SocketAddr,
    api_key: Option<&str>,
    ids: &[String],
) -> anyhow::Result<Fixture> {
    let mut fixture = Fixture::default();
    if let Some(size) = scenario.payload {
        let file = load::payload(size);
        if scenario.workload == Workload::Download {
            load::seed_attachments(addr, api_key, ids, &file).await?;
        }
        fixture.payload = Some(file);
    }
    if matches!(
        scenario.workload,
        Workload::Link | Workload::Unlink | Workload::Links
    ) {
        let links = load::plan_links(ids, scenario::LINKS_PER_NOTE);
        if links.is_empty() {
            bail!("the graph scenarios need at least two seeded notes (--seed-size)");
        }
        load::seed_links(addr, api_key, &links).await?;
        fixture.links = links.into();
    }
    Ok(fixture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_a_unit_or_mean_seconds() {
        assert_eq!(parse_duration("20s"), Ok(Duration::from_secs(20)));
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_duration("2"), Ok(Duration::from_secs(2)));
        assert_eq!(parse_duration("1.5s"), Ok(Duration::from_millis(1500)));
        assert!(parse_duration("2h").is_err());
        assert!(parse_duration("fast").is_err());
    }

    #[test]
    fn the_cli_parses_filters_and_options() {
        let cli = Cli::try_parse_from([
            "jenny-bench",
            "run",
            "--duration",
            "2s",
            "memory",
            "--seed-size",
            "50",
            "nats-open",
        ])
        .unwrap();
        let Commands::Run(args) = cli.command else {
            panic!("not run");
        };
        assert_eq!(args.filters, ["memory", "nats-open"]);
        assert_eq!(args.duration, Duration::from_secs(2));
        assert_eq!(args.warmup, Duration::from_secs(5));
        assert_eq!(args.seed_size, 50);
        assert_eq!(args.concurrency, 32);
        assert_eq!(args.writers, 8);
        assert_eq!(args.subscribers, [1, 100, 1000]);
        assert_eq!(args.contenders, [1, 2, 4, 8]);
    }

    #[test]
    fn subscriber_counts_are_a_list_of_at_least_one() {
        let cli = Cli::try_parse_from([
            "jenny-bench",
            "run",
            "streams",
            "--subscribers",
            "1,10",
            "--writers",
            "2",
        ])
        .unwrap();
        let Commands::Run(args) = cli.command else {
            panic!("not run");
        };
        assert_eq!(args.subscribers, [1, 10]);
        assert_eq!(args.writers, 2);
        assert!(Cli::try_parse_from(["jenny-bench", "run", "--subscribers", "0"]).is_err());
        assert!(Cli::try_parse_from(["jenny-bench", "run", "--writers", "0"]).is_err());
        let cli =
            Cli::try_parse_from(["jenny-bench", "run", "contend", "--contenders", "8,16"]).unwrap();
        let Commands::Run(args) = cli.command else {
            panic!("not run");
        };
        assert_eq!(args.contenders, [8, 16]);
        assert!(Cli::try_parse_from(["jenny-bench", "run", "--contenders", "0"]).is_err());
    }
}
