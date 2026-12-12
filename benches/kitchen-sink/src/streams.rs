//! The streams scenarios: S subscribers open an event stream (SSE on the notes' scope, SSE
//! on one note, or a WebSocket on one note) and are all receiving before the clock
//! starts; then W writers run the closed loop for the warm-up and the measured window.
//! Each write carries a nonce in the note's title, holding the time it was sent on the
//! harness's one clock, so every delivery is matched to the write that caused it without
//! a shared table: delivery latency is its receive time minus that send time.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use bytes::{Buf as _, Bytes, BytesMut};
use futures::StreamExt as _;
use hdrhistogram::Histogram;
use http::header::{ACCEPT, AUTHORIZATION, HOST};
use http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::http::{Body, Connection};
use crate::load::Load;
use crate::scenario::{Streams, Subscriber};
use crate::stats::{Latency, Outcome, Recorder, Summary};

/// The JetStream stream of the NATS source: `config/streams-nats.yaml`'s
/// `server.streams.source.nats.stream`, made before each such scenario and deleted after.
pub const NATS_STREAM: &str = "BENCH";
/// Every note title a writer sends starts with this, then `w<writer> n<seq> t<nanos>`.
const NONCE_PREFIX: &str = "bench-stream";
/// The body of every note a writer creates or renames.
const NOTE_BODY: &str = "written by jenny-bench";
/// Streams opened at once while the subscribers connect, so a thousand handshakes do not
/// arrive in one burst.
const OPENING: usize = 64;
/// How long every subscriber has to open its stream and receive its first heartbeat.
const OPEN_TIMEOUT: Duration = Duration::from_secs(120);
/// After the writers stop, how long events may still arrive while some are missing…
const DRAIN_MAX: Duration = Duration::from_secs(10);
/// …and how long without a new one ends the wait early.
const DRAIN_IDLE: Duration = Duration::from_secs(2);
/// The highest delivery latency recorded exactly: a minute, in microseconds.
const MAX_LATENCY_US: u64 = 60_000_000;

/// What a write's note title says: who wrote it, and when it was sent, in nanoseconds
/// since the run's epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nonce {
    pub writer: usize,
    pub seq: u64,
    pub sent_ns: u64,
}

impl Nonce {
    /// The note title carrying this nonce.
    pub fn title(self) -> String {
        format!(
            "{NONCE_PREFIX} w{} n{} t{}",
            self.writer, self.seq, self.sent_ns
        )
    }

    /// The nonce a title carries; `None` for a title no writer of this harness sent.
    pub fn parse(title: &str) -> Option<Self> {
        let mut parts = title.strip_prefix(NONCE_PREFIX)?.split_whitespace();
        let mut field = |tag: char| parts.next()?.strip_prefix(tag)?.parse::<u64>().ok();
        let writer = usize::try_from(field('w')?).ok()?;
        let seq = field('n')?;
        let sent_ns = field('t')?;
        parts.next().is_none().then_some(Self {
            writer,
            seq,
            sent_ns,
        })
    }
}

/// The nonce of a stream event that a write of this scenario caused, or `None` for
/// anything else (another kind, another note, a reset).
///
/// SSE events are `{ "resource", "scopes", "occurred_at", "payload" }` under their
/// event name; a `note.created`'s payload has the note's `title`. WebSocket frames are
/// `{ "id", "event", "resource", … "data" }`. A `note.updated`'s payload (SSE) or data
/// (WebSocket) has the changes as a JSON Patch, with the new title as `replace` of
/// `/title`.
pub fn match_event(
    kind: Subscriber,
    name: &str,
    data: &Value,
    note: Option<&str>,
) -> Option<Nonce> {
    match kind {
        Subscriber::Sse => {
            if name != "note.created" {
                return None;
            }
            Nonce::parse(data["payload"]["title"].as_str()?)
        }
        Subscriber::SseNote | Subscriber::Ws => {
            if name != "note.updated" || data["resource"].as_str() != note {
                return None;
            }
            let payload = match kind {
                Subscriber::Ws => &data["data"],
                _ => &data["payload"],
            };
            payload["changes"]
                .as_array()?
                .iter()
                .find(|change| change["path"] == "/title" && change["op"] == "replace")
                .and_then(|change| Nonce::parse(change["value"].as_str()?))
        }
    }
}

