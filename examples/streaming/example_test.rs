//! End-to-end, against a real NATS: two [`build`](crate::build)s, the composition root
//! `main` serves, as two replicas on one NATS, with clients over SSE, WebSocket and gRPC.
//!
//! The NATS must require authentication, since the stream source refuses one that does
//! not (ADR-022): `JENNY__MESSAGING__NATS__URL`, with the rest of `messaging.nats` from
//! the environment too (`JENNY__MESSAGING__NATS__AUTH__USER`, …), or else the
//! mutual-TLS NATS `just test-nats` and CI start for every TLS test,
//! `JENNY_TEST_NATS_TLS_URL` with its certificates in `JENNY_TEST_NATS_TLS_DIR`. With
//! neither it prints "skipping" and passes, except under `CI`, where it fails.
//!
//! Each test uses a namespace and a JetStream stream of its own, and removes the stream
//! and the cards' bucket at the end.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use jenny::grpc::streams::{
    Change, StreamEvent, Subscribe, WatchRequest, change, stream_event, to_json,
};
use jenny::messaging::async_nats;
use jenny::server::keys::{Command, KeysCommand, MintArgs};
use jenny::server::{ConfigSource, JennyServer, ServerArgs, ServerHandle};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use uuid::Uuid;

/// How long a test waits for anything that should arrive.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long a test watches for something that must not arrive.
const QUIET: Duration = Duration::from_millis(1500);

// --- the NATS, the run and the replicas ---------------------------------------------

/// Where the NATS is, and with which client certificate when it is the TLS one.
struct NatsServer {
    url: String,
    tls: Option<PathBuf>,
}

fn nats_server() -> Option<NatsServer> {
    if let Ok(url) = std::env::var("JENNY__MESSAGING__NATS__URL") {
        return Some(NatsServer { url, tls: None });
    }
    if let (Ok(url), Ok(dir)) = (
        std::env::var("JENNY_TEST_NATS_TLS_URL"),
        std::env::var("JENNY_TEST_NATS_TLS_DIR"),
    ) {
        return Some(NatsServer {
            url,
            tls: Some(PathBuf::from(dir)),
        });
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY__MESSAGING__NATS__URL, or JENNY_TEST_NATS_TLS_URL and JENNY_TEST_NATS_TLS_DIR, \
         must be set in CI"
    );
    eprintln!(
        "skipping: neither JENNY__MESSAGING__NATS__URL nor JENNY_TEST_NATS_TLS_URL with \
         JENNY_TEST_NATS_TLS_DIR is set"
    );
    None
}

/// One test's configuration: the example's, with a namespace and a stream of its own, a
/// heartbeat of a second, at most three streams per principal, and no shutdown delay.
struct Run {
    args: ServerArgs,
}

impl Run {
    fn new(dir: &Path, nats: &NatsServer, stream: &str, namespace: &str) -> Self {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let tls = match &nats.tls {
            Some(certs) => format!(
                "    tls:\n      ca: {}\n      cert: {}\n      key: {}\n",
                certs.join("ca.crt").display(),
                certs.join("client-a.crt").display(),
                certs.join("client-a.key").display(),
            ),
            None => String::new(),
        };
        let config = dir.join("config.yaml");
        std::fs::write(
            &config,
            format!(
                "service_name: streaming\n\
                 server:\n  shutdown_delay_seconds: 0\n  streams:\n    \
                 source: {{ nats: {{ stream: {stream} }} }}\n    heartbeat_seconds: 1\n    \
                 max_per_principal: 3\n\
                 messaging:\n  namespace: {namespace}\n  nats:\n    url: {url}\n{tls}\
                 security:\n  signed_keys:\n    keys:\n      - kid: example-1\n        \
                 path: {root}/docs/data/test-keys/ed25519.pem\n  \
                 policies:\n    files: [{root}/examples/streaming/policies/]\n",
                url = nats.url,
            ),
        )
        .unwrap();
        Self {
            args: ServerArgs {
                address: Some("127.0.0.1:0".to_string()),
                config_path: Some(config.display().to_string()),
                ..Default::default()
            },
        }
    }

    /// A server from this configuration. `from_config` rather than `from_parsed_args`:
    /// no telemetry, which a process installs once and two replicas would both try to.
    fn server(&self) -> JennyServer {
        let source = ConfigSource::load(&self.args).unwrap();
        let config = source.server_config(&self.args).unwrap();
        JennyServer::from_config(config, source, jenny::service!()).unwrap()
    }

