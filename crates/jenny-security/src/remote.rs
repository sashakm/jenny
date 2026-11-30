//! What the identity provider's endpoints that authentication calls per token share
//! (ADR-024): the HTTP call with its timeout, the per-token cache, and the metric.
//!
//! [Token introspection](crate::authentication::introspection) and
//! [`userinfo`](crate::userinfo) are each asked about a bearer token. Both:
//!
//! - give up after `timeout` (default 2 s), so a slow provider costs a request at most
//!   that;
//! - cache an answer per SHA-256 of the token, never the token itself, until the
//!   token's `exp`, and at most `max_cache_ttl` (default 1 h), counted from when the
//!   call began;
//! - make one call for concurrent requests with the same token, which all wait for it;
//! - remember a failure (a timeout, a connection error, a status other than 2xx, a body
//!   that is not a JSON object, a `Content-Type` other than `application/json`) for
//!   `failure_ttl` (default 5 s), counted from when it failed, so a provider that is down
//!   is not asked on every request, and the timeout is not added to every one;
//! - never serve an answer past its cache time: there is no stale fallback.
//!
//! Each call is recorded as `jenny.identity.source.duration` (seconds), labelled
//! `jenny.source` (`introspection`, `userinfo`) and `outcome` (`ok`, `timeout`,
//! `error`). Cache hits are not calls, and are not recorded.
//!
//! Tokens are never logged, and neither are the values the provider answered.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserializer;
use serde_json::{Map, Value};
use sha2::Digest;
use thiserror::Error;
use tokio::sync::OnceCell;
use tokio::time::Instant;

/// The default `timeout` of a call to the identity provider.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
/// The default `failure_ttl`: how long a failed call is remembered.
pub const DEFAULT_FAILURE_TTL: Duration = Duration::from_secs(5);
/// The default `max_cache_ttl`: the longest an answer is served, whatever the token's
/// `exp`.
pub const DEFAULT_MAX_CACHE_TTL: Duration = Duration::from_secs(3600);

static USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// Why a call to the identity provider failed. Never carries the token, the client
/// secret or what the provider answered.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceError {
    #[error("no answer within {0:?}")]
    Timeout(Duration),
    #[error("could not connect: {0}")]
    Connect(String),
    #[error("answered with status {0}")]
    Status(u16),
    #[error("answered with a body that is not a JSON object: {0}")]
    Body(String),
}

impl SourceError {
    /// The `outcome` label of `jenny.identity.source.duration`.
    fn outcome(&self) -> &'static str {
        match self {
            Self::Timeout(_) => "timeout",
            _ => "error",
        }
    }
}

/// The client every call is made with: a user agent of ours, and no redirects, so a
/// client secret never follows one elsewhere. Fails when the TLS backend cannot be set
/// up; there is no fallback to a client that would follow redirects.
pub(crate) fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

/// Send `request` and read its body as a JSON object, all within `timeout`, recording
/// the call as `source`.
pub(crate) async fn call(
    source: &'static str,
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<Map<String, Value>, SourceError> {
    let started = std::time::Instant::now();
    let result = match tokio::time::timeout(timeout, send(request)).await {
        Ok(result) => result,
        Err(_) => Err(SourceError::Timeout(timeout)),
    };
    record(
        source,
        match &result {
            Ok(_) => "ok",
            Err(e) => e.outcome(),
        },
        started.elapsed(),
    );
    result
}

async fn send(request: reqwest::RequestBuilder) -> Result<Map<String, Value>, SourceError> {
    let response = request
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        // Without the URL, which reqwest would otherwise print: it may carry a query.
        .map_err(|e| SourceError::Connect(e.without_url().to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(SourceError::Status(status.as_u16()));
    }
    let json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(SourceError::Body(
            "its Content-Type is not application/json".into(),
        ));
    }
    let body = response
        .bytes()
        .await
        .map_err(|e| SourceError::Connect(e.without_url().to_string()))?;
    match serde_json::from_slice(&body) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(SourceError::Body("not an object".into())),
        // serde's message names a line and column, never the content.
        Err(e) => Err(SourceError::Body(e.to_string())),
    }
}

static SOURCE_DURATION: std::sync::LazyLock<jenny_core::metrics::Histogram> =
    std::sync::LazyLock::new(|| {
        jenny_core::metrics::framework::duration(
            "jenny.identity.source.duration",
            "How long a call to the identity provider's introspection or userinfo endpoint took, by outcome",
        )
    });