/// One item of a Server-Sent Events stream.
#[derive(Debug, PartialEq, Eq)]
pub enum SseItem {
    /// A comment line: the server's heartbeat.
    Comment,
    /// An event: its name (`message` without an `event:` line) and its data lines, joined.
    Event { name: String, data: String },
}

/// Server-Sent Events, parsed as the bytes arrive, in whatever chunks.
#[derive(Default)]
pub struct SseParser {
    buffer: BytesMut,
    name: Option<String>,
    data: Option<String>,
}

impl SseParser {
    /// Add bytes; every item they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseItem> {
        self.buffer.extend_from_slice(chunk);
        let mut items = Vec::new();
        while let Some(end) = self.buffer.iter().position(|&b| b == b'\n') {
            let line = self.buffer.split_to(end + 1);
            let line = String::from_utf8_lossy(&line[..end]);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                if let Some(data) = self.data.take() {
                    let name = self.name.take().unwrap_or_else(|| "message".into());
                    items.push(SseItem::Event { name, data });
                }
                self.name = None;
            } else if line.starts_with(':') {
                items.push(SseItem::Comment);
            } else {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => self.name = Some(value.to_string()),
                    "data" => match &mut self.data {
                        Some(data) => {
                            data.push('\n');
                            data.push_str(value);
                        }
                        None => self.data = Some(value.to_string()),
                    },
                    _ => {}
                }
            }
        }
        items
    }
}

/// How a subscriber's stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Still open when the harness stopped it: the only good end.
    Stopped,
    /// The server closed a WebSocket with 1013: its feed fell behind (`Lagged`).
    Lagged,
    /// The server ended the stream otherwise: an SSE body that ended (which says no
    /// reason, so a `Lagged` there counts here), another WebSocket close code.
    Dropped,
    /// The connection broke: a read error, a reset.
    Disconnected,
}

/// Delivery latencies, in histograms shared by the subscribers a few at a time: one per
/// subscriber would hold a thousand of them.
pub struct Deliveries {
    shards: Vec<Mutex<Histogram<u64>>>,
    /// Events of measured writes delivered so far, over every subscriber.
    delivered: AtomicU64,
}

impl Deliveries {
    pub fn new(shards: usize) -> Self {
        let shards = (0..shards.max(1))
            .map(|_| {
                Mutex::new(
                    Histogram::new_with_bounds(1, MAX_LATENCY_US, 3)
                        .expect("valid histogram bounds"),
                )
            })
            .collect();
        Self {
            shards,
            delivered: AtomicU64::new(0),
        }
    }

    /// Subscriber `subscriber` received a measured write's event `latency` after it was
    /// sent.
    pub fn record(&self, subscriber: usize, latency: Duration) {
        let us = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
        self.shards[subscriber % self.shards.len()]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .saturating_record(us.clamp(1, MAX_LATENCY_US));
        self.delivered.fetch_add(1, Ordering::Relaxed);
    }

    pub fn delivered(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }

    /// The percentiles of every delivery recorded.
    pub fn latency(&self) -> Latency {
        let mut total = Histogram::<u64>::new_with_bounds(1, MAX_LATENCY_US, 3)
            .expect("valid histogram bounds");
        for shard in &self.shards {
            let shard = shard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            total.add(&*shard).expect("histograms of the same bounds");
        }
        if total.is_empty() {
            return Latency {
                p50: 0,
                p90: 0,
                p99: 0,
                p99_9: 0,
                max: 0,
            };
        }
        Latency {
            p50: total.value_at_quantile(0.50),
            p90: total.value_at_quantile(0.90),
            p99: total.value_at_quantile(0.99),
            p99_9: total.value_at_quantile(0.999),
            max: total.max(),
        }
    }
}