    /// A key for `owner` in `role`, minted offline as `streaming keys mint` would.
    fn key(&self, owner: &str, role: &str, expires: Duration) -> String {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.to_string(),
            scopes: vec![],
            actions: vec![],
            expires,
            attributes: vec![("roles".to_string(), json!([role]))],
        }));
        jenny::server::keys::run(&mint, &self.args, &jenny::service!())
            .unwrap()
            .trim()
            .to_string()
    }

    async fn replica(&self) -> Replica {
        let parts = crate::build(self.server()).unwrap().bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        Replica {
            addr,
            base: format!("http://{addr}"),
            client: Client::new(),
            handle,
            serving,
        }
    }
}

/// Run `test` with a namespace and a JetStream stream of its own, then remove the stream
/// and the cards' bucket, whether or not it panicked.
async fn on_nats<F, Fut>(test: F)
where
    F: FnOnce(Arc<Run>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(nats) = nats_server() else { return };
    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    let stream = format!("BOARD{}", suffix.to_uppercase());
    let namespace = format!("board{suffix}");
    let dir = std::env::temp_dir().join(format!("streaming-{suffix}"));
    std::fs::create_dir_all(&dir).unwrap();
    let run = Arc::new(Run::new(&dir, &nats, &stream, &namespace));

    // The stream the gateways publish to, made as an operator would, over a connection
    // with the service's own settings.
    let mut admin = run.server();
    let client = admin.nats().unwrap().client().await.unwrap();
    let jetstream = async_nats::jetstream::new(client);
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: stream.clone(),
            subjects: vec![format!("{stream}.>")],
            max_age: Duration::from_secs(600),
            ..Default::default()
        })
        .await
        .unwrap();

    let outcome = tokio::spawn(test(run)).await;

    if let Err(e) = jetstream.delete_stream(&stream).await {
        eprintln!("could not delete the stream `{stream}`: {e}");
    }
    let bucket = format!("{namespace}-card");
    if let Err(e) = jetstream.delete_key_value(&bucket).await {
        eprintln!("could not delete the bucket `{bucket}`: {e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
}

struct Replica {
    addr: std::net::SocketAddr,
    base: String,
    client: Client,
    handle: ServerHandle,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Replica {
    async fn stop(self) {
        self.handle.shutdown();
        self.serving.await.unwrap().unwrap();
    }

    fn request(&self, method: reqwest::Method, path: &str, key: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}/api{path}", self.base))
            .header("authorization", format!("ApiKey {key}"))
    }

    /// `POST /api/boards/{board}/cards`: the new card's id.
    async fn create(&self, key: &str, board: &str, title: &str) -> String {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/boards/{board}/cards"),
                key,
            )
            .json(&json!({ "title": title, "column": "todo" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        response.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `POST /api/cards/{card}/move`: the status.
    async fn move_card(&self, key: &str, card: &str, column: &str, position: u32) -> StatusCode {
        self.request(reqwest::Method::POST, &format!("/cards/{card}/move"), key)
            .json(&json!({ "column": column, "position": position }))
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn assign(&self, key: &str, card: &str, assignee: &str) {
        let response = self
            .request(
                reqwest::Method::PUT,
                &format!("/cards/{card}/assignee"),
                key,
            )
            .json(&json!({ "assignee": assignee }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// `GET /api{path}`: the body, and the `ETag` unquoted.
    async fn read(&self, key: &str, path: &str) -> (Value, Option<String>) {
        let response = self
            .request(reqwest::Method::GET, path, key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let etag = response
            .headers()
            .get("etag")
            .map(|tag| tag.to_str().unwrap().trim_matches('"').to_string());
        (response.json().await.unwrap(), etag)
    }

    /// An SSE stream, `Last-Event-ID` when given.
    async fn sse(&self, key: &str, path: &str, last_event_id: Option<&str>) -> reqwest::Response {
        let mut request = self
            .request(reqwest::Method::GET, path, key)
            .header("accept", "text/event-stream");
        if let Some(id) = last_event_id {
            request = request.header("last-event-id", id);
        }
        request.send().await.unwrap()
    }

    async fn sse_ok(&self, key: &str, path: &str) -> Sse {
        let response = self.sse(key, path, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        Sse::new(response)
    }

    /// The board's WebSocket, or the handshake's refusal status.
    async fn socket(&self, key: &str, board: &str) -> Result<Socket, StatusCode> {
        let mut request = format!("ws://{}/api/boards/{board}/ws", self.addr)
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("authorization", format!("ApiKey {key}").parse().unwrap());
        headers.insert("sec-websocket-protocol", "jenny.json".parse().unwrap());
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(Socket::new(socket)),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status()),
            Err(other) => panic!("the handshake failed: {other}"),
        }
    }

    async fn grpc(&self, key: &str) -> grpc_client::Boards {
        grpc_client::Boards::connect(self.addr, key).await
    }
}

// --- clients ------------------------------------------------------------------------

/// An SSE client: one response, read frame by frame.
struct Sse {
    response: reqwest::Response,
    buffer: String,
}

/// One SSE event.
#[derive(Debug)]
struct Frame {
    id: Option<String>,
    event: String,
    data: Value,
}

/// What the next read of a stream gave.
#[derive(Debug)]
enum Read {
    Frame(Frame),
    Heartbeat,
    Ended,
}

impl Sse {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: String::new(),
        }
    }

    /// The next event or heartbeat, or the end of the stream; `None` after `wait`.
    async fn read(&mut self, wait: Duration) -> Option<Read> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let field = |name: &str| {
                    block
                        .lines()
                        .find_map(|line| line.strip_prefix(&format!("{name}:")))
                        .map(|value| value.trim_start().to_string())
                };
                return Some(match field("event") {
                    Some(event) => Read::Frame(Frame {
                        id: field("id"),
                        event,
                        data: serde_json::from_str(&field("data").unwrap_or_default())
                            .unwrap_or(Value::Null),
                    }),
                    None => Read::Heartbeat,
                });
            }
            match tokio::time::timeout_at(deadline, self.response.chunk()).await {
                Err(_) => return None,
                Ok(Ok(Some(chunk))) => self.buffer.push_str(std::str::from_utf8(&chunk).unwrap()),
                Ok(Ok(None) | Err(_)) => return Some(Read::Ended),
            }
        }
    }

    /// The next event, heartbeats skipped.
    async fn next(&mut self) -> Frame {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.read(left).await {
                Some(Read::Frame(frame)) => return frame,
                Some(Read::Heartbeat) => {}
                other => panic!("expected an event within {PATIENCE:?}, got {other:?}"),
            }
        }
    }

    /// The next `event` about `card`, skipping others of the warm-up.
    async fn next_about(&mut self, event: &str, card: &str) -> Frame {
        loop {
            let frame = self.next().await;
            if frame.event == event && frame.data["payload"]["card"] == card {
                return frame;
            }
        }
    }

    /// No event for [`QUIET`]: heartbeats only.
    async fn quiet(&mut self) {
        let deadline = Instant::now() + QUIET;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.read(left).await {
                None => return,
                Some(Read::Heartbeat) => {}
                Some(other) => panic!("expected nothing, got {other:?}"),
            }
        }
    }

    /// The stream ends within [`PATIENCE`]; events before that are skipped.
    async fn ends(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.read(left).await {
                Some(Read::Ended) => return,
                Some(_) => {}
                None => panic!("the stream did not end within {PATIENCE:?}"),
            }
        }
    }
}