fn record(source: &'static str, outcome: &'static str, took: Duration) {
    if !jenny_core::metrics::framework::enabled() {
        return;
    }
    SOURCE_DURATION.record(
        took.as_secs_f64(),
        &[("jenny.source", source), ("outcome", outcome)],
    );
}

/// The `exp` (Unix seconds) in `fields`, if it is a number.
pub(crate) fn expiry(fields: &Map<String, Value>, name: &str) -> Option<u64> {
    fields.get(name).and_then(Value::as_u64)
}

/// A duration as configuration writes it: `2s`, `5m`, `1h` or seconds.
pub(crate) fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    crate::authentication::signed_key::deserialize_duration(deserializer)?
        .ok_or_else(|| serde::de::Error::custom("a duration is required: `2s`, `5m` or seconds"))
}

pub(crate) fn default_timeout() -> Duration {
    DEFAULT_TIMEOUT
}

pub(crate) fn default_failure_ttl() -> Duration {
    DEFAULT_FAILURE_TTL
}

pub(crate) fn default_max_cache_ttl() -> Duration {
    DEFAULT_MAX_CACHE_TTL
}

/// The SHA-256 of a token: what the cache is keyed by.
type Key = [u8; 32];

/// An answer and until when it may be served.
struct Stored<V> {
    value: Result<V, SourceError>,
    until: Instant,
}

/// One token's entry: filled once, by whichever of its waiters gets there first.
struct Slot<V> {
    cell: OnceCell<Stored<V>>,
}

impl<V> Slot<V> {
    /// Whether it may still be served: being filled, or filled and not expired.
    fn live(&self, now: Instant) -> bool {
        self.cell.get().is_none_or(|stored| stored.until > now)
    }
}

/// Above this many entries, expired ones are swept on the next miss.
const SWEEP_ABOVE: usize = 4096;
/// Above this many live entries after a sweep, every answered one is dropped. Tokens are
/// the caller's to choose, so the cache must not grow with them without bound.
const MAX_ENTRIES: usize = 65_536;

/// Answers per token, with one call per token at a time. See the [module](self).
pub(crate) struct TokenCache<V> {
    failure_ttl: Duration,
    max_cache_ttl: Duration,
    entries: Mutex<HashMap<Key, Arc<Slot<V>>>>,
}