/// The run's one clock, and the measured window on it.
#[derive(Clone, Copy)]
pub struct Clock {
    epoch: Instant,
    measure_from: Instant,
    until: Instant,
}

impl Clock {
    fn nanos(&self, at: Instant) -> u64 {
        u64::try_from(at.duration_since(self.epoch).as_nanos()).unwrap_or(u64::MAX)
    }

    /// When a write with this nonce was sent, if in the measured window.
    fn measured(&self, nonce: Nonce) -> Option<Instant> {
        let sent = self.epoch + Duration::from_nanos(nonce.sent_ns);
        (sent >= self.measure_from && sent < self.until).then_some(sent)
    }
}

/// A streams scenario's numbers beyond the writers' own (`Summary`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamsSummary {
    pub subscribers: usize,
    pub writers: usize,
    /// Events the subscribers should have received: each successful write sent in the
    /// measured window, once per subscriber.
    pub expected: u64,
    /// Events of those writes the subscribers received.
    pub delivered: u64,
    /// Write → delivery, in µs.
    pub delivery_us: Latency,
    /// Streams the server closed as fallen behind (WebSocket 1013).
    pub lagged: u64,
    /// Streams the server ended otherwise (any SSE end, another WebSocket close).
    pub dropped: u64,
    /// Streams whose connection broke.
    pub disconnects: u64,
    /// Writes refused with 409 because another writer saved the note first (WebSocket
    /// scenarios, where every writer renames one note); retried, never errors.
    pub conflicts: u64,
}

impl StreamsSummary {
    /// The share of expected events delivered, in percent; 100 when none were expected.
    pub fn delivered_percent(&self) -> f64 {
        if self.expected == 0 {
            100.0
        } else {
            self.delivered as f64 / self.expected as f64 * 100.0
        }
    }

    /// Streams that ended before the harness stopped them.
    pub fn ended_early(&self) -> u64 {
        self.lagged + self.dropped + self.disconnects
    }
}

/// What each subscriber needs to open its stream.
struct Target {
    addr: SocketAddr,
    authorization: HeaderValue,
    kind: Subscriber,
    /// The note a subscriber follows (`sse-note`, `ws`).
    note: Option<String>,
}

/// One subscriber: open, report when receiving (`ready`), then record every measured
/// write's event until `stop`. Returns how its stream ended.
async fn subscribe(
    index: usize,
    target: Arc<Target>,
    opening: Arc<Semaphore>,
    ready: tokio::sync::mpsc::Sender<anyhow::Result<()>>,
    clock: watch::Receiver<Option<Clock>>,
    deliveries: Arc<Deliveries>,
    stop: watch::Receiver<bool>,
) -> End {
    match target.kind {
        Subscriber::Sse | Subscriber::SseNote => {
            sse(index, &target, opening, ready, clock, &deliveries, stop).await
        }
        Subscriber::Ws => ws(index, &target, opening, ready, clock, &deliveries, stop).await,
    }
}

/// A delivery: record it when its write is measured.
fn deliver(
    index: usize,
    kind: Subscriber,
    name: &str,
    data: &Value,
    note: Option<&str>,
    clock: &watch::Receiver<Option<Clock>>,
    deliveries: &Deliveries,
) {
    let received = Instant::now();
    let Some(nonce) = match_event(kind, name, data, note) else {
        return;
    };
    let Some(clock) = *clock.borrow() else {
        return;
    };
    if let Some(sent) = clock.measured(nonce) {
        deliveries.record(index, received.saturating_duration_since(sent));
    }
}

