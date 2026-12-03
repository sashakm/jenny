//! `server.streams.source` (ADR-022): with `nats`, every replica's stream hub sees every
//! event the gateway forwards, once, and a NATS that does not require authentication
//! stops the service at `bind`.
//!
//! Needs `JENNY_TEST_NATS_TLS_URL` and `JENNY_TEST_NATS_TLS_DIR` (the authenticated NATS
//! `just test-nats` starts) and `JENNY_TEST_NATS_URL` (one without authentication).
//! Without them the tests say so and pass, except under `CI`.
#![cfg(feature = "messaging")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use jenny_core::domain::{DomainEvent, ScopeId};
use jenny_core::port::{Context, Feed, FeedFilter, FeedItem, FeedRequest};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

fn tls_server() -> Option<(String, PathBuf)> {
    match (
        std::env::var("JENNY_TEST_NATS_TLS_URL"),
        std::env::var("JENNY_TEST_NATS_TLS_DIR"),
    ) {
        (Ok(url), Ok(dir)) => Some((url, PathBuf::from(dir))),
        _ if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_NATS_TLS_URL and JENNY_TEST_NATS_TLS_DIR must be set in CI")
        }
        _ => {
            eprintln!("skipping: JENNY_TEST_NATS_TLS_URL / JENNY_TEST_NATS_TLS_DIR are not set");
            None
        }
    }
}

fn plain_server() -> Option<String> {
    match std::env::var("JENNY_TEST_NATS_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!("JENNY_TEST_NATS_URL must be set in CI")
        }
        Err(_) => {
            eprintln!("skipping: JENNY_TEST_NATS_URL is not set");
            None
        }
    }
}

/// A server whose configuration file holds `yaml` under `server.shutdown_delay_seconds: 0`.
fn server(dir: &Path, yaml: &str) -> anyhow::Result<JennyServer> {
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!("server:\n  shutdown_delay_seconds: 0\n{yaml}"),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(config.to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_STREAMS_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("streams-test", "1.0.0"),
    )
}

/// A replica on the authenticated NATS, streaming from `stream` in `namespace`, with a
/// gateway forwarding every event of its bus there.
fn replica(dir: &Path, url: &str, certs: &Path, stream: &str, namespace: &str) -> JennyServer {
    let yaml = format!(
        "  streams:\n    source: {{ nats: {{ stream: {stream} }} }}\n\
         messaging:\n  namespace: {namespace}\n  nats:\n    url: {url}\n    tls:\n      \
         ca: {ca}\n      cert: {cert}\n      key: {key}\n",
        ca = certs.join("ca.crt").display(),
        cert = certs.join("client-a.crt").display(),
        key = certs.join("client-a.key").display(),
    );
    let mut server = server(dir, &yaml).unwrap();
    let nats = server.nats().expect("messaging.nats.url is set");
    server
        .subscribe(nats.gateway(stream, format!("{namespace}.*").as_str()))
        .unwrap();
    server
}

fn scope(id: &str) -> ScopeId {
    ScopeId::new(id).unwrap()
}

#[derive(serde::Serialize)]
struct NoteMoved {
    n: u32,
    scope: &'static str,
}

impl DomainEvent for NoteMoved {
    fn name(&self) -> &str {
        "note.moved"
    }
    fn resource(&self) -> Option<String> {
        Some(format!("n-{}", self.n))
    }
    fn scopes(&self) -> Vec<ScopeId> {
        vec![scope(self.scope)]
    }
}

async fn follow(server: &mut JennyServer, filter: FeedFilter) -> Feed {
    server
        .feed()
        .unwrap()
        .subscribe(
            FeedRequest::new(["note.moved"], filter).unwrap(),
            &Context::new(),
        )
        .await
        .unwrap()
}

/// The next item: event `n`, about `n-<n>`, in `in_scope`.
async fn gets(feed: &mut Feed, n: u64, in_scope: &str) {
    match tokio::time::timeout(Duration::from_secs(10), feed.next()).await {
        Ok(Some(FeedItem::Event {
            payload,
            resource,
            scopes,
            ..
        })) => {
            assert_eq!(payload["n"], n, "{payload}");
            assert_eq!(resource, Some(format!("n-{n}")));
            assert_eq!(scopes, [scope(in_scope)]);
        }
        other => panic!("expected event {n}, got {other:?}"),
    }
}

