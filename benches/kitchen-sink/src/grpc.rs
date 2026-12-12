//! One gRPC client of `notes.v1.Notes`: tonic over a single HTTP/2 cleartext (h2c)
//! connection, reopened after a failure, with the messages written out by hand rather
//! than generated (the example's `notes.v1.proto` is their contract). No pool: each load
//! client owns exactly one.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use http::uri::PathAndQuery;
use hyper::client::conn::http2::{self, SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tonic::metadata::MetadataValue;
use tonic::{Code, Status};

/// As over REST: a request without an answer within this long is a transport error.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `notes.v1.NoteRequest`: a note to create.
#[derive(Clone, PartialEq, prost::Message)]
pub struct NoteRequest {
    #[prost(string, tag = "1")]
    pub title: String,
    #[prost(string, tag = "2")]
    pub body: String,
}

/// `notes.v1.Created`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Created {
    #[prost(string, tag = "1")]
    pub id: String,
}

/// `notes.v1.NoteRef`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct NoteRef {
    #[prost(string, tag = "1")]
    pub id: String,
}

/// `notes.v1.NoteResponse`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct NoteResponse {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub title: String,
    #[prost(string, tag = "3")]
    pub body: String,
    #[prost(bool, tag = "4")]
    pub archived: bool,
}

/// `notes.v1.VersionedNote`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct VersionedNote {
    #[prost(message, optional, tag = "1")]
    pub note: Option<NoteResponse>,
    #[prost(uint64, tag = "2")]
    pub version: u64,
}

/// `notes.v1.ListNotes`: zeros leave the page at its default (50 notes).
#[derive(Clone, PartialEq, prost::Message)]
pub struct ListNotes {
    #[prost(uint32, tag = "1")]
    pub page: u32,
    #[prost(uint32, tag = "2")]
    pub page_size: u32,
    #[prost(string, repeated, tag = "3")]
    pub sort: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    pub filter: Vec<String>,
}

/// `notes.v1.NoteList`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct NoteList {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<NoteResponse>,
}

/// `notes.v1.UpdateNote`: written only while the note is at `expected_version`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct UpdateNote {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub title: String,
    #[prost(string, tag = "3")]
    pub body: String,
    #[prost(uint64, optional, tag = "4")]
    pub expected_version: Option<u64>,
}

/// The connection failed under a request: what the service's errors are wrapped in, so
/// they are told apart from a status the server sent.
#[derive(Debug)]
struct Transport(hyper::Error);

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "transport: {}", self.0)
    }
}

impl StdError for Transport {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.0)
    }
}

/// The h2c connection as the tower service tonic's client sends through.
#[derive(Clone)]
struct H2(SendRequest<tonic::body::Body>);

impl tower::Service<http::Request<tonic::body::Body>> for H2 {
    type Response = http::Response<hyper::body::Incoming>;
    type Error = Transport;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Transport>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Transport>> {
        self.0.poll_ready(cx).map_err(Transport)
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let mut sender = self.0.clone();
        Box::pin(async move { sender.send_request(request).await.map_err(Transport) })
    }
}

/// How a gRPC call failed.
#[derive(Debug)]
pub enum Failure {
    /// The server answered with a status other than `OK`.
    Status(Code),
    /// No answer: the connection failed or the time was up.
    Transport,
}

impl Failure {
    /// A status that came from the connection failing, rather than from the server, is
    /// a transport error, as it is over REST: one whose connection has closed, or whose
    /// source is the connection's error. (The second alone is not enough: with some of
    /// tonic's features on, it turns a hyper error into a status without a source.)
    fn from_status(status: &Status, connection_closed: bool) -> Self {
        if connection_closed {
            return Failure::Transport;
        }
        let mut source = status.source();
        while let Some(error) = source {
            if error.is::<Transport>() || error.is::<hyper::Error>() {
                return Failure::Transport;
            }
            source = error.source();
        }
        Failure::Status(status.code())
    }
}

/// The canonical name of a status code, such as `FAILED_PRECONDITION`: how the report
/// counts gRPC errors, beside REST's numeric statuses.
pub fn code_name(code: Code) -> &'static str {
    match code {
        Code::Ok => "OK",
        Code::Cancelled => "CANCELLED",
        Code::Unknown => "UNKNOWN",
        Code::InvalidArgument => "INVALID_ARGUMENT",
        Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        Code::NotFound => "NOT_FOUND",
        Code::AlreadyExists => "ALREADY_EXISTS",
        Code::PermissionDenied => "PERMISSION_DENIED",
        Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        Code::FailedPrecondition => "FAILED_PRECONDITION",
        Code::Aborted => "ABORTED",
        Code::OutOfRange => "OUT_OF_RANGE",
        Code::Unimplemented => "UNIMPLEMENTED",
        Code::Internal => "INTERNAL",
        Code::Unavailable => "UNAVAILABLE",
        Code::DataLoss => "DATA_LOSS",
        Code::Unauthenticated => "UNAUTHENTICATED",
    }
}

pub struct Notes {
    addr: SocketAddr,
    authorization: Option<MetadataValue<tonic::metadata::Ascii>>,
    /// The client, and the connection's sender beside it, to ask whether it closed.
    client: Option<(tonic::client::Grpc<H2>, SendRequest<tonic::body::Body>)>,
}

impl Notes {
    /// Not connected until the first call. With `api_key`, every call carries
    /// `authorization: ApiKey <key>` in its metadata.
    pub fn new(addr: SocketAddr, api_key: Option<&str>) -> anyhow::Result<Self> {
        let authorization = api_key
            .map(|key| format!("ApiKey {key}").parse())
            .transpose()
            .context("the API key is not a metadata value")?;
        Ok(Self {
            addr,
            authorization,
            client: None,
        })
    }

