//! The configuration guide's reference file, `site/content/configuration/reference.yaml`,
//! is a configuration the runtime reads whole: every key in it is one the runtime reads,
//! at a value of the right type. A key renamed or removed in code, and not in the file
//! (and so not in the guide that quotes it), fails here.
//!
//! Most of the configuration's structs ignore keys they do not know rather than refuse
//! them (`ServerConfig`, `HttpConfig`, `TelemetryConfig`, `MessagingConfig`,
//! `PostgresConfig`, …). So the tree is deserialised through `serde_ignored`, which
//! reports every key a struct skipped, at any depth: those under `applications` are the
//! service's own, and any other is unknown. Where a struct denies unknown keys
//! (`TlsConfig`, `GrpcConfig`, `StreamsConfig`, the security sections, …), an unknown
//! key fails the deserialisation itself. The second test shows both catch a stray key.
//!
//! Blind spots. `serde_ignored` cannot see into what serde buffers before deciding
//! (untagged enums, `flatten`): only the duration fields of the security sections are
//! untagged, and they hold scalars, which have no keys. Maps of free-form keys accept any
//! key by design: `objects.options` (object_store's option names, so a misspelt option
//! passes here) and an identity attribute's `type` (read as a JSON value, then parsed
//! strictly). Only one direction is checked: a key the code reads that the file leaves
//! out passes, which CLAUDE.md's site rule covers. And the checks `bind` makes on the
//! endpoint layout and on `TlsConfig`'s combinations are not reachable from here.
#![cfg(all(
    feature = "messaging",
    feature = "persistence",
    feature = "objects",
    feature = "security",
    feature = "grpc",
    feature = "streams"
))]

use std::path::Path;

use jenny_security::authentication::api_key::ApiKeyConfig;
use jenny_security::authentication::jwt::OidcConfig;
use jenny_server::{ConfigSource, ServerArgs, ServerConfig};
use serde::de::DeserializeOwned;

const REFERENCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../site/content/configuration/reference.yaml"
);

/// What the service reads from its own section, as the scaffold's `src/lib.rs` and the
/// kitchen-sink example do.
#[derive(serde::Deserialize)]
#[allow(dead_code)] // read to check the keys, never used
struct Application {
    greeting: String,
    authentication: OidcConfig,
    api_keys: ApiKeyConfig,
}

/// `T` from `de`, and the paths of the keys it ignored (`Option`s' `?` steps left out).
fn deserialize<'de, T, D>(de: D) -> Result<(T, Vec<String>), D::Error>
where
    T: DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    let mut ignored = Vec::new();
    let value = serde_ignored::deserialize(de, |path| {
        ignored.push(
            path.to_string()
                .split('.')
                .filter(|step| *step != "?")
                .collect::<Vec<_>>()
                .join("."),
        )
    })?;
    Ok((value, ignored))
}

fn file(path: &str) -> config::Config {
    config::Config::builder()
        .add_source(config::File::from(Path::new(path)))
        .build()
        .unwrap_or_else(|e| panic!("{path} does not load: {e}"))
}

fn text(yaml: &str) -> config::Config {
    config::Config::builder()
        .add_source(config::File::from_str(yaml, config::FileFormat::Yaml))
        .build()
        .unwrap()
}

/// The keys of `tree` that `ServerConfig` does not read, outside `applications`.
fn unknown_server_keys(tree: config::Config) -> Result<Vec<String>, config::ConfigError> {
    let (_, ignored) = deserialize::<ServerConfig, _>(tree)?;
    Ok(ignored
        .into_iter()
        .filter(|path| path != "applications" && !path.starts_with("applications."))
        .collect())
}

#[test]
fn every_key_of_the_reference_file_is_read_by_the_runtime() {
    let unknown = unknown_server_keys(file(REFERENCE)).expect("the reference file deserialises");
    assert!(
        unknown.is_empty(),
        "reference.yaml has keys the runtime does not read: {unknown:?}"
    );

    let notes: config::Value = file(REFERENCE).get("applications.notes").unwrap();
    let (_, ignored) =
        deserialize::<Application, _>(notes).expect("applications.notes deserialises");
    assert!(
        ignored.is_empty(),
        "applications.notes has keys OidcConfig or ApiKeyConfig do not read: {ignored:?}"
    );
}

