//! The kitchen sink as a child process: built once per feature set, started per
//! scenario on a free port with fresh backend state, stopped with SIGTERM.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::{Connection as _, Executor as _, PgConnection};
use tokio::process::Child;
use tokio::time::{Instant, sleep, timeout};

use crate::http::{Body, Connection};

/// How long a service may take to answer `/j/health/ready`.
const READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a service may take to stop after SIGTERM before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// The bucket `just bench` makes in its S3 server; each scenario writes under a prefix
/// of its own.
pub const S3_BUCKET: &str = "jenny-bench";

/// The variable `just bench` passes its NATS's token in.
pub const NATS_TOKEN_VARIABLE: &str = "JENNY_BENCH_NATS_TOKEN";

/// The workspace root: the service's working directory, so the configuration's paths
/// (the test key, the policies) resolve.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root exists")
}

/// The directory holding this harness's configuration files.
pub fn config_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("config")
}

/// Build the example with `features` in release mode, and copy the binary under `into`,
/// since the next build with other features overwrites cargo's.
pub fn build(features: &str, into: &Path) -> anyhow::Result<PathBuf> {
    eprintln!("jenny-bench: building the kitchen sink with --features {features}");
    let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .current_dir(workspace_root())
        .args([
            "build",
            "--release",
            "-p",
            "jenny",
            "--example",
            "kitchen-sink",
            "--features",
            features,
            "--message-format=json-render-diagnostics",
        ])
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo build")?;
    if !output.status.success() {
        bail!("cargo build --features {features} failed");
    }
    let built = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == "kitchen-sink"
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .context("cargo reported no kitchen-sink executable")?;
    fs::create_dir_all(into)?;
    let copy = into.join(format!("kitchen-sink-{}", features.replace(',', "-")));
    fs::copy(&built, &copy)
        .with_context(|| format!("copying {} to {}", built.display(), copy.display()))?;
    Ok(copy)
}

/// What a service instance runs with.
pub struct Launch {
    pub binary: PathBuf,
    pub config: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl Launch {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .current_dir(workspace_root())
            .arg("--config-path")
            .arg(&self.config)
            .envs(&self.env);
        command
    }

    /// Mint a signed key with the binary's own `keys mint`, as the example's README does.
    pub fn mint(&self, owner: &str, extra: &[&str]) -> anyhow::Result<String> {
        let output = self
            .command()
            .args(["keys", "mint", "--owner", owner, "--expires", "1d"])
            .args(extra)
            .stdin(Stdio::null())
            .output()
            .context("running keys mint")?;
        if !output.status.success() {
            bail!(
                "keys mint failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .map(str::to_owned)
            .context("keys mint printed no key")
    }

    /// Start the service on a free loopback port, its output into `log`.
    pub fn start(&self, log: &Path) -> anyhow::Result<Service> {
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let out = File::create(log).with_context(|| format!("creating {}", log.display()))?;
        let err = out.try_clone()?;
        let mut command = tokio::process::Command::from(self.command());
        let child = command
            .arg("--address")
            .arg(addr.to_string())
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            // The last resort, should the harness itself be torn down.
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", self.binary.display()))?;
        Ok(Service { child, addr })
    }
}

/// A running service.
pub struct Service {
    child: Child,
    pub addr: SocketAddr,
}

impl Service {
    /// Resolves when the process exits, with how it ended. Raced against the scenario,
    /// so a service that dies is a failure, not a run of fast transport errors.
    pub async fn exited(&mut self) -> anyhow::Result<std::process::ExitStatus> {
        Ok(self.child.wait().await?)
    }

    /// SIGTERM, then kill after a timeout. A kill is reported, not an error: the
    /// scenario's numbers were taken before it.
    pub async fn stop(mut self) -> anyhow::Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: `kill` has no memory-safety preconditions; `pid` is our own child,
            // not yet reaped, so it cannot name another process.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        if timeout(STOP_TIMEOUT, self.child.wait()).await.is_err() {
            eprintln!(
                "jenny-bench:   the service did not stop within {STOP_TIMEOUT:?} of SIGTERM; killing it"
            );
            self.child.kill().await?;
        }
        Ok(())
    }
}