/// The next `count` events, as `(n, scope)` in the order of `n`: the gateway forwards
/// concurrently, so they may arrive in another order than they were raised.
async fn received(feed: &mut Feed, count: usize) -> Vec<(u64, String)> {
    let mut got = Vec::new();
    for _ in 0..count {
        match tokio::time::timeout(Duration::from_secs(10), feed.next()).await {
            Ok(Some(FeedItem::Event {
                payload,
                resource,
                scopes,
                ..
            })) => {
                let n = payload["n"].as_u64().unwrap();
                assert_eq!(resource, Some(format!("n-{n}")));
                assert_eq!(scopes.len(), 1, "{scopes:?}");
                got.push((n, scopes[0].to_string()));
            }
            other => panic!("expected an event, got {other:?}"),
        }
    }
    got.sort();
    got
}

async fn nothing_more(feed: &mut Feed) {
    let next = tokio::time::timeout(Duration::from_millis(500), feed.next()).await;
    assert!(next.is_err(), "nothing more, got {next:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_nats_source_both_replicas_stream_an_event_raised_on_one_once() {
    let Some((url, certs)) = tls_server() else {
        return;
    };
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let stream = format!("STREAMS{suffix}");
    let namespace = format!("streams{suffix}");

    // The stream the gateways publish to, made as an operator would.
    let client = async_nats::ConnectOptions::new()
        .add_root_certificates(certs.join("ca.crt"))
        .add_client_certificate(certs.join("client-a.crt"), certs.join("client-a.key"))
        .require_tls(true)
        .connect(url.as_str())
        .await
        .unwrap();
    let jetstream = async_nats::jetstream::new(client);
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: stream.clone(),
            subjects: vec![format!("{stream}.>")],
            ..Default::default()
        })
        .await
        .unwrap();

    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = replica(dir_a.path(), &url, &certs, &stream, &namespace);
    let mut b = replica(dir_b.path(), &url, &certs, &stream, &namespace);
    let events = a.events().unwrap();
    let (mut all_a, mut all_b, mut acme_b) = (
        follow(&mut a, FeedFilter::Unfiltered).await,
        follow(&mut b, FeedFilter::Unfiltered).await,
        follow(&mut b, FeedFilter::Scope(scope("acme"))).await,
    );
    let (a, b) = (a.bind().await.unwrap(), b.bind().await.unwrap());
    let (handle_a, handle_b) = (a.handle(), b.handle());
    let (serving_a, serving_b) = (tokio::spawn(a.serve()), tokio::spawn(b.serve()));

    let cx = Context::new();
    events
        .publish(
            &NoteMoved {
                n: 1,
                scope: "globex",
            },
            &cx,
        )
        .await;
    events
        .publish(
            &NoteMoved {
                n: 2,
                scope: "acme",
            },
            &cx,
        )
        .await;
    for feed in [&mut all_a, &mut all_b] {
        assert_eq!(
            received(feed, 2).await,
            [(1, "globex".to_string()), (2, "acme".to_string())]
        );
        nothing_more(feed).await;
    }
    gets(&mut acme_b, 2, "acme").await;
    nothing_more(&mut acme_b).await;

    // Shutdown drops the hubs' subscriptions before the connections close.
    handle_a.shutdown();
    handle_b.shutdown();
    serving_a.await.unwrap().unwrap();
    serving_b.await.unwrap().unwrap();
    jetstream.delete_stream(&stream).await.unwrap();
}

#[tokio::test]
async fn the_nats_source_on_a_nats_without_authentication_fails_bind() {
    let Some(url) = plain_server() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "  streams:\n    source: {{ nats: {{ stream: OPEN }} }}\nmessaging:\n  nats:\n    url: {url}\n"
    );
    let mut server = server(dir.path(), &yaml).unwrap();
    server.feed().unwrap();
    let Err(err) = server.bind().await else {
        panic!("an unauthenticated NATS is refused");
    };
    let err = format!("{err:#}");
    assert!(err.contains("server.streams.source"), "{err}");
    assert!(err.contains("does not require authentication"), "{err}");
}

#[tokio::test]
async fn the_nats_source_without_a_nats_url_fails_feed_and_bind() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "  streams:\n    source: { nats: { stream: NOTES } }\n";
    let mut server = server(dir.path(), yaml).unwrap();
    let Err(err) = server.feed() else {
        panic!("the nats source needs a connection");
    };
    let err = format!("{err:#}");
    assert!(err.contains("messaging.nats.url"), "{err}");
    let Err(err) = server.bind().await else {
        panic!("the nats source needs a connection");
    };
    let err = format!("{err:#}");
    assert!(
        err.contains("server.streams.source") && err.contains("messaging.nats.url"),
        "{err}"
    );
}