#[test]
fn the_reference_file_passes_the_checks_made_before_anything_starts() {
    let args = ServerArgs {
        config_path: Some(REFERENCE.into()),
        // Nothing from the environment reaches this test.
        env_prefix: Some("JENNY_TEST_REFERENCE_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args).unwrap();
    // The checks `ConfigSource::server_config` makes: messaging.nats, messaging.inbound,
    // server.streams and telemetry.
    let mut config = source.server_config(&args).unwrap();
    let service = config
        .identify(jenny_core::Service::new("package-name", "0.0.0"))
        .unwrap();
    assert_eq!(service.name, "notes");

    // What `JennyServer::from_config` and `bind` check without reading a file or
    // reaching a backend.
    config
        .server
        .forwarded_client_cert
        .build()
        .unwrap()
        .expect("enabled");
    let security = &config.security;
    let signed_keys = security.signed_keys.as_ref().unwrap();
    signed_keys.revocation.as_ref().unwrap().settings().unwrap();
    security.scopes.as_ref().unwrap().settings().unwrap();
    security.policies.as_ref().unwrap().authorizer().unwrap();
    let identity = &security.identity;
    assert!(identity.attributes.is_some());
    identity.userinfo.as_ref().unwrap().load().unwrap();

    let application: Application = source.section("applications.notes").unwrap();
    application.authentication.auth_context_config().unwrap();
}

#[test]
fn a_stray_key_is_caught_whether_its_struct_ignores_or_refuses_it() {
    // Ignored by their structs, so reported by serde_ignored.
    for (yaml, path) in [
        ("server: { adress: x }", "server.adress"),
        (
            "server: { management: { address: x, adress: y } }",
            "server.management.adress",
        ),
        (
            "messaging: { nats: { tls: { caa: x } } }",
            "messaging.nats.tls.caa",
        ),
        (
            "server: { endpoints: { probes: { enable: true } } }",
            "server.endpoints.probes.enable",
        ),
        (
            "server: { endpoints: { metrics: { auth: { username: a, password: b, user: c } } } }",
            "server.endpoints.metrics.auth.user",
        ),
        (
            "telemetry: { logs: { stdout: { colour: true } } }",
            "telemetry.logs.stdout.colour",
        ),
        (
            "messaging: { nats: { auth: { passwd: x } } }",
            "messaging.nats.auth.passwd",
        ),
        (
            "messaging: { inbound: { subscriptions: [{ subject: a, retries: 2 }] } }",
            "messaging.inbound.subscriptions.0.retries",
        ),
        (
            "persistence: { postgres: { pool: 3 } }",
            "persistence.postgres.pool",
        ),
        ("objects: { bucket: x }", "objects.bucket"),
        ("security: { polices: {} }", "security.polices"),
        ("sevice_name: x", "sevice_name"),
    ] {
        let unknown = unknown_server_keys(text(yaml)).unwrap();
        assert_eq!(unknown, [path], "{yaml}");
    }
    // `applications` is the service's own.
    assert!(
        unknown_server_keys(text("applications: { notes: { anything: 1 } }"))
            .unwrap()
            .is_empty()
    );

    // Refused by their structs, so the deserialisation fails.
    for yaml in [
        "server: { tls: { cert: a, key: b, certificate: c } }",
        "server: { grpc: { port: 1 } }",
        "server: { streams: { heartbeat: 1 } }",
        "server: { forwarded_client_cert: { proxies: [] } }",
        "security: { scopes: { stores: memory } }",
        "security: { identity: { userinfo: { url: 'https://x', retries: 1 } } }",
        "security: { identity: { attributes: { a: { type: string, form: [] } } } }",
        "security: { signed_keys: { keys: [{ kid: a, path: b, pem: c }] } }",
    ] {
        assert!(unknown_server_keys(text(yaml)).is_err(), "{yaml}");
    }
}
