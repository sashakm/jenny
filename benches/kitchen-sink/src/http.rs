//! One HTTP/1.1 keep-alive connection, reopened after a failure. No pool: each load
//! client owns exactly one.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, HOST, IF_MATCH};
use http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// How long a request may take before it counts as a transport error, so a service
/// that stops answering cannot hang a client past the end of the window.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What the harness reads of a response.
pub struct Response {
    pub status: StatusCode,
    pub etag: Option<String>,
    pub body: Bytes,
}

/// A request body and its media type, if it has one.
pub struct Body {
    pub content_type: Option<&'static str>,
    pub bytes: Bytes,
}

impl Body {
    pub fn json(value: &serde_json::Value) -> Self {
        Self {
            content_type: Some("application/json"),
            bytes: Bytes::from(value.to_string()),
        }
    }
}

pub struct Connection {
    addr: SocketAddr,
    host: HeaderValue,
    authorization: Option<HeaderValue>,
    sender: Option<SendRequest<Full<Bytes>>>,
}

impl Connection {
    /// Not connected until the first request. With `api_key`, every request carries
    /// `authorization: ApiKey <key>`.
    pub fn new(addr: SocketAddr, api_key: Option<&str>) -> anyhow::Result<Self> {
        let authorization = api_key
            .map(|key| HeaderValue::from_str(&format!("ApiKey {key}")))
            .transpose()
            .context("the API key is not a header value")?;
        Ok(Self {
            addr,
            host: HeaderValue::from_str(&addr.to_string())?,
            authorization,
            sender: None,
        })
    }

    async fn connect(&self) -> anyhow::Result<SendRequest<Full<Bytes>>> {
        let stream = TcpStream::connect(self.addr).await?;
        stream.set_nodelay(true)?;
        let (sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            // Ends when the sender is dropped or the server closes the connection.
            let _ = connection.await;
        });
        Ok(sender)
    }

    /// Send a request and read its whole body, within 30 seconds. A transport error or a
    /// timeout drops the connection, so the next request opens a new one.
    pub async fn send(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Body>,
        if_match: Option<&str>,
    ) -> anyhow::Result<Response> {
        self.send_within(REQUEST_TIMEOUT, method, path, body, if_match)
            .await
    }

    /// [`send`](Self::send), failing once `limit` has passed without a whole response.
    pub async fn send_within(
        &mut self,
        limit: Duration,
        method: Method,
        path: &str,
        body: Option<Body>,
        if_match: Option<&str>,
    ) -> anyhow::Result<Response> {
        let result = match timeout(limit, self.exchange(method, path, body, if_match)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("no response within {limit:?}")),
        };
        if result.is_err() {
            self.sender = None;
        }
        result
    }

    async fn exchange(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Body>,
        if_match: Option<&str>,
    ) -> anyhow::Result<Response> {
        let mut sender = match self.sender.take() {
            Some(sender) if !sender.is_closed() => sender,
            _ => self.connect().await?,
        };
        sender.ready().await?;
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, self.host.clone());
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization.clone());
        }
        if let Some(tag) = if_match {
            request = request.header(IF_MATCH, tag);
        }
        let request = match body {
            Some(body) => match body.content_type {
                Some(media) => request.header(CONTENT_TYPE, media),
                None => request,
            }
            .body(Full::new(body.bytes))?,
            None => request.body(Full::new(Bytes::new()))?,
        };
        let response = sender.send_request(request).await?;
        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|tag| tag.to_str().ok())
            .map(str::to_owned);
        let body = response.into_body().collect().await?.to_bytes();
        self.sender = Some(sender);
        Ok(Response { status, etag, body })
    }
}
