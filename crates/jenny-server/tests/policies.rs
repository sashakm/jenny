//! `security.policies` through the runtime (ADR-025): the configured Cedar authorizer,
//! loaded at startup, reloaded while serving, and no longer after shutdown.
#![cfg(feature = "security")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jenny_core::domain::Principal;
use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};
use jenny_server::{ConfigSource, JennyServer, ServerArgs};

fn server(dir: &Path, policies: &str) -> anyhow::Result<JennyServer> {
    let file = dir.join("config.yaml");
    std::fs::write(
        &file,
        format!(
            "server:\n  shutdown_delay_seconds: 0\nsecurity:\n  policies:\n{}",
            policies
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        ),
    )
    .unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.to_string_lossy().into_owned()),
        // Nothing from the environment reaches these tests.
        env_prefix: Some("JENNY_TEST_POLICIES_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("policies-test", "1.0.0"),
    )
}

const GRANT_GET: &str = r#"permit (principal, action == Action::"GET", resource);"#;
const GRANT_DELETE: &str = r#"permit (principal, action == Action::"DELETE", resource);"#;

async fn allows(authorizer: &dyn Authorizer, action: &str) -> bool {
    let who = Principal::builder("u-1").build();
    authorizer
        .authorize(&who, &AccessRequest::new(action, Resource::new("Note", 1)))
        .await
        .is_ok()
}

/// Waits out a few reload intervals of one second, and the debounce: how long a change
/// that must not apply is given to apply anyway.
async fn a_few_intervals() {
    tokio::time::sleep(Duration::from_millis(3500)).await;
}

/// Until `action` is allowed or not, as `expected` says, for at most 15 s.
async fn eventually(authorizer: &dyn Authorizer, action: &str, expected: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while allows(authorizer, action).await != expected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{action} is still {}allowed",
            if expected { "not " } else { "" }
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn policies_reload_while_serving_and_no_longer_after_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let policies = dir.path().join("policies");
    std::fs::create_dir(&policies).unwrap();
    std::fs::write(policies.join("notes.cedar"), GRANT_GET).unwrap();
    let server = server(
        dir.path(),
        &format!("files: [{}]\nreload: {{ interval: 1 }}", policies.display()),
    )
    .unwrap();

    // The server's authorizer, before anything is loaded: it denies.
    let cedar = server
        .policies()
        .expect("security.policies configures one")
        .clone();
    let authorizer: Arc<dyn Authorizer> = server.authorizer().unwrap().clone();
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&authorizer),
        Arc::as_ptr(&cedar)
    ));
    assert!(!cedar.is_loaded());
    assert!(!allows(authorizer.as_ref(), "GET").await);

    let parts = server.bind().await.unwrap();
    assert!(cedar.is_loaded(), "bind loads the policies");
    assert!(allows(authorizer.as_ref(), "GET").await);
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    // A changed file changes the decision, without a restart.
    std::fs::write(policies.join("notes.cedar"), GRANT_DELETE).unwrap();
    eventually(authorizer.as_ref(), "DELETE", true).await;
    assert!(!allows(authorizer.as_ref(), "GET").await);

    // A broken one keeps the decisions in force.
    std::fs::write(policies.join("notes.cedar"), "permit (principal, action").unwrap();
    a_few_intervals().await;
    assert!(allows(authorizer.as_ref(), "DELETE").await);

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();

    // The reload stopped with the server.
    std::fs::write(policies.join("notes.cedar"), GRANT_GET).unwrap();
    a_few_intervals().await;
    assert!(allows(authorizer.as_ref(), "DELETE").await);
    assert!(!allows(authorizer.as_ref(), "GET").await);
}

#[tokio::test]
async fn policies_that_do_not_load_at_startup_stop_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("broken.cedar");
    std::fs::write(&file, "permit (principal, action").unwrap();
    let schema = dir.path().join("schema.cedarschema");
    std::fs::write(&schema, "entity User;").unwrap();
    let valid = dir.path().join("valid.cedar");
    std::fs::write(&valid, GRANT_GET).unwrap();

    for (config, expected) in [
        (format!("files: [{}]", file.display()), "broken.cedar"),
        (
            format!("files: [{}]", dir.path().join("missing.cedar").display()),
            "missing.cedar",
        ),
        // `Action::"GET"` is not in the schema.
        (
            format!("files: [{}]\nschema: {}", valid.display(), schema.display()),
            "validate",
        ),
    ] {
        let err = server(dir.path(), &config)
            .unwrap()
            .bind()
            .await
            .err()
            .unwrap_or_else(|| panic!("{config} must not start"))
            .to_string();
        assert!(
            err.contains("security.policies") && err.contains(expected),
            "{config}: {err}"
        );
    }

    let err = server(dir.path(), "files: []").err().unwrap().to_string();
    assert!(err.contains("security.policies.files"), "{err}");
    let err = server(
        dir.path(),
        &format!("files: [{}]\nreload: {{ every: 1 }}", valid.display()),
    )
    .err()
    .unwrap();
    assert!(format!("{err:#}").contains("every"), "{err:#}");
}

#[tokio::test]
async fn with_reload_off_policies_load_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.cedar");
    std::fs::write(&file, GRANT_GET).unwrap();
    let server = server(
        dir.path(),
        &format!(
            "files: [{}]\nreload: {{ enabled: false, interval: 1 }}",
            file.display()
        ),
    )
    .unwrap();
    let cedar = server.policies().unwrap().clone();
    let parts = server.bind().await.unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    std::fs::write(&file, GRANT_DELETE).unwrap();
    a_few_intervals().await;
    assert!(allows(cedar.as_ref(), "GET").await);

    handle.shutdown();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_service_can_still_bring_its_own_authorizer() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.cedar");
    std::fs::write(&file, GRANT_GET).unwrap();
    let mut server = server(dir.path(), &format!("files: [{}]", file.display())).unwrap();
    let own: Arc<dyn Authorizer> =
        Arc::new(jenny_security::CedarAuthorizer::new(GRANT_DELETE).unwrap());
    server.with_authorizer(own.clone()).unwrap();
    assert!(Arc::ptr_eq(server.authorizer().unwrap(), &own));
    // The configured one stays reachable, and is still loaded at startup.
    let cedar = server.policies().unwrap().clone();
    let parts = server.bind().await.unwrap();
    assert!(cedar.is_loaded());
    drop(parts);
}

#[tokio::test]
async fn the_namespace_qualifies_jenny_types_and_must_be_a_cedar_name() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.cedar");
    std::fs::write(
        &file,
        r#"permit (principal, action == Shop::Action::"GET", resource);"#,
    )
    .unwrap();
    let shop = server(
        dir.path(),
        &format!("files: [{}]\nnamespace: Shop", file.display()),
    )
    .unwrap();
    let cedar = shop.policies().unwrap().clone();
    let _parts = shop.bind().await.unwrap();
    assert!(allows(cedar.as_ref(), "GET").await);

    let err = server(
        dir.path(),
        &format!("files: [{}]\nnamespace: \"1 Shop\"", file.display()),
    )
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("security.policies.namespace"), "{err}");
}
