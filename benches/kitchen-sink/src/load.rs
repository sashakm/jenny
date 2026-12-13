//! The closed loop: N clients, each on a connection of its own (HTTP/1.1 for REST, h2c
//! for gRPC), for a warm-up and then the measured window. Seeding is always over REST.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::grpc::{self, Failure};
use crate::http::{Body, Connection};
use crate::scenario::{ATTACHED_NOTES, Protocol, RestUpdate, Workload};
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

/// The body of every note the harness creates.
const NOTE_BODY: &str = "written by jenny-bench";
/// The title a gRPC `Update` and a REST `PUT` write: they replace the whole note, where
/// REST's patch replaces the body alone.
const UPDATED_TITLE: &str = "bench, updated";

fn note_title(n: u64) -> String {
    format!("bench {n}")
}

fn new_note(n: u64) -> Body {
    Body::json(&json!({ "title": note_title(n), "body": NOTE_BODY }))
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

/// An attachment of `size` bytes: a repeating pattern, so no store can shrink it.
pub fn payload(size: usize) -> Bytes {
    (0..size)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>()
        .into()
}

fn attachment_path(id: &str) -> String {
    format!("/api/notes/{id}/attachment")
}

fn link_path(from: &str, to: &str) -> String {
    format!("/api/notes/{from}/links/{to}")
}

/// The seeded notes the objects scenarios use: the first [`ATTACHED_NOTES`].
fn attached(ids: &[String]) -> &[String] {
    &ids[..ids.len().min(ATTACHED_NOTES)]
}

/// Fail unless a seeding request answered 2xx.
fn expect_success(what: &str, response: crate::http::Response) -> anyhow::Result<()> {
    if !response.status.is_success() {
        bail!(
            "{what} answered {}: {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        );
    }
    Ok(())
}

/// Attach `file` to each note the objects scenarios use, so `download` finds one.
pub async fn seed_attachments(
    addr: SocketAddr,
    api_key: Option<&str>,
    ids: &[String],
    file: &Bytes,
) -> anyhow::Result<()> {
    let notes = Arc::new(attached(ids).to_vec());
    let mut tasks = JoinSet::new();
    for seeder in 0..SEEDERS.min(notes.len()) {
        let mut connection = Connection::new(addr, api_key)?;
        let (notes, file) = (notes.clone(), file.clone());
        tasks.spawn(async move {
            for id in notes.iter().skip(seeder).step_by(SEEDERS) {
                let response = connection
                    .send(
                        Method::PUT,
                        &attachment_path(id),
                        Some(attachment(&file)),
                        None,
                    )
                    .await?;
                expect_success("attaching a file", response)?;
            }
            anyhow::Ok(())
        });
    }
    tasks.join_all().await.into_iter().collect()
}

/// An attachment as the harness sends it: bytes as `application/octet-stream`, on every
/// blob store alike. The example stores it as the blob's content type; S3 and memory
/// keep it, and `file://` stores the bytes without it.
fn attachment(file: &Bytes) -> Body {
    Body {
        content_type: Some("application/octet-stream"),
        bytes: file.clone(),
    }
}

/// `per_note` distinct links from each seeded note to other seeded notes at random
/// (fewer when there are not enough others), grouped by source note in seeded order.
pub fn plan_links(ids: &[String], per_note: usize) -> Vec<(String, String)> {
    let mut rng = SplitMix64(0x6C69_6E6B);
    let per_note = per_note.min(ids.len().saturating_sub(1));
    let mut links = Vec::with_capacity(ids.len() * per_note);
    for (index, from) in ids.iter().enumerate() {
        let mut targets: Vec<usize> = Vec::with_capacity(per_note);
        while targets.len() < per_note {
            let target = rng.below(ids.len());
            if target != index && !targets.contains(&target) {
                targets.push(target);
            }
        }
        links.extend(targets.into_iter().map(|t| (from.clone(), ids[t].clone())));
    }
    links
}

/// Make the links [`plan_links`] chose: each note's first link one at a time, then the
/// others in parallel, each note's on one seeder. AGE has no uniqueness constraint, so
/// two concurrent `MERGE`s of one vertex can both create it (and on an empty graph race
/// to create its label, one answering 500); after the serial pass every note has its
/// vertex, which every later `MERGE` matches, and no two seeders merge the same link.
pub async fn seed_links(
    addr: SocketAddr,
    api_key: Option<&str>,
    links: &[(String, String)],
) -> anyhow::Result<()> {
    let (first, rest) = first_links(links);
    let mut serial = Connection::new(addr, api_key)?;
    for (from, to) in first {
        let response = serial
            .send(Method::PUT, &link_path(from, to), None, None)
            .await?;
        expect_success("linking two notes", response)?;
    }
    let links = Arc::new(rest);
    let mut tasks = JoinSet::new();
    for seeder in 0..SEEDERS.min(links.len()) {
        let mut connection = Connection::new(addr, api_key)?;
        let links = links.clone();
        tasks.spawn(async move {
            // By source note, so one note's links stay with one seeder.
            for (from, to) in links.iter() {
                if source_seeder(from) % SEEDERS != seeder {
                    continue;
                }
                let response = connection
                    .send(Method::PUT, &link_path(from, to), None, None)
                    .await?;
                expect_success("linking two notes", response)?;
            }
            anyhow::Ok(())
        });
    }
    tasks.join_all().await.into_iter().collect()
}

/// A link between two notes, by id: from, to.
type Link = (String, String);

/// Each source note's first link, in order, and the other links.
fn first_links(links: &[Link]) -> (Vec<&Link>, Vec<Link>) {
    let mut first: Vec<&Link> = Vec::new();
    let mut rest = Vec::new();
    for link in links {
        if first.last().is_some_and(|(from, _)| *from == link.0) {
            rest.push(link.clone());
        } else {
            first.push(link);
        }
    }
    (first, rest)
}

/// Which seeder makes a note's links: any stable spread of the ids will do.
fn source_seeder(id: &str) -> usize {
    id.bytes().fold(0usize, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(byte as usize)
    })
}

/// The version an entity tag such as `"3"` names.
fn version(etag: Option<&str>) -> Option<u64> {
    etag?.trim_matches('"').parse().ok()
}

/// A note a client updates, and the version it expects it at.
struct Owned {
    id: String,
    version: u64,
}

fn note_path(id: &str) -> String {
    format!("/api/notes/{id}")
}

fn outcome(status: StatusCode) -> Outcome {
    if status.is_success() {
        Outcome::Ok
    } else {
        Outcome::Status(status.as_u16())
    }
}

/// A failed gRPC call, as the recorder counts it.
fn grpc_outcome(failure: Failure) -> Outcome {
    match failure {
        Failure::Status(code) => Outcome::Code(grpc::code_name(code)),
        Failure::Transport => Outcome::Transport,
    }
}

/// What a client speaks, over its one connection.
enum Wire {
    /// With how `update` writes over REST.
    Rest(Connection, RestUpdate),
    Grpc(grpc::Notes),
}

impl Wire {
    fn new(
        protocol: Protocol,
        rest_update: RestUpdate,
        addr: SocketAddr,
        api_key: Option<&str>,
    ) -> anyhow::Result<Self> {
        Ok(match protocol {
            Protocol::Rest => Wire::Rest(Connection::new(addr, api_key)?, rest_update),
            Protocol::Grpc => Wire::Grpc(grpc::Notes::new(addr, api_key)?),
        })
    }

    async fn get(&mut self, id: &str) -> Outcome {
        match self {
            Wire::Rest(connection, _) => rest(
                connection
                    .send(Method::GET, &note_path(id), None, None)
                    .await,
            ),
            Wire::Grpc(notes) => notes
                .get(id)
                .await
                .map_or_else(grpc_outcome, |_| Outcome::Ok),
        }
    }

    async fn list(&mut self) -> Outcome {
        match self {
            Wire::Rest(connection, _) => {
                rest(connection.send(Method::GET, "/api/notes", None, None).await)
            }
            Wire::Grpc(notes) => notes
                .list()
                .await
                .map_or_else(grpc_outcome, |_| Outcome::Ok),
        }
    }

    async fn create(&mut self, n: u64) -> Outcome {
        match self {
            Wire::Rest(connection, _) => rest(
                connection
                    .send(Method::POST, "/api/notes", Some(new_note(n)), None)
                    .await,
            ),
            Wire::Grpc(notes) => notes
                .create(note_title(n), NOTE_BODY.to_string())
                .await
                .map_or_else(grpc_outcome, |_| Outcome::Ok),
        }
    }

    /// Write `body` to `note` if it is still at the version this client last saw: over
    /// REST a JSON Patch of the body or a `PUT` of the whole note, with `if-match`; over
    /// gRPC `Update` of the whole note with `expected_version`. On anything but success,
    /// read the note's current version again.
    async fn update(&mut self, note: &mut Owned, body: String) -> Outcome {
        let outcome = match self {
            Wire::Rest(connection, style) => {
                let (method, request) = rest_update(*style, body);
                let tag = format!("\"{}\"", note.version);
                let response = connection
                    .send(method, &note_path(&note.id), Some(request), Some(&tag))
                    .await;
                if let Ok(answer) = &response
                    && answer.status.is_success()
                {
                    // A PUT answers 204 without an ETag: the next version, then.
                    note.version = version(answer.etag.as_deref()).unwrap_or(note.version + 1);
                }
                rest(response)
            }
            Wire::Grpc(notes) => {
                let request = grpc::UpdateNote {
                    id: note.id.clone(),
                    title: UPDATED_TITLE.to_string(),
                    body,
                    expected_version: Some(note.version),
                };
                match notes.update(request).await {
                    Ok(updated) => {
                        note.version = updated.version;
                        Outcome::Ok
                    }
                    Err(failure) => grpc_outcome(failure),
                }
            }
        };
        if outcome != Outcome::Ok {
            self.resync(note).await;
        }
        outcome
    }

    /// Replace `id` with a `PUT` of the whole note and no `if-match`, as many writers do at
    /// once in the contention scenarios: a save that loses the race answers 409.
    async fn replace(&mut self, id: &str, body: String) -> Outcome {
        match self {
            Wire::Rest(connection, _) => {
                let (method, request) = rest_update(RestUpdate::Put, body);
                rest(
                    connection
                        .send(method, &note_path(id), Some(request), None)
                        .await,
                )
            }
            Wire::Grpc(_) => unreachable!("the contention scenarios run over REST"),
        }
    }

    /// Read the note's current version again, after an update that did not apply.
    async fn resync(&mut self, note: &mut Owned) {
        let current = match self {
            Wire::Rest(connection, _) => connection
                .send(Method::GET, &note_path(&note.id), None, None)
                .await
                .ok()
                .and_then(|response| version(response.etag.as_deref())),
            Wire::Grpc(notes) => notes.get(&note.id).await.ok().map(|read| read.version),
        };
        if let Some(current) = current {
            note.version = current;
        }
    }
}

/// The method and body of a REST `update` writing `body`.
fn rest_update(style: RestUpdate, body: String) -> (Method, Body) {
    match style {
        RestUpdate::Patch => {
            let patch = json!([{ "op": "replace", "path": "/body", "value": body }]);
            let request = Body {
                content_type: Some("application/json-patch+json"),
                bytes: patch.to_string().into(),
            };
            (Method::PATCH, request)
        }
        RestUpdate::Put => (
            Method::PUT,
            Body::json(&json!({ "title": UPDATED_TITLE, "body": body })),
        ),
    }
}

/// A REST answer, as the recorder counts it.
fn rest(response: anyhow::Result<crate::http::Response>) -> Outcome {
    match response {
        Ok(response) => outcome(response.status),
        Err(_) => Outcome::Transport,
    }
}

/// What a scenario's clients share besides the seeded notes.
#[derive(Clone, Default)]
pub struct Fixture {
    /// The objects scenarios' attachment.
    pub payload: Option<Bytes>,
    /// The graph scenarios' seeded links, which `unlink` removes.
    pub links: Arc<Vec<(String, String)>>,
}

struct Client {
    index: usize,
    wire: Wire,
    workload: Workload,
    ids: Arc<Vec<String>>,
    owned: Vec<Owned>,
    fixture: Fixture,
}

impl Client {
    async fn one(&mut self, rng: &mut SplitMix64, n: u64) -> Outcome {
        let workload = match self.workload {
            Workload::Update => {
                let slot = n as usize % self.owned.len();
                let body = format!("update {n} by client {}", self.index);
                return self.wire.update(&mut self.owned[slot], body).await;
            }
            Workload::Contend => {
                // Every client on the first seeded note; a body of its own each time, so
                // no write is a no-op.
                let body = format!("contend {n} by client {}", self.index);
                return self.wire.replace(&self.ids[0], body).await;
            }
            Workload::Attach | Workload::Download => {
                let notes = attached(&self.ids);
                let id = &notes[rng.below(notes.len())];
                let Wire::Rest(connection, _) = &mut self.wire else {
                    unreachable!("the objects scenarios run over REST")
                };
                return if self.workload == Workload::Attach {
                    let file = self.fixture.payload.as_ref().expect("an attachment");
                    rest(
                        connection
                            .send(
                                Method::PUT,
                                &attachment_path(id),
                                Some(attachment(file)),
                                None,
                            )
                            .await,
                    )
                } else {
                    rest(
                        connection
                            .send(Method::GET, &attachment_path(id), None, None)
                            .await,
                    )
                };
            }
            Workload::Link | Workload::Unlink | Workload::Links => {
                let Wire::Rest(connection, _) = &mut self.wire else {
                    unreachable!("the graph scenarios run over REST")
                };
                let (method, path) = match self.workload {
                    Workload::Link => {
                        // Two distinct seeded notes: the scenario starts with at least two.
                        let from = rng.below(self.ids.len());
                        let mut to = rng.below(self.ids.len());
                        if to == from {
                            to = (to + 1) % self.ids.len();
                        }
                        (Method::PUT, link_path(&self.ids[from], &self.ids[to]))
                    }
                    Workload::Unlink => {
                        // Never empty: the scenario refuses to start without seeded links.
                        let links = &self.fixture.links;
                        let (from, to) = &links[rng.below(links.len())];
                        (Method::DELETE, link_path(from, to))
                    }
                    _ => {
                        let id = &self.ids[rng.below(self.ids.len())];
                        (Method::GET, format!("/api/notes/{id}/links"))
                    }
                };
                return rest(connection.send(method, &path, None, None).await);
            }
            Workload::Mixed => match rng.below(10) {
                0..=7 => Workload::Get,
                8 => Workload::List,
                _ => Workload::Create,
            },
            other => other,
        };
        match workload {
            Workload::Get => {
                let id = &self.ids[rng.below(self.ids.len())];
                self.wire.get(id).await
            }
            Workload::List => self.wire.list().await,
            _ => self.wire.create(n).await,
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

/// Run a workload over `protocol` on the seeded notes `ids`, a REST `update` written as
/// `rest_update` says, with what `fixture` holds. For `update`, each client gets notes of
/// its own, created here (over REST) when there are fewer seeded notes than clients.
#[allow(clippy::too_many_arguments)] // one call site, each argument a different thing
pub async fn run(
    addr: SocketAddr,
    api_key: Option<&str>,
    workload: Workload,
    protocol: Protocol,
    rest_update: RestUpdate,
    load: Load,
    mut ids: Vec<String>,
    fixture: Fixture,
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
                    id: id.clone(),
                    version: 1,
                })
                .collect()
        } else {
            Vec::new()
        };
        clients.push(Client {
            index,
            wire: Wire::new(protocol, rest_update, addr, api_key)?,
            workload,
            ids: ids.clone(),
            owned,
            fixture: fixture.clone(),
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
    fn a_rest_update_is_a_patch_of_the_body_or_a_put_of_the_whole_note() {
        let (method, patch) = rest_update(RestUpdate::Patch, "new".into());
        assert_eq!(method, Method::PATCH);
        assert_eq!(patch.content_type, Some("application/json-patch+json"));
        assert_eq!(
            serde_json::from_slice::<Value>(&patch.bytes).unwrap(),
            json!([{ "op": "replace", "path": "/body", "value": "new" }])
        );
        // What gRPC's `Update` sends, as REST's representation.
        let (method, put) = rest_update(RestUpdate::Put, "new".into());
        assert_eq!(method, Method::PUT);
        assert_eq!(put.content_type, Some("application/json"));
        assert_eq!(
            serde_json::from_slice::<Value>(&put.bytes).unwrap(),
            json!({ "title": UPDATED_TITLE, "body": "new" })
        );
    }

    #[test]
    fn a_payload_has_its_size() {
        assert_eq!(payload(1024).len(), 1024);
        assert_eq!(payload(0).len(), 0);
        assert_eq!(payload(300)[251], 0);
    }

    #[test]
    fn each_note_gets_distinct_links_to_other_notes() {
        let ids: Vec<String> = (0..20).map(|n| format!("n{n}")).collect();
        let links = plan_links(&ids, 5);
        assert_eq!(links.len(), 100);
        for id in &ids {
            let targets: Vec<_> = links
                .iter()
                .filter(|(f, _)| f == id)
                .map(|(_, t)| t)
                .collect();
            assert_eq!(targets.len(), 5);
            assert!(!targets.contains(&id));
            let unique: std::collections::BTreeSet<_> = targets.iter().collect();
            assert_eq!(unique.len(), 5);
        }
        // Fewer notes than links each: every other note, once.
        assert_eq!(plan_links(&ids[..3], 5).len(), 6);
        assert!(plan_links(&ids[..1], 5).is_empty());
        assert!(plan_links(&[], 5).is_empty());
        // One first link per note, serially: every note's vertex made once.
        let (first, rest) = first_links(&links);
        assert_eq!(first.len(), 20);
        assert_eq!(rest.len(), 80);
        let sources: std::collections::BTreeSet<_> = first.iter().map(|(f, _)| f).collect();
        assert_eq!(sources.len(), 20);
    }

    #[test]
    fn the_objects_scenarios_use_at_most_the_first_attached_notes() {
        let ids: Vec<String> = (0..ATTACHED_NOTES + 5).map(|n| n.to_string()).collect();
        assert_eq!(attached(&ids).len(), ATTACHED_NOTES);
        assert_eq!(attached(&ids[..3]), &ids[..3]);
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