/// A WebSocket client. Its frames are read on a task of their own, which also answers
/// the server's pings: a client that reads nothing for two heartbeats is dropped.
struct Socket {
    send: futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    frames: tokio::sync::mpsc::UnboundedReceiver<Value>,
}

impl Socket {
    fn new(
        socket: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Self {
        let (send, mut receive) = socket.split();
        let (tx, frames) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(frame) = receive.next().await {
                let value = match frame {
                    Ok(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
                    Ok(Message::Close(frame)) => {
                        json!({ "closed": frame.map(|f| u16::from(f.code)) })
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Self { send, frames }
    }

    async fn send(&mut self, message: Value) {
        self.send
            .send(Message::text(message.to_string()))
            .await
            .unwrap();
    }

    /// The next frame as JSON, or `{ "closed": <code> }`.
    async fn next(&mut self) -> Value {
        tokio::time::timeout(PATIENCE, self.frames.recv())
            .await
            .expect("a frame in time")
            .expect("the socket is open")
    }

    /// The next `event` frame about `card`, skipping others of the warm-up.
    async fn next_about(&mut self, event: &str, card: &str) -> Value {
        loop {
            let frame = self.next().await;
            if frame["event"] == event && frame["data"]["card"] == card {
                return frame;
            }
        }
    }
}

/// A gRPC client over one h2c connection: tonic's client with `tonic-prost`'s codec over
/// jenny's stream messages, no generated code (ADR-021).
mod grpc_client {
    #[derive(Clone)]
    struct H2(hyper::client::conn::http2::SendRequest<tonic::body::Body>);

    impl tower::Service<http::Request<tonic::body::Body>> for H2 {
        type Response = http::Response<hyper::body::Incoming>;
        type Error = hyper::Error;
        type Future =
            std::pin::Pin<Box<dyn Future<Output = Result<Self::Response, hyper::Error>> + Send>>;

        fn poll_ready(
            &mut self,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), hyper::Error>> {
            self.0.poll_ready(cx)
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let mut sender = self.0.clone();
            Box::pin(async move { sender.send_request(request).await })
        }
    }

    pub struct Boards {
        client: tonic::client::Grpc<H2>,
        key: String,
    }

    impl Boards {
        pub async fn connect(addr: std::net::SocketAddr, key: &str) -> Self {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (sender, connection) = hyper::client::conn::http2::handshake(
                hyper_util::rt::TokioExecutor::new(),
                hyper_util::rt::TokioIo::new(tcp),
            )
            .await
            .unwrap();
            tokio::spawn(connection);
            Self {
                client: tonic::client::Grpc::with_origin(
                    H2(sender),
                    "http://localhost".parse().unwrap(),
                ),
                key: format!("ApiKey {key}"),
            }
        }

        /// A server-streaming method's responses.
        pub async fn stream<Req, Resp>(
            &mut self,
            method: &'static str,
            message: Req,
        ) -> Result<tonic::Streaming<Resp>, tonic::Status>
        where
            Req: jenny::proto::Message + Send + Sync + 'static,
            Resp: jenny::proto::Message + Default + Send + Sync + 'static,
        {
            let mut request = tonic::Request::new(message);
            request
                .metadata_mut()
                .insert("authorization", self.key.parse().unwrap());
            self.client.ready().await.unwrap();
            self.client
                .server_streaming(
                    request,
                    http::uri::PathAndQuery::from_static(method),
                    tonic_prost::ProstCodec::default(),
                )
                .await
                .map(tonic::Response::into_inner)
        }
    }
}

/// `boards.v1.Boards/Watch` on `board`.
async fn watch(grpc: &mut grpc_client::Boards, board: &str) -> tonic::Streaming<StreamEvent> {
    grpc.stream(
        "/boards.v1.Boards/Watch",
        Subscribe {
            resource: board.to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// The next gRPC event `name` about `card`, skipping others of the warm-up.
async fn next_grpc_about(
    events: &mut tonic::Streaming<StreamEvent>,
    name: &str,
    card: &str,
) -> jenny::grpc::streams::Event {
    loop {
        let message = tokio::time::timeout(PATIENCE, events.message())
            .await
            .expect("a message in time")
            .unwrap()
            .expect("the stream is open");
        if let Some(stream_event::Kind::Event(event)) = message.kind
            && event.name == name
            && to_json(event.payload.as_ref().unwrap())["card"] == card
        {
            return event;
        }
    }
}

/// Changes through `writer` until `stream` shows one: the stream's NATS subscriptions
/// are made when it opens, and this proves the other replica's events reach them.
async fn warm_up(writer: &Replica, key: &str, board: &str, stream: &mut Sse) -> String {
    for attempt in 0..5 {
        let card = writer
            .create(key, board, &format!("warm-up {attempt}"))
            .await;
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match stream.read(left).await {
                Some(Read::Frame(frame))
                    if frame.event == "card.created" && frame.data["payload"]["card"] == card =>
                {
                    return card;
                }
                Some(Read::Ended) => panic!("the stream ended"),
                None => break,
                Some(_) => {}
            }
        }
    }
    panic!("no event from the other replica reached the stream");
}

const HOUR: Duration = Duration::from_secs(3600);

// --- the tests ----------------------------------------------------------------------

/// A card moved through replica B reaches clients of replica A over SSE, WebSocket and
/// gRPC; a stream gets its board's events only, of its listed kinds only; heartbeats keep
/// an idle stream alive; and a client that reconnects with `Last-Event-ID` is told to
/// re-read, which shows what it missed.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_on_one_replica_reaches_every_client_of_the_other() {
    on_nats(|run| async move {
        let (a, b) = (run.replica().await, run.replica().await);
        let editor = run.key("ed", "Editor", HOUR);
        let viewer = run.key("vi", "Viewer", HOUR);

        let card = b.create(&editor, "launch", "Write the post").await;
        let mut launch = a.sse_ok(&viewer, "/boards/launch/events").await;
        // Another viewer: each may hold three streams on a replica (`max_per_principal`).
        let other_viewer = run.key("vo", "Viewer", HOUR);
        let mut other = a.sse_ok(&other_viewer, "/boards/other/events").await;

        // An idle stream sends heartbeats, comment lines, every `heartbeat_seconds`.
        assert!(
            matches!(
                other.read(Duration::from_secs(3)).await,
                Some(Read::Heartbeat)
            ),
            "a heartbeat within 3 s"
        );

        warm_up(&b, &editor, "launch", &mut launch).await;
        let mut socket = a.socket(&viewer, "launch").await.unwrap();
        let mut grpc = a.grpc(&viewer).await;
        let mut watching = watch(&mut grpc, "launch").await;

        // `card.assigned` is about the board too, and not on its stream's list: the next
        // event is the move made after it.
        b.assign(&editor, &card, "ada").await;
        assert_eq!(
            b.move_card(&editor, &card, "doing", 0).await,
            StatusCode::OK
        );
        let moved = launch.next().await;
        assert_eq!(moved.event, "card.moved", "{moved:?}");
        assert_eq!(moved.data["resource"], "launch");
        assert_eq!(moved.data["payload"]["card"], card.as_str());
        assert_eq!(moved.data["payload"]["from"], "todo");
        assert_eq!(moved.data["payload"]["column"], "doing");
        let frame = socket.next_about("card.moved", &card).await;
        assert_eq!(frame["resource"], "launch");
        assert_eq!(frame["id"].as_str(), moved.id.as_deref());
        let event = next_grpc_about(&mut watching, "card.moved", &card).await;
        assert_eq!(event.resource, "launch");
        assert_eq!(Some(event.id), moved.id);
        // Nothing else: not the assignment, not the `card.updated` each change announced.
        launch.quiet().await;
        // And nothing of board `launch` on board `other`'s stream.
        other.quiet().await;

        // A client that drops off misses what happens meanwhile. There is no replay
        // (ADR-022): reconnecting with `Last-Event-ID` gets `reset`, and the client
        // re-reads the board, which shows the change.
        let last = moved.id.clone().unwrap();
        drop(launch);
        assert_eq!(b.move_card(&editor, &card, "done", 1).await, StatusCode::OK);
        // The dropped stream's slot comes back once the server sees it gone.
        let mut resumed = None;
        for _ in 0..50 {
            let response = a.sse(&viewer, "/boards/launch/events", Some(&last)).await;
            if response.status() == StatusCode::OK {
                resumed = Some(Sse::new(response));
                break;
            }
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let mut resumed = resumed.expect("the slot came back");
        let reset = resumed.next().await;
        assert_eq!((reset.event.as_str(), &reset.data), ("reset", &json!({})));
        let (cards, _) = a.read(&viewer, "/boards/launch/cards").await;
        let read = cards["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == card.as_str())
            .unwrap();
        assert_eq!(
            (&read["column"], &read["assignee"]),
            (&json!("done"), &json!("ada"))
        );
        // From there on, new events. The move made while it was away may still be on its
        // way through the gateway, and arrive after the `reset`: the stream promises
        // nothing about what happened before it opened, either way.
        assert_eq!(
            b.move_card(&editor, &card, "doing", 2).await,
            StatusCode::OK
        );
        loop {
            let moved = resumed.next_about("card.moved", &card).await;
            if moved.data["payload"]["column"] == "doing" {
                break;
            }
            assert_eq!(moved.data["payload"]["column"], "done", "{moved:?}");
        }

        // A stream needs `subscribe` on top of the route: an auditor may `GET` the board,
        // and passes the gate on its stream, but follows nothing.
        let auditor = run.key("audrey", "Auditor", HOUR);
        a.read(&auditor, "/boards/launch/cards").await;
        let refused = a.sse(&auditor, "/boards/launch/events", None).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            a.socket(&auditor, "launch").await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        // A board id that is not one is refused before anything is asked.
        let refused = a.sse(&viewer, "/boards/Not%20One/events", None).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        drop((other, resumed, socket, watching));
        a.stop().await;
        b.stop().await;
    })
    .await;
}

/// A live card read on replica A at version `n` receives the patches of two changes made
/// through replica B, tagged `n+1` and `n+2`, which applied to the body read give the
/// card as it is now; a client whose version is behind is told to re-read; and the same
/// card over gRPC's `WatchCard`.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_card_patches_a_copy_read_on_one_replica_with_changes_on_the_other() {
    on_nats(|run| async move {
        let (a, b) = (run.replica().await, run.replica().await);
        let editor = run.key("ed", "Editor", HOUR);
        let viewer = run.key("vi", "Viewer", HOUR);

        let card = a.create(&editor, "launch", "Ship it").await;
        // A's `card.updated` subscription is made when its first live card opens: show it
        // a change from B before the ones that count.
        let mut flowing = false;
        for position in 1..=5 {
            let (_, etag) = a.read(&viewer, &format!("/cards/{card}")).await;
            let since = etag.unwrap();
            let mut warm = a
                .sse_ok(&viewer, &format!("/cards/{card}/live?since={since}"))
                .await;
            assert_eq!(
                b.move_card(&editor, &card, "todo", position).await,
                StatusCode::OK
            );
            if let Some(Read::Frame(frame)) = warm.read(Duration::from_secs(2)).await
                && frame.event == "patch"
            {
                flowing = true;
                break;
            }
        }
        assert!(
            flowing,
            "no patch from the other replica reached the live card"
        );
        let (mut copy, etag) = a.read(&viewer, &format!("/cards/{card}")).await;
        let n: u64 = etag.unwrap().parse().unwrap();
        let mut live = a
            .sse_ok(&viewer, &format!("/cards/{card}/live?since={n}"))
            .await;

        assert_eq!(
            b.move_card(&editor, &card, "doing", 0).await,
            StatusCode::OK
        );
        let first = live.next().await;
        assert_eq!(
            (first.event.as_str(), first.id),
            ("patch", Some((n + 1).to_string()))
        );
        json_patch::patch(
            &mut copy,
            &serde_json::from_value::<json_patch::Patch>(first.data).unwrap(),
        )
        .unwrap();
        b.assign(&editor, &card, "grace").await;
        let second = live.next().await;
        assert_eq!(
            (second.event.as_str(), second.id),
            ("patch", Some((n + 2).to_string()))
        );
        json_patch::patch(
            &mut copy,
            &serde_json::from_value::<json_patch::Patch>(second.data).unwrap(),
        )
        .unwrap();
        let (now, etag) = a.read(&viewer, &format!("/cards/{card}")).await;
        assert_eq!(etag, Some((n + 2).to_string()));
        assert_eq!(copy, now);
        assert_eq!(
            (&copy["column"], &copy["assignee"]),
            (&json!("doing"), &json!("grace"))
        );

        // A copy read before those cannot be patched: re-read at the version given.
        let mut behind = a
            .sse_ok(&viewer, &format!("/cards/{card}/live?since={n}"))
            .await;
        let reset = behind.next().await;
        assert_eq!(
            (reset.event.as_str(), reset.data),
            ("reset", json!({ "version": n + 2 }))
        );

        // The same over gRPC, from the version just read.
        let mut grpc = a.grpc(&viewer).await;
        let mut changes = grpc
            .stream::<_, Change>(
                "/boards.v1.Boards/WatchCard",
                WatchRequest {
                    id: card.clone(),
                    since: n + 2,
                },
            )
            .await
            .unwrap();
        assert_eq!(b.move_card(&editor, &card, "done", 0).await, StatusCode::OK);
        let message = tokio::time::timeout(PATIENCE, changes.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match message.kind {
            Some(change::Kind::Patch(patch)) => {
                assert_eq!(patch.version, n + 3);
                let operations = Value::Array(patch.operations.iter().map(to_json).collect());
                json_patch::patch(
                    &mut copy,
                    &serde_json::from_value::<json_patch::Patch>(operations).unwrap(),
                )
                .unwrap();
                assert_eq!(copy["column"], "done");
            }
            other => panic!("not a patch: {other:?}"),
        }

        // A card that does not exist has no live stream.
        let missing = a
            .sse(&viewer, &format!("/cards/{}/live", Uuid::new_v4()), None)
            .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        drop((live, behind, changes));
        a.stop().await;
        b.stop().await;
    })
    .await;
}

/// A board's WebSocket takes "move card" commands through the use case `POST
/// /api/cards/{id}/move` calls, which authorizes each with the handshake's context: an
/// editor's move is made, and everyone watching sees it; a viewer's is answered with an
/// error frame, and the socket keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn a_websocket_moves_cards_and_a_refused_move_leaves_it_open() {
    on_nats(|run| async move {
        let (a, b) = (run.replica().await, run.replica().await);
        let editor = run.key("ed", "Editor", HOUR);
        let viewer = run.key("vi", "Viewer", HOUR);

        let card = b.create(&editor, "launch", "Plan the launch").await;
        let elsewhere = b.create(&editor, "other", "Elsewhere").await;
        let mut warm = a.sse_ok(&viewer, "/boards/launch/events").await;
        warm_up(&b, &editor, "launch", &mut warm).await;
        // The viewer's socket is on B: warm B's subscriptions with a change through A.
        let mut warm_b = b.sse_ok(&editor, "/boards/launch/events").await;
        warm_up(&a, &editor, "launch", &mut warm_b).await;
        let mut editing = a.socket(&editor, "launch").await.unwrap();
        let mut viewing = b.socket(&viewer, "launch").await.unwrap();

        // The editor's move: answered on the socket, and its event reaches both sockets,
        // on either replica.
        editing
            .send(json!({ "card": card, "column": "doing", "position": 3 }))
            .await;
        let (mut answered, mut seen) = (false, false);
        while !(answered && seen) {
            let frame = editing.next().await;
            if frame["moved"] == card.as_str() {
                answered = true;
            } else if frame["event"] == "card.moved" && frame["data"]["card"] == card.as_str() {
                seen = true;
            }
        }
        viewing.next_about("card.moved", &card).await;

        // The viewer passed the handshake (a GET, and `subscribe`), and may not move:
        // the use case says so, on the socket, which stays open.
        viewing
            .send(json!({ "card": card, "column": "done", "position": 0 }))
            .await;
        let refused = loop {
            let frame = viewing.next().await;
            if frame.get("error").is_some() {
                break frame;
            }
        };
        assert_eq!(refused["error"]["status"], 403, "{refused}");
        let (stored, _) = a.read(&viewer, &format!("/cards/{card}")).await;
        assert_eq!(stored["column"], "doing");
        // Over REST, the gate refuses it before the use case.
        assert_eq!(
            b.move_card(&viewer, &card, "done", 0).await,
            StatusCode::FORBIDDEN
        );
        // A card of another board is not this socket's to move.
        editing
            .send(json!({ "card": elsewhere, "column": "done", "position": 0 }))
            .await;
        let refused = loop {
            let frame = editing.next().await;
            if frame.get("error").is_some() {
                break frame;
            }
        };
        assert_eq!(refused["error"]["status"], 400, "{refused}");
        // Still open, both of them.
        assert_eq!(a.move_card(&editor, &card, "done", 0).await, StatusCode::OK);
        assert_eq!(
            viewing.next_about("card.moved", &card).await["data"]["column"],
            "done"
        );
        assert_eq!(
            editing.next_about("card.moved", &card).await["data"]["column"],
            "done"
        );

        drop((warm, warm_b, editing, viewing));
        a.stop().await;
        b.stop().await;
    })
    .await;
}

/// Streams are limited per principal, on each replica and across protocols; and a
/// stream opened with a credential that expires is ended when it does.
#[tokio::test(flavor = "multi_thread")]
async fn streams_are_limited_per_principal_and_end_when_their_key_expires() {
    on_nats(|run| async move {
        let (a, b) = (run.replica().await, run.replica().await);
        let viewer = run.key("lena", "Viewer", HOUR);

        // `max_per_principal: 3`, counting SSE, WebSocket and gRPC together.
        let sse = a.sse_ok(&viewer, "/boards/launch/events").await;
        let socket = a.socket(&viewer, "launch").await.unwrap();
        let mut grpc = a.grpc(&viewer).await;
        let watching = watch(&mut grpc, "launch").await;
        let refused = a.sse(&viewer, "/boards/launch/events", None).await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            a.socket(&viewer, "launch").await.err(),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        let refused = grpc
            .stream::<_, StreamEvent>(
                "/boards.v1.Boards/Watch",
                Subscribe {
                    resource: "launch".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        // The limit is each replica's own.
        let _on_b = b.sse_ok(&viewer, "/boards/launch/events").await;
        // A stream that ends gives its slot back.
        drop(sse);
        let mut again = None;
        for _ in 0..50 {
            let response = a.sse(&viewer, "/boards/launch/events", None).await;
            if response.status() == StatusCode::OK {
                again = Some(response);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(again.is_some(), "the slot came back");

        // A key that lives five seconds: its streams end then, though nothing else does.
        let brief = run.key("brief", "Viewer", Duration::from_secs(5));
        let opened = Instant::now();
        let mut sse = a.sse_ok(&brief, "/boards/launch/events").await;
        let mut socket_brief = a.socket(&brief, "launch").await.unwrap();
        sse.ends().await;
        assert_eq!(socket_brief.next().await, json!({ "closed": 1008 }));
        // At the key's `exp` (whole seconds, so 4 to 5 s on), not before.
        let lived = opened.elapsed();
        assert!(
            lived >= Duration::from_secs(3) && lived < PATIENCE,
            "{lived:?}"
        );
        // The long-lived ones are still open.
        let mut others = Sse::new(again.unwrap());
        assert!(matches!(
            others.read(Duration::from_secs(3)).await,
            Some(Read::Heartbeat)
        ));

        drop((socket, watching, others));
        a.stop().await;
        b.stop().await;
    })
    .await;
}

/// At shutdown an SSE response ends, a WebSocket closes with 1001 (going away) and a
/// gRPC stream ends with `UNAVAILABLE`, and shutdown does not wait for any of them; the
/// other replica keeps streaming.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_streams_and_does_not_wait_for_them() {
    on_nats(|run| async move {
        let (a, b) = (run.replica().await, run.replica().await);
        let editor = run.key("ed", "Editor", HOUR);
        let viewer = run.key("vi", "Viewer", HOUR);

        let mut sse = a.sse_ok(&viewer, "/boards/launch/events").await;
        let mut socket = a.socket(&viewer, "launch").await.unwrap();
        let mut grpc = a.grpc(&viewer).await;
        let mut watching = watch(&mut grpc, "launch").await;
        let mut on_b = b.sse_ok(&viewer, "/boards/launch/events").await;
        let card = warm_up(&a, &editor, "launch", &mut on_b).await;

        let stopping = Instant::now();
        a.stop().await;
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "{:?}",
            stopping.elapsed()
        );
        sse.ends().await;
        loop {
            let frame = socket.next().await;
            if frame.get("closed").is_some() {
                assert_eq!(frame, json!({ "closed": 1001 }));
                break;
            }
        }
        let ended = loop {
            match tokio::time::timeout(PATIENCE, watching.message())
                .await
                .unwrap()
            {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the stream ended without a status"),
                Err(status) => break status,
            }
        };
        assert_eq!(ended.code(), tonic::Code::Unavailable, "{ended:?}");

        // B was never stopped.
        assert_eq!(
            b.move_card(&editor, &card, "doing", 0).await,
            StatusCode::OK
        );
        assert_eq!(
            on_b.next_about("card.moved", &card).await.data["payload"]["column"],
            "doing"
        );
        drop(on_b);
        b.stop().await;
    })
    .await;
}

/// The protobuf contract of `boards.v1`, as the DTOs and the service declare it
/// (ADR-021). After a deliberate change, rerun with `UPDATE_PROTO=1` to rewrite the file.
#[test]
fn the_committed_boards_contract_is_current() {
    use jenny::domain::ValueKind;
    use jenny::memory::{Memory, MemoryFeed};
    use jenny::port::Events;

    let feed = Arc::new(MemoryFeed::new());
    let cards = crate::application::cards::Cards::new(
        Arc::new(
            Memory::<crate::domain::model::Card>::new().queryable([("board", ValueKind::Text)]),
        ),
        Events::new(feed.clone()),
    );
    crate::adapter::inbound::grpc::contract()
        .service(
            crate::adapter::inbound::grpc::methods(&cards, feed)
                .descriptor()
                .clone(),
        )
        .assert_committed(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/streaming/proto/boards.v1.proto"
        ));
}