/// Wait until `GET /j/health/ready` at `addr` answers 200, or fail when the time is up.
/// Race it against [`Service::exited`].
pub async fn ready(addr: SocketAddr) -> anyhow::Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut connection = Connection::new(addr, None)?;
    loop {
        if let Ok(response) = connection
            .send_within(
                Duration::from_secs(2),
                Method::GET,
                "/j/health/ready",
                None,
                None,
            )
            .await
            && response.status == StatusCode::OK
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("the service was not ready within {READY_TIMEOUT:?}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Make `owner` a member of a stored scope `notes`, as an `Admin` would, so every
/// request's scope lookup finds a membership.
pub async fn join_scope(addr: SocketAddr, admin_key: &str, owner: &str) -> anyhow::Result<()> {
    let mut connection = Connection::new(addr, Some(admin_key))?;
    let created = connection
        .send(
            Method::POST,
            "/j/scopes",
            Some(Body::json(&json!({ "id": "notes" }))),
            None,
        )
        .await?;
    if created.status != StatusCode::CREATED {
        bail!(
            "creating the scope answered {}: {}",
            created.status,
            String::from_utf8_lossy(&created.body)
        );
    }
    let joined = connection
        .send(
            Method::PUT,
            &format!("/j/scopes/notes/members/{owner}"),
            None,
            None,
        )
        .await?;
    if !joined.status.is_success() {
        bail!(
            "adding the member answered {}: {}",
            joined.status,
            String::from_utf8_lossy(&joined.body)
        );
    }
    Ok(())
}

/// A database named `name`, created on the server of `url`; its URL.
pub async fn create_database(url: &str, name: &str) -> anyhow::Result<String> {
    let mut admin = PgConnection::connect(url)
        .await
        .context("connecting to Postgres")?;
    admin
        .execute(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
        .await
        .with_context(|| format!("creating database {name}"))?;
    admin.close().await?;
    let mut url = url::Url::parse(url)?;
    url.set_path(&format!("/{name}"));
    Ok(url.into())
}

/// Drop a database made by [`create_database`], once its service has stopped.
pub async fn drop_database(url: &str, name: &str) -> anyhow::Result<()> {
    let mut admin = PgConnection::connect(url).await?;
    admin
        .execute(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
        )))
        .await?;
    admin.close().await?;
    Ok(())
}

async fn jetstream(
    url: &str,
    token: Option<&str>,
) -> anyhow::Result<async_nats::jetstream::Context> {
    let options = match token {
        Some(token) => async_nats::ConnectOptions::with_token(token.to_string()),
        None => async_nats::ConnectOptions::new(),
    };
    let client = options.connect(url).await.context("connecting to NATS")?;
    Ok(async_nats::jetstream::new(client))
}

/// Make the JetStream stream `name`, capturing `<name>.>`, which the service's gateway
/// publishes its events to (jenny never creates streams). In memory, and holding a
/// minute: what the scenario needs is the plain subscription beside it, not the history.
pub async fn create_stream(url: &str, token: Option<&str>, name: &str) -> anyhow::Result<()> {
    let jetstream = jetstream(url, token).await?;
    // A stream left by an interrupted run would hold another scenario's subjects only.
    let _ = jetstream.delete_stream(name).await;
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: name.to_string(),
            subjects: vec![format!("{name}.>")],
            storage: async_nats::jetstream::stream::StorageType::Memory,
            max_age: Duration::from_secs(60),
            ..Default::default()
        })
        .await
        .with_context(|| format!("creating the JetStream stream {name}"))?;
    Ok(())
}

/// Delete a stream made by [`create_stream`], once its service has stopped.
pub async fn delete_stream(url: &str, token: Option<&str>, name: &str) -> anyhow::Result<()> {
    jetstream(url, token).await?.delete_stream(name).await?;
    Ok(())
}
