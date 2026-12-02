//! `JennyServer::feed()`: the stream hub on the server's bus, matching scopes through the
//! `security.policies` authorizer's stored scopes when there are any (ADR-022).
#![cfg(feature = "messaging")]

use std::time::Duration;

use futures::StreamExt;
use jenny_core::domain::{DomainEvent, ScopeId};
use jenny_core::port::{Context, Feed, FeedFilter, FeedItem, FeedRequest};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

/// A server whose configuration file holds `yaml`.
fn server(dir: &std::path::Path, yaml: &str) -> JennyServer {
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!("server:\n  shutdown_delay_seconds: 0\n{yaml}"),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(config.to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_FEED_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    let config = source.server_config(&args).unwrap();
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("feed-test", "1.0.0"),
    )
    .unwrap()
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
    let feed = server.feed().unwrap();
    feed.subscribe(
        FeedRequest::new(["note.moved"], filter).unwrap(),
        &Context::new(),
    )
    .await
    .unwrap()
}

/// The next item's `n`.
async fn next(feed: &mut Feed) -> u64 {
    match tokio::time::timeout(Duration::from_secs(5), feed.next()).await {
        Ok(Some(FeedItem::Event {
            payload, resource, ..
        })) => {
            let n = payload["n"].as_u64().unwrap();
            assert_eq!(resource, Some(format!("n-{n}")));
            n
        }
        other => panic!("expected an event, got {other:?}"),
    }
}

#[tokio::test]
async fn the_feed_follows_what_the_service_publishes_and_without_stored_scopes_a_scope_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(dir.path(), "");
    let events = server.events().unwrap();
    let mut acme = follow(&mut server, FeedFilter::Scope(scope("acme"))).await;
    let mut note = follow(&mut server, FeedFilter::Resource("n-1".into())).await;
    assert!(
        std::sync::Arc::ptr_eq(&server.feed().unwrap(), &server.feed().unwrap()),
        "one hub"
    );

    let cx = Context::new();
    events
        .publish(
            &NoteMoved {
                n: 1,
                scope: "acme.eu",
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
    assert_eq!(next(&mut note).await, 1);
    assert_eq!(
        next(&mut acme).await,
        2,
        "acme.eu is not known to be in acme"
    );
}

#[cfg(feature = "security")]
#[tokio::test]
async fn with_stored_scopes_a_scope_takes_in_the_scopes_below_it() {
    use jenny_core::domain::{Membership, Scope};
    use jenny_core::memory::Memory;
    use jenny_core::port::{Store, StoreScopes};

    let dir = tempfile::tempdir().unwrap();
    let policies = dir.path().join("policies.cedar");
    std::fs::write(&policies, "permit (principal, action, resource);").unwrap();
    let mut server = server(
        dir.path(),
        &format!(
            "security:\n  policies:\n    files: [{}]\n  scopes:\n    refresh_interval: 1\n    max_staleness: 5\n",
            policies.display()
        ),
    );
    let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
    for stored in [
        Scope::new(scope("acme")),
        Scope::new(scope("acme.eu")).with_parent(scope("acme")),
    ] {
        Store::<Scope>::insert(&scopes, stored).await.unwrap();
    }
    server.with_scopes(scopes).unwrap();
    let events = server.events().unwrap();
    // Before the scopes load, a scope-filtered feed ends at once, as requests are denied.
    let mut early = follow(&mut server, FeedFilter::Scope(scope("acme"))).await;
    assert_eq!(early.next().await, Some(FeedItem::ScopesStale));
    assert_eq!(early.next().await, None);
    server.policies().unwrap().refresh_scopes().await.unwrap();
    let mut acme = follow(&mut server, FeedFilter::Scope(scope("acme"))).await;

    let cx = Context::new();
    events
        .publish(
            &NoteMoved {
                n: 1,
                scope: "acme.eu",
            },
            &cx,
        )
        .await;
    events
        .publish(
            &NoteMoved {
                n: 2,
                scope: "globex",
            },
            &cx,
        )
        .await;
    events
        .publish(
            &NoteMoved {
                n: 3,
                scope: "acme",
            },
            &cx,
        )
        .await;
    assert_eq!(next(&mut acme).await, 1, "acme.eu ⊂ acme");
    assert_eq!(next(&mut acme).await, 3);
}
