//! The closed loop: N clients, each on a connection of its own, for a warm-up and then
//! the measured window.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::http::{Body, Connection};
use crate::scenario::Workload;
use crate::stats::{Outcome, Recorder, Summary};

/// How hard and how long.
#[derive(Clone, Copy, Debug)]
pub struct Load {
    pub concurrency: usize,
    pub duration: Duration,
    pub warmup: Duration,
    pub seed_size: usize,
}

/// Connections the seeding uses at once.
const SEEDERS: usize = 16;

/// A small, seeded generator: deterministic per client, no dependency.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn new_note(n: u64) -> Body {
    Body::json(&json!({ "title": format!("bench {n}"), "body": "written by jenny-bench" }))
}

/// Create a note, returning its id.
async fn create(connection: &mut Connection, n: u64) -> anyhow::Result<String> {
    let response = connection
        .send(Method::POST, "/api/notes", Some(new_note(n)), None)
        .await?;
    if response.status != StatusCode::CREATED {
        bail!(
            "creating a note answered {}: {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        );
    }
    let created: Value = serde_json::from_slice(&response.body)?;
    created["id"]
        .as_str()
        .map(str::to_owned)
        .context("a created note's body has no id")
}

/// Create `count` notes (at least one) before the clients start; their ids, in order.
pub async fn seed(
    addr: SocketAddr,
    api_key: Option<&str>,
    count: usize,
) -> anyhow::Result<Vec<String>> {
    let count = count.max(1);
    // A JoinSet, so a seeding that is cancelled or fails stops every seeder.
    let mut tasks = JoinSet::new();
    for seeder in 0..SEEDERS.min(count) {
        let mut connection = Connection::new(addr, api_key)?;
        tasks.spawn(async move {
            let mut ids = Vec::new();
            for n in (seeder..count).step_by(SEEDERS) {
                ids.push(create(&mut connection, n as u64).await?);
            }
            anyhow::Ok((seeder, ids))
        });
    }
    let mut batches = tasks
        .join_all()
        .await
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?;
    batches.sort_by_key(|(seeder, _)| *seeder);
    Ok(batches.into_iter().flat_map(|(_, ids)| ids).collect())
}

/// The version an entity tag such as `"3"` names.
fn version(etag: Option<&str>) -> Option<u64> {
    etag?.trim_matches('"').parse().ok()
}

/// A note a client updates, and the version it expects it at.
struct Owned {
    path: String,
    version: u64,
}

impl Owned {
    /// Read the note's current version again, after an update that did not apply.
    async fn resync(&mut self, connection: &mut Connection) {
        if let Ok(response) = connection.send(Method::GET, &self.path, None, None).await
            && let Some(version) = version(response.etag.as_deref())
        {
            self.version = version;
        }
    }
}

fn outcome(status: StatusCode) -> Outcome {
    if status.is_success() {
        Outcome::Ok
    } else {
        Outcome::Status(status.as_u16())
    }
}

struct Client {
    index: usize,
    connection: Connection,
    workload: Workload,
    ids: Arc<Vec<String>>,
    owned: Vec<Owned>,
}

impl Client {
    async fn one(&mut self, rng: &mut SplitMix64, n: u64) -> Outcome {
        let workload = match self.workload {
            Workload::Update => return self.update(n).await,
            Workload::Mixed => match rng.below(10) {
                0..=7 => Workload::Get,
                8 => Workload::List,
                _ => Workload::Create,
            },
            other => other,
        };
        let (method, path, body) = match workload {
            Workload::Get => (Method::GET, self.random_note(rng), None),
            Workload::List => (Method::GET, "/api/notes".to_string(), None),
            _ => (Method::POST, "/api/notes".to_string(), Some(new_note(n))),
        };
        match self.connection.send(method, &path, body, None).await {
            Ok(response) => outcome(response.status),
            Err(_) => Outcome::Transport,
        }
    }

    fn random_note(&self, rng: &mut SplitMix64) -> String {
        format!("/api/notes/{}", self.ids[rng.below(self.ids.len())])
    }

    /// A JSON Patch of the next owned note's body, if it is still at the version this
    /// client last saw.
    async fn update(&mut self, n: u64) -> Outcome {
        let slot = n as usize % self.owned.len();
        let note = &mut self.owned[slot];
        let patch = json!([{ "op": "replace", "path": "/body", "value": format!("update {n} by client {}", self.index) }]);
        let tag = format!("\"{}\"", note.version);
        let body = Body {
            content_type: "application/json-patch+json",
            bytes: patch.to_string().into(),
        };
        match self
            .connection
            .send(Method::PATCH, &note.path, Some(body), Some(&tag))
            .await
        {
            Ok(response) if response.status.is_success() => {
                note.version += 1;
                Outcome::Ok
            }
            Ok(response) => {
                note.resync(&mut self.connection).await;
                Outcome::Status(response.status.as_u16())
            }
            Err(_) => {
                note.resync(&mut self.connection).await;
                Outcome::Transport
            }
        }
    }

    /// Run until `until`, recording what started at or after `measure_from`.
    async fn run(mut self, measure_from: Instant, until: Instant) -> Recorder {
        let mut recorder = Recorder::default();
        let mut rng = SplitMix64(0x6A65_6E6E_7900 + self.index as u64);
        let mut n = 0u64;
        loop {
            let started = Instant::now();
            if started >= until {
                break;
            }
            let outcome = self.one(&mut rng, n).await;
            if started >= measure_from {
                recorder.record(started.elapsed(), outcome);
            }
            n += 1;
        }
        recorder
    }
}

/// Run a workload on the seeded notes `ids`. For `update`, each client gets notes of its
/// own, created here when there are fewer seeded notes than clients.
pub async fn run(
    addr: SocketAddr,
    api_key: Option<&str>,
    workload: Workload,
    load: Load,
    mut ids: Vec<String>,
) -> anyhow::Result<Summary> {
    let concurrency = load.concurrency.max(1);
    if workload == Workload::Update {
        let mut connection = Connection::new(addr, api_key)?;
        while ids.len() < concurrency {
            ids.push(create(&mut connection, ids.len() as u64).await?);
        }
    }
    let ids = Arc::new(ids);
    let mut clients = Vec::with_capacity(concurrency);
    for index in 0..concurrency {
        let owned = if workload == Workload::Update {
            ids.iter()
                .skip(index)
                .step_by(concurrency)
                .map(|id| Owned {
                    path: format!("/api/notes/{id}"),
                    version: 1,
                })
                .collect()
        } else {
            Vec::new()
        };
        clients.push(Client {
            index,
            connection: Connection::new(addr, api_key)?,
            workload,
            ids: ids.clone(),
            owned,
        });
    }
    let measure_from = Instant::now() + load.warmup;
    let until = measure_from + load.duration;
    // A JoinSet, so cancelling the scenario (Ctrl-C, the service exiting) stops the
    // clients with it.
    let mut tasks = JoinSet::new();
    for client in clients {
        tasks.spawn(client.run(measure_from, until));
    }
    let mut total = Recorder::default();
    for recorder in tasks.join_all().await {
        total.merge(&recorder);
    }
    Ok(total.summary(load.duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entity_tag_names_a_version() {
        assert_eq!(version(Some("\"3\"")), Some(3));
        assert_eq!(version(Some("W/\"3\"")), None);
        assert_eq!(version(None), None);
    }

    #[test]
    fn the_generator_is_deterministic_and_in_range() {
        let mut a = SplitMix64(7);
        let mut b = SplitMix64(7);
        for _ in 0..1000 {
            let x = a.below(10);
            assert_eq!(x, b.below(10));
            assert!(x < 10);
        }
    }
}