    async fn connect(
        &self,
    ) -> Result<(tonic::client::Grpc<H2>, SendRequest<tonic::body::Body>), Failure> {
        let stream = TcpStream::connect(self.addr)
            .await
            .map_err(|_| Failure::Transport)?;
        // Best effort, as a latency setting.
        let _ = stream.set_nodelay(true);
        let (sender, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .map_err(|_| Failure::Transport)?;
        tokio::spawn(async move {
            // Ends when the sender is dropped or the server closes the connection.
            let _ = connection.await;
        });
        let origin = format!("http://{}", self.addr)
            .parse()
            .map_err(|_| Failure::Transport)?;
        Ok((
            tonic::client::Grpc::with_origin(H2(sender.clone()), origin),
            sender,
        ))
    }

    /// A unary call within 30 seconds. A transport error or a timeout drops the
    /// connection, so the next call opens a new one.
    async fn call<Req, Resp>(&mut self, method: &'static str, message: Req) -> Result<Resp, Failure>
    where
        Req: prost::Message + Send + Sync + 'static,
        Resp: prost::Message + Default + Send + Sync + 'static,
    {
        let result = match timeout(REQUEST_TIMEOUT, self.exchange(method, message)).await {
            Ok(result) => result,
            Err(_) => Err(Failure::Transport),
        };
        if matches!(result, Err(Failure::Transport)) {
            self.client = None;
        }
        result
    }

    async fn exchange<Req, Resp>(
        &mut self,
        method: &'static str,
        message: Req,
    ) -> Result<Resp, Failure>
    where
        Req: prost::Message + Send + Sync + 'static,
        Resp: prost::Message + Default + Send + Sync + 'static,
    {
        let (client, sender) = match &mut self.client {
            Some(connected) => connected,
            None => self.client.insert(self.connect().await?),
        };
        client.ready().await.map_err(|_| Failure::Transport)?;
        let mut request = tonic::Request::new(message);
        if let Some(authorization) = &self.authorization {
            request
                .metadata_mut()
                .insert("authorization", authorization.clone());
        }
        client
            .unary(
                request,
                PathAndQuery::from_static(method),
                tonic_prost::ProstCodec::default(),
            )
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| Failure::from_status(&status, sender.is_closed()))
    }

    pub async fn create(&mut self, title: String, body: String) -> Result<Created, Failure> {
        self.call("/notes.v1.Notes/Create", NoteRequest { title, body })
            .await
    }

    pub async fn get(&mut self, id: &str) -> Result<VersionedNote, Failure> {
        let request = NoteRef { id: id.to_owned() };
        self.call("/notes.v1.Notes/Get", request).await
    }

    /// The default page.
    pub async fn list(&mut self) -> Result<NoteList, Failure> {
        self.call("/notes.v1.Notes/List", ListNotes::default())
            .await
    }

    pub async fn update(&mut self, request: UpdateNote) -> Result<VersionedNote, Failure> {
        self.call("/notes.v1.Notes/Update", request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;

    #[test]
    fn statuses_are_named_as_the_grpc_spec_does() {
        assert_eq!(code_name(Code::FailedPrecondition), "FAILED_PRECONDITION");
        assert_eq!(code_name(Code::Unauthenticated), "UNAUTHENTICATED");
        assert_eq!(code_name(Code::NotFound), "NOT_FOUND");
    }

    #[test]
    fn a_status_from_the_server_is_its_code_and_one_from_the_connection_is_transport() {
        let sent = Status::failed_precondition("stale");
        assert!(matches!(
            Failure::from_status(&sent, false),
            Failure::Status(Code::FailedPrecondition)
        ));
        let unknown = Status::unknown("no source");
        assert!(matches!(
            Failure::from_status(&unknown, false),
            Failure::Status(Code::Unknown)
        ));
        // Whatever code tonic made of it, a closed connection is transport.
        assert!(matches!(
            Failure::from_status(&Status::unavailable("closed"), true),
            Failure::Transport
        ));
    }

    #[tokio::test]
    async fn a_call_nobody_answers_is_a_transport_error_and_reconnects_next_time() {
        // A port that was free a moment ago: the connection is refused.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut notes = Notes::new(addr, Some("key")).unwrap();
        assert!(matches!(notes.get("a").await, Err(Failure::Transport)));
        assert!(notes.client.is_none());
        assert!(matches!(notes.list().await, Err(Failure::Transport)));
    }

    #[tokio::test]
    async fn a_connection_the_server_drops_is_a_transport_error() {
        // A server that accepts and closes at once, before any HTTP/2 settings.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let mut notes = Notes::new(addr, None).unwrap();
        assert!(matches!(
            notes.create("t".into(), String::new()).await,
            Err(Failure::Transport)
        ));
        assert!(notes.client.is_none());
    }

    #[test]
    fn an_update_encodes_its_expected_version_only_when_set() {
        let unconditional = UpdateNote {
            id: "a".into(),
            title: "t".into(),
            body: String::new(),
            expected_version: None,
        };
        let conditional = UpdateNote {
            expected_version: Some(0),
            ..unconditional.clone()
        };
        // `optional`: an explicit zero is on the wire (field 4, varint), none is not.
        let bytes = conditional.encode_to_vec();
        assert_eq!(&bytes[bytes.len() - 2..], [4 << 3, 0]);
        assert_eq!(bytes.len(), unconditional.encode_to_vec().len() + 2);
        assert_eq!(UpdateNote::decode(bytes.as_slice()).unwrap(), conditional);
    }
}