async fn sse(
    index: usize,
    target: &Target,
    opening: Arc<Semaphore>,
    ready: tokio::sync::mpsc::Sender<anyhow::Result<()>>,
    clock: watch::Receiver<Option<Clock>>,
    deliveries: &Deliveries,
    mut stop: watch::Receiver<bool>,
) -> End {
    let note = target.note.as_deref();
    let opened = async {
        let _permit = opening.acquire().await?;
        let uri = match target.kind {
            Subscriber::SseNote => format!(
                "/api/notes/{}/events",
                note.context("a note's SSE subscriber needs a note")?
            ),
            _ => "/api/notes/events?scope=notes".to_string(),
        };
        let stream = TcpStream::connect(target.addr).await?;
        stream.set_nodelay(true)?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(HOST, target.addr.to_string())
            .header(ACCEPT, "text/event-stream")
            .header(AUTHORIZATION, target.authorization.clone())
            .body(Empty::<Bytes>::new())?;
        let response = sender.send_request(request).await?;
        if response.status() != StatusCode::OK {
            let status = response.status();
            let body = response.into_body().collect().await?.to_bytes();
            bail!(
                "opening the SSE stream answered {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        // Keep the sender: dropping it would close the connection.
        anyhow::Ok((sender, response.into_body()))
    };
    let (_sender, mut body) = match opened.await {
        Ok(opened) => opened,
        Err(error) => {
            let _ = ready.send(Err(error)).await;
            return End::Disconnected;
        }
    };
    let mut parser = SseParser::default();
    let mut receiving = false;
    loop {
        let frame = tokio::select! {
            biased;
            () = stopped(&mut stop) => return End::Stopped,
            frame = body.frame() => frame,
        };
        let data = match frame {
            None => {
                return if receiving {
                    End::Dropped
                } else {
                    fail(&ready, "the SSE stream ended before its first heartbeat").await
                };
            }
            Some(Err(_)) => {
                return if receiving {
                    End::Disconnected
                } else {
                    fail(&ready, "the SSE stream broke before its first heartbeat").await
                };
            }
            Some(Ok(frame)) => match frame.into_data() {
                Ok(data) => data,
                Err(_) => continue,
            },
        };
        for item in parser.push(data.chunk()) {
            if !receiving {
                // The heartbeat, or an event: either way, the stream is receiving.
                receiving = true;
                let _ = ready.send(Ok(())).await;
            }
            if let SseItem::Event { name, data } = item
                && let Ok(data) = serde_json::from_str::<Value>(&data)
            {
                deliver(index, target.kind, &name, &data, note, &clock, deliveries);
            }
        }
    }
}

async fn ws(
    index: usize,
    target: &Target,
    opening: Arc<Semaphore>,
    ready: tokio::sync::mpsc::Sender<anyhow::Result<()>>,
    clock: watch::Receiver<Option<Clock>>,
    deliveries: &Deliveries,
    mut stop: watch::Receiver<bool>,
) -> End {
    let note = target.note.as_deref();
    let opened = async {
        let _permit = opening.acquire().await?;
        let note = note.context("a WebSocket subscriber needs a note")?;
        let mut request =
            format!("ws://{}/api/notes/{note}/socket", target.addr).into_client_request()?;
        let headers = request.headers_mut();
        headers.insert(AUTHORIZATION, target.authorization.clone());
        headers.insert(
            "sec-websocket-protocol",
            HeaderValue::from_static("jenny.json"),
        );
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .context("opening the WebSocket")?;
        anyhow::Ok(socket)
    };
    let mut socket = match opened.await {
        Ok(socket) => socket,
        Err(error) => {
            let _ = ready.send(Err(error)).await;
            return End::Disconnected;
        }
    };
    let mut receiving = false;
    loop {
        let message = tokio::select! {
            biased;
            () = stopped(&mut stop) => {
                let _ = socket.close(None).await;
                return End::Stopped;
            }
            message = socket.next() => message,
        };
        let message = match message {
            None => {
                return if receiving {
                    End::Dropped
                } else {
                    fail(&ready, "the WebSocket ended before its first ping").await
                };
            }
            Some(Err(_)) => {
                return if receiving {
                    End::Disconnected
                } else {
                    fail(&ready, "the WebSocket broke before its first ping").await
                };
            }
            Some(Ok(message)) => message,
        };
        if !receiving {
            // A ping (the heartbeat; tungstenite answers it) or a frame: receiving.
            receiving = true;
            let _ = ready.send(Ok(())).await;
        }
        match message {
            Message::Text(text) => {
                if let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) {
                    let name = frame["event"].as_str().unwrap_or_default().to_string();
                    deliver(index, target.kind, &name, &frame, note, &clock, deliveries);
                }
            }
            Message::Close(frame) => {
                return match frame.map(|frame| frame.code) {
                    Some(CloseCode::Again) => End::Lagged,
                    _ => End::Dropped,
                };
            }
            _ => {}
        }
    }
}

/// Resolves once the harness stops the subscribers (or is gone). The `Ref` `wait_for`
/// returns is not `Send`, so it must not live in the caller's `select!`.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Report a stream that never got to receiving, and end it.
async fn fail(ready: &tokio::sync::mpsc::Sender<anyhow::Result<()>>, why: &str) -> End {
    let _ = ready.send(Err(anyhow::anyhow!(why.to_string()))).await;
    End::Disconnected
}

/// One writer's loop: until `until`, write a note title carrying a fresh nonce; record
/// the writes that started at or after `measure_from`, and count each successful one's
/// expected event.
struct Writer {
    index: usize,
    connection: Connection,
    /// The note to rename (`sse-note`, `ws`); without one, each write creates a note.
    note: Option<String>,
}

struct Written {
    recorder: Recorder,
    /// Successful writes sent in the measured window.
    measured_ok: u64,
    conflicts: u64,
}

impl Writer {
    async fn run(mut self, clock: Clock) -> Written {
        let mut written = Written {
            recorder: Recorder::default(),
            measured_ok: 0,
            conflicts: 0,
        };
        let mut seq = 0u64;
        loop {
            let started = Instant::now();
            if started >= clock.until {
                break;
            }
            let nonce = Nonce {
                writer: self.index,
                seq,
                sent_ns: clock.nanos(started),
            };
            seq += 1;
            let body = Body::json(&json!({ "title": nonce.title(), "body": NOTE_BODY }));
            let response = match &self.note {
                Some(note) => {
                    self.connection
                        .send(Method::PUT, &format!("/api/notes/{note}"), Some(body), None)
                        .await
                }
                _ => {
                    self.connection
                        .send(Method::POST, "/api/notes", Some(body), None)
                        .await
                }
            };
            let measured = started >= clock.measure_from;
            let outcome = match &response {
                Ok(response) if response.status == StatusCode::CONFLICT => {
                    // Another writer saved the note in between: no event, and no error.
                    if measured {
                        written.conflicts += 1;
                    }
                    continue;
                }
                Ok(response) if response.status.is_success() => Outcome::Ok,
                Ok(response) => Outcome::Status(response.status.as_u16()),
                Err(_) => Outcome::Transport,
            };
            if measured {
                if outcome == Outcome::Ok {
                    written.measured_ok += 1;
                }
                written.recorder.record(started.elapsed(), outcome);
            }
        }
        written
    }
}

/// Run a streams scenario against the service at `addr`, every request carrying the
/// `Writer` key `api_key`: open the subscribers, wait until every one is receiving,
/// run the writers, wait for the stragglers, then close everything.
pub async fn run(
    addr: SocketAddr,
    api_key: &str,
    streams: Streams,
    writers: usize,
    load: Load,
) -> anyhow::Result<(Summary, StreamsSummary)> {
    let writers = writers.max(1);
    let subscribers = streams.subscribers.max(1);
    // A note's SSE stream and a WebSocket follow one note, created first.
    let note = if streams.kind.follows_note() {
        let mut connection = Connection::new(addr, Some(api_key))?;
        let created = connection
            .send(
                Method::POST,
                "/api/notes",
                Some(Body::json(
                    &json!({ "title": "followed", "body": NOTE_BODY }),
                )),
                None,
            )
            .await?;
        if created.status != StatusCode::CREATED {
            bail!(
                "creating the followed note answered {}: {}",
                created.status,
                String::from_utf8_lossy(&created.body)
            );
        }
        let created: Value = serde_json::from_slice(&created.body)?;
        Some(
            created["id"]
                .as_str()
                .context("a created note's body has no id")?
                .to_string(),
        )
    } else {
        None
    };
    let target = Arc::new(Target {
        addr,
        authorization: HeaderValue::from_str(&format!("ApiKey {api_key}"))
            .context("the API key is not a header value")?,
        kind: streams.kind,
        note: note.clone(),
    });

    let shards = std::thread::available_parallelism().map_or(4, |n| n.get() * 2);
    let deliveries = Arc::new(Deliveries::new(shards));
    let opening = Arc::new(Semaphore::new(OPENING));
    let (clock_tx, clock_rx) = watch::channel(None::<Clock>);
    let (stop_tx, stop_rx) = watch::channel(false);
    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel(subscribers);
    // A JoinSet, so a scenario that is cancelled closes every stream with it.
    let mut subscribing = JoinSet::new();
    for index in 0..subscribers {
        subscribing.spawn(subscribe(
            index,
            target.clone(),
            opening.clone(),
            ready_tx.clone(),
            clock_rx.clone(),
            deliveries.clone(),
            stop_rx.clone(),
        ));
    }
    drop(ready_tx);
    let all_ready = async {
        for _ in 0..subscribers {
            match ready_rx.recv().await {
                Some(Ok(())) => {}
                Some(Err(error)) => return Err(error.context("a subscriber did not open")),
                None => bail!("the subscribers ended before opening"),
            }
        }
        Ok(())
    };
    timeout(OPEN_TIMEOUT, all_ready).await.map_err(|_| {
        anyhow::anyhow!(
            "the {subscribers} subscribers were not all receiving within {OPEN_TIMEOUT:?}"
        )
    })??;

    let now = Instant::now();
    let measure_from = now + load.warmup;
    let clock = Clock {
        epoch: now,
        measure_from,
        until: measure_from + load.duration,
    };
    clock_tx.send_replace(Some(clock));

    let mut writing = JoinSet::new();
    for index in 0..writers {
        let writer = Writer {
            index,
            connection: Connection::new(addr, Some(api_key))?,
            note: note.clone(),
        };
        writing.spawn(writer.run(clock));
    }
    let mut writes = Recorder::default();
    let (mut measured_ok, mut conflicts) = (0, 0);
    for written in writing.join_all().await {
        writes.merge(&written.recorder);
        measured_ok += written.measured_ok;
        conflicts += written.conflicts;
    }
    let expected = measured_ok * subscribers as u64;

    // Events still in flight: wait while they keep coming, until all are in.
    let drain_until = Instant::now() + DRAIN_MAX;
    let mut last = (deliveries.delivered(), Instant::now());
    while deliveries.delivered() < expected && Instant::now() < drain_until {
        sleep(Duration::from_millis(50)).await;
        let delivered = deliveries.delivered();
        if delivered != last.0 {
            last = (delivered, Instant::now());
        } else if last.1.elapsed() >= DRAIN_IDLE {
            break;
        }
    }
    stop_tx.send_replace(true);
    let (mut lagged, mut dropped, mut disconnects) = (0, 0, 0);
    for end in subscribing.join_all().await {
        match end {
            End::Stopped => {}
            End::Lagged => lagged += 1,
            End::Dropped => dropped += 1,
            End::Disconnected => disconnects += 1,
        }
    }
    let streams = StreamsSummary {
        subscribers,
        writers,
        expected,
        delivered: deliveries.delivered(),
        delivery_us: deliveries.latency(),
        lagged,
        dropped,
        disconnects,
        conflicts,
    };
    Ok((writes.summary(load.duration), streams))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nats_config_names_the_stream_the_harness_makes() {
        let config =
            std::fs::read_to_string(crate::service::config_dir().join("streams-nats.yaml"))
                .unwrap();
        assert!(
            config.contains(&format!("source: {{ nats: {{ stream: {NATS_STREAM} }} }}")),
            "{config}"
        );
    }

    #[test]
    fn a_nonce_round_trips_through_a_title_and_nothing_else_parses() {
        let nonce = Nonce {
            writer: 7,
            seq: 42,
            sent_ns: 1_234_567_890,
        };
        let title = nonce.title();
        assert_eq!(title, "bench-stream w7 n42 t1234567890");
        assert!(title.len() <= 120, "the example's longest title");
        assert_eq!(Nonce::parse(&title), Some(nonce));
        for other in [
            "followed",
            "bench 3",
            "bench-stream w7 n42",
            "bench-stream w7 n42 t1 extra",
            "bench-stream n42 w7 t1",
            "bench-stream wx n42 t1",
        ] {
            assert_eq!(Nonce::parse(other), None, "{other}");
        }
    }

    fn nonce() -> Nonce {
        Nonce {
            writer: 1,
            seq: 2,
            sent_ns: 3,
        }
    }

    #[test]
    fn an_sse_delivery_matches_a_created_notes_title() {
        let data = json!({
            "resource": "n1",
            "scopes": ["notes"],
            "occurred_at": "2026-12-12T00:00:00Z",
            "payload": { "id": "n1", "title": nonce().title() },
        });
        assert_eq!(
            match_event(Subscriber::Sse, "note.created", &data, None),
            Some(nonce())
        );
        // Another kind, or a title no writer sent, is not a delivery.
        assert_eq!(
            match_event(Subscriber::Sse, "note.updated", &data, None),
            None
        );
        let foreign = json!({ "payload": { "id": "n1", "title": "Shopping" } });
        assert_eq!(
            match_event(Subscriber::Sse, "note.created", &foreign, None),
            None
        );
        assert_eq!(
            match_event(Subscriber::Sse, "reset", &json!({}), None),
            None
        );
    }

    #[test]
    fn a_websocket_delivery_matches_a_rename_of_its_note() {
        let frame = json!({
            "id": "e1",
            "event": "note.updated",
            "resource": "n1",
            "scopes": ["notes"],
            "data": {
                "id": "n1",
                "version": 5,
                "changes": [
                    { "op": "replace", "path": "/body", "value": "x" },
                    { "op": "replace", "path": "/title", "value": nonce().title() },
                ],
            },
        });
        assert_eq!(
            match_event(Subscriber::Ws, "note.updated", &frame, Some("n1")),
            Some(nonce())
        );
        // Another note's, another kind, or a change that leaves the title alone is not.
        assert_eq!(
            match_event(Subscriber::Ws, "note.updated", &frame, Some("n2")),
            None
        );
        assert_eq!(
            match_event(Subscriber::Ws, "note.archived", &frame, Some("n1")),
            None
        );
        let body_only = json!({
            "resource": "n1",
            "data": { "changes": [{ "op": "replace", "path": "/body", "value": "x" }] },
        });
        assert_eq!(
            match_event(Subscriber::Ws, "note.updated", &body_only, Some("n1")),
            None
        );
    }

    #[test]
    fn a_note_sse_delivery_matches_a_rename_of_its_note() {
        let data = json!({
            "resource": "n1",
            "scopes": ["notes"],
            "occurred_at": "2026-12-12T00:00:00Z",
            "payload": {
                "id": "n1",
                "version": 5,
                "changes": [{ "op": "replace", "path": "/title", "value": nonce().title() }],
            },
        });
        assert_eq!(
            match_event(Subscriber::SseNote, "note.updated", &data, Some("n1")),
            Some(nonce())
        );
        // Another note's, another kind, or the WebSocket frame's `data` is not.
        assert_eq!(
            match_event(Subscriber::SseNote, "note.updated", &data, Some("n2")),
            None
        );
        assert_eq!(
            match_event(Subscriber::SseNote, "note.created", &data, Some("n1")),
            None
        );
        let ws_shaped = json!({ "resource": "n1", "data": data["payload"].clone() });
        assert_eq!(
            match_event(Subscriber::SseNote, "note.updated", &ws_shaped, Some("n1")),
            None
        );
    }

    #[test]
    fn sse_is_parsed_across_chunks_with_comments_and_multiline_data() {
        let mut parser = SseParser::default();
        assert_eq!(parser.push(b":\n\n"), [SseItem::Comment]);
        assert_eq!(parser.push(b"id: 1\nevent: note.cr"), []);
        assert_eq!(
            parser.push(b"eated\ndata: {\"a\":\ndata: 1}\n\r\n"),
            [SseItem::Event {
                name: "note.created".into(),
                data: "{\"a\":\n1}".into()
            }]
        );
        // Without an `event:` line it is a `message`; a block without data is no event.
        assert_eq!(
            parser.push(b"data:x\n\nevent: lonely\n\n"),
            [SseItem::Event {
                name: "message".into(),
                data: "x".into()
            }]
        );
        assert_eq!(
            parser.push(b"data: y\n\n"),
            [SseItem::Event {
                name: "message".into(),
                data: "y".into()
            }]
        );
    }

    fn clock() -> Clock {
        let epoch = Instant::now();
        Clock {
            epoch,
            measure_from: epoch + Duration::from_secs(1),
            until: epoch + Duration::from_secs(3),
        }
    }

    #[test]
    fn only_writes_sent_in_the_window_are_measured() {
        let clock = clock();
        let at = |ms: u64| Nonce {
            writer: 0,
            seq: 0,
            sent_ns: ms * 1_000_000,
        };
        assert_eq!(clock.measured(at(999)), None, "warm-up");
        assert_eq!(
            clock.measured(at(1000)),
            Some(clock.epoch + Duration::from_secs(1))
        );
        assert!(clock.measured(at(2999)).is_some());
        assert_eq!(clock.measured(at(3000)), None, "after the window");
        assert_eq!(
            clock.nanos(clock.epoch + Duration::from_millis(5)),
            5_000_000
        );
    }

    /// Within the histogram's three significant digits.
    fn close(actual: u64, expected: u64) -> bool {
        actual.abs_diff(expected) <= expected / 500 + 1
    }

    #[test]
    fn deliveries_from_every_subscriber_make_one_distribution() {
        let deliveries = Deliveries::new(3);
        // 1..=1000 µs, spread over ten subscribers and so over every shard.
        for us in 1..=1000u64 {
            deliveries.record(us as usize % 10, Duration::from_micros(us));
        }
        assert_eq!(deliveries.delivered(), 1000);
        let latency = deliveries.latency();
        assert!(close(latency.p50, 500), "{latency:?}");
        assert!(close(latency.p90, 900), "{latency:?}");
        assert!(close(latency.p99, 990), "{latency:?}");
        assert!(close(latency.max, 1000), "{latency:?}");
        // Past a minute is clamped, not lost.
        deliveries.record(0, Duration::from_secs(120));
        assert!(close(deliveries.latency().max, MAX_LATENCY_US));
        assert_eq!(Deliveries::new(0).latency().max, 0);
    }

    #[test]
    fn the_share_delivered_and_the_early_ends_add_up() {
        let summary = StreamsSummary {
            subscribers: 10,
            writers: 8,
            expected: 200,
            delivered: 150,
            delivery_us: Deliveries::new(1).latency(),
            lagged: 1,
            dropped: 2,
            disconnects: 3,
            conflicts: 4,
        };
        assert_eq!(summary.delivered_percent(), 75.0);
        assert_eq!(summary.ended_early(), 6);
        let none = StreamsSummary {
            expected: 0,
            delivered: 0,
            ..summary
        };
        assert_eq!(none.delivered_percent(), 100.0);
    }
}