impl<V: Clone> TokenCache<V> {
    pub(crate) fn new(failure_ttl: Duration, max_cache_ttl: Duration) -> Self {
        Self {
            failure_ttl,
            max_cache_ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// The answer for `token`: cached while fresh, else from `fetch`, which runs once for
    /// every caller asking about the same token meanwhile. `fetch` answers a value and
    /// the token's `exp` (Unix seconds), if it knows one.
    pub(crate) async fn get<F>(&self, token: &str, fetch: F) -> Result<V, SourceError>
    where
        F: Future<Output = Result<(V, Option<u64>), SourceError>>,
    {
        let key: Key = sha2::Sha256::digest(token.as_bytes()).into();
        let slot = {
            let now = Instant::now();
            let mut entries = self.lock();
            match entries.get(&key) {
                Some(slot) if slot.live(now) => slot.clone(),
                _ => {
                    if entries.len() >= SWEEP_ABOVE {
                        entries.retain(|_, slot| slot.live(now));
                    }
                    if entries.len() >= MAX_ENTRIES {
                        entries.retain(|_, slot| slot.cell.get().is_none());
                    }
                    let slot = Arc::new(Slot {
                        cell: OnceCell::new(),
                    });
                    entries.insert(key, slot.clone());
                    slot
                }
            }
        };
        // Removes the slot if this caller is cancelled while it is still empty and no
        // one else waits on it, so abandoned calls leave nothing behind.
        let _abandoned = Abandoned {
            cache: self,
            key,
            slot: slot.clone(),
        };
        let stored = slot
            .cell
            .get_or_init(|| async move {
                let started = Instant::now();
                match fetch.await {
                    Ok((value, exp)) => {
                        // From when the call began: what was answered is never served
                        // past the token's expiry or `max_cache_ttl`, however long the
                        // provider took to answer.
                        let ttl = exp
                            .map(remaining)
                            .map_or(self.max_cache_ttl, |left| left.min(self.max_cache_ttl));
                        Stored {
                            value: Ok(value),
                            until: started + ttl,
                        }
                    }
                    // From when it failed: so a timeout is not added to the next request
                    // within `failure_ttl`.
                    Err(error) => Stored {
                        value: Err(error),
                        until: Instant::now() + self.failure_ttl,
                    },
                }
            })
            .await;
        stored.value.clone()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Arc<Slot<V>>>> {
        // A panic while holding it leaves a map that is still consistent.
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Drops a slot its last caller abandoned before it was filled.
struct Abandoned<'a, V> {
    cache: &'a TokenCache<V>,
    key: Key,
    slot: Arc<Slot<V>>,
}

impl<V> Drop for Abandoned<'_, V> {
    fn drop(&mut self) {
        if self.slot.cell.get().is_some() {
            return;
        }
        let mut entries = self
            .cache
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Under the lock no one can take another reference: the map's and the two here
        // (`self.slot` and the caller's `slot`) are all there are when no one else waits.
        if entries
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            && Arc::strong_count(&self.slot) <= 3
        {
            entries.remove(&self.key);
        }
    }
}

/// How long until the Unix time `exp`; zero once it has passed.
fn remaining(exp: u64) -> Duration {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Duration::from_secs(exp).saturating_sub(now)
}

/// Unix seconds now.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// Unix seconds now.
#[cfg(test)]
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// A stand-in identity provider for tests: answers each request with what `respond`
/// returns for its method, path, headers and body, after `delay`, and counts requests.
#[cfg(test)]
pub(crate) mod test_server {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A request as the server saw it.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Seen {
        pub(crate) method: String,
        pub(crate) path: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: String,
    }

    impl Seen {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// A response: status, content type and body.
    pub(crate) type Reply = (u16, &'static str, String);

    /// `f` under a subscriber that listens and discards. Every test that hits a `warn!`
    /// another test captures runs this way, so the callsite's interest is never cached
    /// as disabled while that test listens.
    pub(crate) async fn listened<T>(f: impl Future<Output = T>) -> T {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        f.await
    }

    pub(crate) struct TestServer {
        pub(crate) url: String,
        pub(crate) calls: Arc<AtomicUsize>,
        pub(crate) seen: Arc<std::sync::Mutex<Vec<Seen>>>,
    }

    impl TestServer {
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    pub(crate) async fn serve(
        delay: Duration,
        respond: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let respond = Arc::new(respond);
        let (counter, log) = (calls.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (counter, log, respond) = (counter.clone(), log.clone(), respond.clone());
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    log.lock().unwrap().push(request.clone());
                    tokio::time::sleep(delay).await;
                    let (status, content_type, body) = respond(&request);
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        TestServer { url, calls, seen }
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_string();
        let path = first.next()?.to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
            .collect();
        let length: usize = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        while buffer.len() < head_end + length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let body = String::from_utf8_lossy(&buffer[head_end..]).to_string();
        Some(Seen {
            method,
            path,
            headers,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fetch that counts itself when it runs, not when it is made.
    async fn counting(
        calls: &AtomicUsize,
        answer: Result<(u32, Option<u64>), SourceError>,
    ) -> Result<(u32, Option<u64>), SourceError> {
        calls.fetch_add(1, Ordering::SeqCst);
        answer
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_cached_until_the_token_expires() {
        let cache = TokenCache::new(Duration::from_secs(5), Duration::from_secs(3600));
        let calls = AtomicUsize::new(0);
        let exp = now() + 30;
        for _ in 0..3 {
            let got = cache.get("t", counting(&calls, Ok((1, Some(exp))))).await;
            assert_eq!(got, Ok(1));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Another token is another entry.
        cache
            .get("u", counting(&calls, Ok((2, Some(exp)))))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_secs(31)).await;
        assert_eq!(
            cache
                .get("t", counting(&calls, Ok((3, Some(exp + 60)))))
                .await,
            Ok(3),
            "past exp, asked again"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn max_cache_ttl_caps_a_long_lived_token_and_one_without_exp() {
        let cache = TokenCache::new(Duration::from_secs(5), Duration::from_secs(60));
        let calls = AtomicUsize::new(0);
        for exp in [Some(now() + 86_400), None] {
            calls.store(0, Ordering::SeqCst);
            let token = format!("{exp:?}");
            cache
                .get(&token, counting(&calls, Ok((1, exp))))
                .await
                .unwrap();
            tokio::time::advance(Duration::from_secs(59)).await;
            cache
                .get(&token, counting(&calls, Ok((1, exp))))
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            tokio::time::advance(Duration::from_secs(2)).await;
            cache
                .get(&token, counting(&calls, Ok((1, exp))))
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 2, "capped at max_cache_ttl");
        }
        // A token that has already expired is not cached at all.
        calls.store(0, Ordering::SeqCst);
        let past = Some(now() - 1);
        cache
            .get("old", counting(&calls, Ok((1, past))))
            .await
            .unwrap();
        cache
            .get("old", counting(&calls, Ok((1, past))))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_is_remembered_for_failure_ttl() {
        let cache = TokenCache::new(Duration::from_secs(5), Duration::from_secs(3600));
        let calls = AtomicUsize::new(0);
        let failed = Err(SourceError::Status(503));
        assert_eq!(
            cache.get("t", counting(&calls, failed.clone())).await,
            Err(SourceError::Status(503))
        );
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(
            cache.get("t", counting(&calls, Ok((1, None)))).await,
            Err(SourceError::Status(503)),
            "within failure_ttl, the failure without a call"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(cache.get("t", counting(&calls, Ok((1, None)))).await, Ok(1));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_call() {
        let cache = Arc::new(TokenCache::new(
            Duration::from_secs(5),
            Duration::from_secs(3600),
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let (cache, calls) = (cache.clone(), calls.clone());
                tokio::spawn(async move {
                    cache
                        .get("t", async {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            Ok((7, None))
                        })
                        .await
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(7));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cancelled_call_leaves_the_next_caller_to_make_it() {
        let cache = TokenCache::new(Duration::from_secs(5), Duration::from_secs(3600));
        let abandoned = tokio::time::timeout(
            Duration::from_millis(10),
            cache.get("t", async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok((1, None))
            }),
        )
        .await;
        assert!(abandoned.is_err());
        assert_eq!(cache.get("t", async { Ok((2, None)) }).await, Ok(2));
    }

    #[tokio::test]
    async fn abandoned_calls_leave_no_entries_behind() {
        let cache = TokenCache::<u32>::new(Duration::from_secs(5), Duration::from_secs(3600));
        for i in 0..100 {
            let abandoned = tokio::time::timeout(
                Duration::from_millis(1),
                cache.get(&format!("t-{i}"), async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok((1, None))
                }),
            )
            .await;
            assert!(abandoned.is_err());
        }
        assert_eq!(cache.len(), 0);

        // One that another caller still waits on stays, and that caller fills it.
        let cache = Arc::new(cache);
        let waiter = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .get("shared", async {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok((7, None))
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(5)).await;
        let impatient = tokio::time::timeout(
            Duration::from_millis(1),
            cache.get("shared", async { Ok((8, None)) }),
        )
        .await;
        assert!(impatient.is_err());
        assert_eq!(cache.len(), 1);
        assert_eq!(waiter.await.unwrap(), Ok(7));
        assert_eq!(cache.get("shared", async { Ok((9, None)) }).await, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_does_not_grow_without_bound() {
        let cache = TokenCache::new(Duration::from_secs(5), Duration::from_secs(1));
        for i in 0..SWEEP_ABOVE {
            cache
                .get(&i.to_string(), async { Ok((0, None)) })
                .await
                .unwrap();
        }
        assert_eq!(cache.len(), SWEEP_ABOVE);
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.get("next", async { Ok((0, None)) }).await.unwrap();
        assert_eq!(cache.len(), 1, "expired entries swept");
    }

    #[test]
    fn source_errors_label_their_outcome_and_durations_parse() {
        assert_eq!(SourceError::Timeout(DEFAULT_TIMEOUT).outcome(), "timeout");
        assert_eq!(SourceError::Status(500).outcome(), "error");
        #[derive(serde::Deserialize)]
        struct D(#[serde(deserialize_with = "duration")] Duration);
        assert_eq!(
            serde_json::from_value::<D>(serde_json::json!("1h"))
                .unwrap()
                .0,
            Duration::from_secs(3600)
        );
        assert_eq!(
            serde_json::from_value::<D>(serde_json::json!(2)).unwrap().0,
            Duration::from_secs(2)
        );
    }
}
