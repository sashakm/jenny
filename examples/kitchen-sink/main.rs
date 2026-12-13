//! A complete jenny service, laid out the way jenny expects.
//!
//! What it shows, how to run it and how it is tested: `examples/kitchen-sink/README.md`.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use jenny::Events;
use jenny::domain::ValueKind;
use jenny::memory::{Memory, MemoryBlobs};
use jenny::rest::RestAdapter;
use jenny::server::JennyServer;
use serde::Deserialize;

#[cfg(not(feature = "messaging"))]
use adapter::outbound::events::EventLog;
use adapter::outbound::links::MemoryLinks;
use application::Notes;
use domain::model::Note;
use domain::port::{Attachments, NoteLinks, NoteStore};

/// This service's own configuration, read from `applications.my-notes`. The framework
/// imposes no schema on it — the shape below is entirely ours.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct NotesConfig {
    greeting: String,
    /// The JetStream stream archive requests arrive on. jenny never creates streams, so
    /// the request handler is only registered when one is named (and NATS configured).
    #[cfg_attr(not(feature = "messaging"), allow(dead_code))]
    requests_stream: Option<String>,
    /// A store of hashed API keys, for callers who mint signed ones over HTTP: a signed
    /// key cannot mint another.
    #[cfg(feature = "security")]
    api_keys: Option<jenny::security::authentication::api_key::ApiKeyConfig>,
}

impl Default for NotesConfig {
    fn default() -> Self {
        Self {
            greeting: "hello from the built-in default".to_string(),
            requests_stream: None,
            #[cfg(feature = "security")]
            api_keys: None,
        }
    }
}

/// What a note listing may sort and filter on, and what each attribute holds.
///
/// The security boundary for client-supplied criteria: a listing that names anything
/// else is refused before it reaches the data, so `filter=…` cannot become a question
/// about a field the API never shows. Every store takes the same list.
const QUERYABLE: [(&str, ValueKind); 3] = [
    ("title", ValueKind::Text),
    ("body", ValueKind::Text),
    ("archived", ValueKind::Bool),
];

/// Where notes live, from configuration: Postgres when `persistence.postgres.url` is set
/// (with the `persistence` feature), else a NATS key-value bucket when
/// `messaging.nats.url` is (with `messaging`; TLS and credentials come from the rest of
/// `messaging.nats`), else memory.
///
/// One line each, because a store needs nothing but the aggregate's serde derives and
/// every store takes the same allowlist; the runtime prepares the table or the bucket
/// and reports its readiness.
fn note_store(server: &mut JennyServer) -> anyhow::Result<Arc<NoteStore>> {
    #[cfg(feature = "persistence")]
    if let Some(postgres) = server.postgres()? {
        return Ok(Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)));
    }
    #[cfg(feature = "messaging")]
    if let Some(nats) = server.nats() {
        return Ok(Arc::new(nats.kv::<Note>().queryable(QUERYABLE)));
    }
    let _ = server;
    Ok(Arc::new(Memory::<Note>::new().queryable(QUERYABLE)))
}

/// Where attachments live: an object store when `objects.url` is set (with the
/// `objects` feature) — an S3 bucket, a directory — else memory.
fn attachments(server: &mut JennyServer) -> anyhow::Result<Arc<Attachments>> {
    #[cfg(feature = "objects")]
    if let Some(objects) = server.objects()? {
        return Ok(objects);
    }
    let _ = server;
    Ok(Arc::new(MemoryBlobs::new()))
}

/// Where links between notes live: an Apache AGE graph named `notes`, in the same
/// database as the notes, with the `graph` feature and `persistence.postgres.url` set,
/// else memory. The runtime creates the graph and its labels before serving, so the
/// first links, however many arrive at once, do not race to make them.
fn note_links(server: &mut JennyServer) -> anyhow::Result<Arc<dyn NoteLinks>> {
    #[cfg(feature = "graph")]
    if let Some(postgres) = server.postgres()? {
        let graph = postgres
            .graph("notes")
            .vertex_labels(["Note"])
            .edge_labels(["LINKS_TO"]);
        return Ok(Arc::new(adapter::outbound::links::GraphLinks::new(graph)));
    }
    let _ = server;
    Ok(Arc::new(MemoryLinks::default()))
}

/// What the notes API is gated with, when keys are required, and the profile use cases
/// for the admin route.
#[cfg(feature = "security")]
struct Gate {
    authenticator: Arc<dyn jenny::Authenticator>,
    authorizer: Arc<dyn jenny::Authorizer>,
    profiles: Option<jenny::security::UserProfiles>,
}

/// Where profiles live: in the store the notes use, so in Postgres, NATS or memory by
/// the same configuration. `identity_authenticator` reads them, so this comes first.
#[cfg(feature = "security")]
fn profiles(server: &mut JennyServer) -> anyhow::Result<()> {
    use jenny::domain::Profile;
    use jenny::port::StoreProfiles;
    #[cfg(feature = "persistence")]
    if let Some(postgres) = server.postgres()? {
        server.with_profiles(StoreProfiles::new(postgres.documents::<Profile>()))?;
        return Ok(());
    }
    #[cfg(feature = "messaging")]
    if let Some(nats) = server.nats() {
        server.with_profiles(StoreProfiles::new(nats.kv::<Profile>()))?;
        return Ok(());
    }
    server.with_profiles(StoreProfiles::new(Memory::<Profile>::new()))?;
    Ok(())
}

/// With `security.scopes` configured, where scopes, memberships and policy links live:
/// beside the notes, as profiles are. The authorizer from `security.policies` then sees
/// scopes as entity parents and links the delegable templates as the links say, and
/// `<framework_path>/scopes` manages both (ADR-025).
#[cfg(feature = "security")]
fn scopes(server: &mut JennyServer) -> anyhow::Result<()> {
    use jenny::domain::{Membership, PolicyLink, Scope};
    use jenny::port::{StorePolicyLinks, StoreScopes};
    if server.config().security.scopes.is_none() {
        return Ok(());
    }
    #[cfg(feature = "persistence")]
    if let Some(postgres) = server.postgres()? {
        let scopes = StoreScopes::new(
            postgres.documents::<Scope>(),
            postgres.documents::<Membership>(),
        );
        server.with_scopes(scopes)?;
        server.with_policy_links(StorePolicyLinks::new(postgres.documents::<PolicyLink>()))?;
        return Ok(());
    }
    #[cfg(feature = "messaging")]
    if let Some(nats) = server.nats() {
        server.with_scopes(StoreScopes::new(
            nats.kv::<Scope>(),
            nats.kv::<Membership>(),
        ))?;
        server.with_policy_links(StorePolicyLinks::new(nats.kv::<PolicyLink>()))?;
        return Ok(());
    }
    server.with_scopes(StoreScopes::new(
        Memory::<Scope>::new(),
        Memory::<Membership>::new(),
    ))?;
    server.with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))?;
    Ok(())
}

/// With `security.signed_keys` configured, every request needs a key: a signed one, or
/// a hashed one from `applications.my-notes.api_keys`. Cedar decides what it may do.
/// Without, the API stays open, as in the rest of this example.
///
/// With `security.identity.attributes` (see `config.yaml`), a principal carries only
/// the attributes declared there: an `email` only when the key or token also says
/// `email_verified: true`, so `readers` cannot be met with an unverified one. A stored
/// profile supplies the rest: a `department` an admin wrote, and the `display_name` the
/// user set, which policies see only as `principal.claimed.display_name`. A key minted
/// over `POST /j/keys` carries a snapshot of its owner, claimed values kept apart;
/// `department` is `on_api_key: reread`, so a key loses it once its owner does, within
/// the profile cache's `cache_ttl`.
///
/// The authenticator also gates `POST /j/keys`, so this runs before the routes. The
/// authorizer is the server's already, from `security.policies`, so tasks and event
/// handlers are asked through it whenever they are registered.
#[cfg(feature = "security")]
fn security(server: &mut JennyServer, config: &NotesConfig) -> anyhow::Result<Option<Gate>> {
    use jenny::security::AuthenticationConfig;

    let Some(keys) = server.signed_keys() else {
        return Ok(None);
    };
    // With `server.tls` and `client_auth`, add `.with_certificates_enabled(…)` too, or a
    // client that presents a certificate and no header is answered 401: the
    // `server.certificates()?` from `security.certificates`, with a `CertificateUsers`
    // resolver attached (`with_users`) when its `user_issuers` list CAs whose
    // certificates are people's (ADR-023 Decisions 6).
    let mut authentication = AuthenticationConfig::default().with_signed_keys_enabled(keys);
    if let Some(api_keys) = &config.api_keys {
        authentication = authentication.with_api_key_enabled(api_keys.auth_context_config()?);
    }
    // Before the authenticator is wrapped, which reads them.
    profiles(server)?;
    // Before `bind` first loads the policies, which then check the schema for `Scope`.
    scopes(server)?;
    // Without `security.identity`, this is `authentication` itself.
    let authenticator = server.identity_authenticator(Arc::new(authentication));
    // From `security.policies`, with the identity schema; already the server's
    // authorizer, so tasks and event handlers are asked through it too. `bind` loads it.
    let Some(policies) = server.policies() else {
        anyhow::bail!(
            "with `security.signed_keys`, this example wants `security.policies`: see config.yaml"
        );
    };
    let authorizer: Arc<dyn jenny::Authorizer> = policies.clone();
    server.with_authenticator(authenticator.clone());
    Ok(Some(Gate {
        authenticator,
        authorizer,
        profiles: server.user_profiles(),
    }))
}

/// Wire the service together.
///
/// Read it top to bottom and you have the entire dependency graph: driven adapters
/// first, then the use cases that depend on them, then the driving adapter that
/// depends on those. Every arrow points inward. There is no container, and nothing is
/// resolved at runtime — if it is not here, it does not exist.
///
/// Shared by `main` and the integration test, so the test exercises the real wiring.
fn build(mut server: JennyServer) -> anyhow::Result<JennyServer> {
    let config: NotesConfig = server.context().app_section("my-notes").unwrap_or_default();
    tracing::info!("my-notes says: {}", config.greeting);
    #[cfg(feature = "security")]
    let security = security(&mut server, &config)?;

    // --- driven adapters: the outside world, as the domain's ports see it ----------
    let store = note_store(&mut server)?;
    let attachments = attachments(&mut server)?;
    let links = note_links(&mut server)?;

    // With the `messaging` feature the runtime has already started an in-process bus,
    // so `Events` comes from it, carrying the headers `messaging.events.headers` turns
    // on, and one publish fans out to every listener. Without it, a publisher that
    // writes to the log satisfies the same port.
    //
    // With `server.streams.source: { nats: { stream } }` (and `messaging.nats.url`), every
    // event also leaves the process for that JetStream stream, as
    // `<stream>.<namespace>.<name>`, which must exist; the event streams follow those
    // subjects, so a client sees every replica's changes, not only its own replica's.
    #[cfg(feature = "messaging")]
    let events: Events = {
        server.subscribe(adapter::outbound::events::EventLogListener)?;
        if let jenny::server::StreamSource::Nats { stream } =
            server.config().server.streams.source.clone()
            && let Some(nats) = server.nats()
        {
            let namespace = server.namespace();
            server.subscribe(nats.gateway(stream, format!("{namespace}.*").as_str()))?;
        }
        server.events()?
    };
    #[cfg(not(feature = "messaging"))]
    let events = Events::new(Arc::new(EventLog));

    // Anything several adapters need can be shared through the context while wiring.
    server.context_mut().provide(store.clone());

    // --- application: use cases over those ports ----------------------------------
    let notes = Notes::new(store, attachments, links, events);

    // --- driving adapters: events and the clock in -----------------------------------
    // A bus handler, and, when a stream is configured, a JetStream consumer. Both run as
    // `System[kitchen-sink/events]`; the task runs as `System[kitchen-sink/tasks]`.
    #[cfg(feature = "messaging")]
    {
        // Topics are `<namespace>.<event name>`; the namespace defaults to the service name.
        let namespace = server.namespace();
        server.handle(
            &format!("{namespace}.note.archived"),
            adapter::inbound::events::audit_archived,
        )?;
        if let Some(stream) = config.requests_stream.as_deref()
            && server.nats().is_some()
        {
            server = server
                .register_messaging(adapter::inbound::events::requests(notes.clone(), stream)?);
        }
    }
    server = server.schedule(jenny::task::ScheduledTask::new(
        "note-count",
        adapter::inbound::tasks::NoteCount(notes.clone()),
        "0 0 * * * * *",
    )?);

    // --- driving adapter: HTTP in -------------------------------------------------
    // No mount path given, so it takes `server.api_path` from configuration, which
    // itself defaults to `/api`.
    //
    // It accepts JSON Patch, so every route with a GET and a PUT also answers PATCH,
    // derived from those two. Drop that line and the adapter is plainly
    // representational: PUT replaces, PATCH is 405.
    #[cfg(feature = "grpc")]
    let grpc_notes = notes.clone();
    // With `streams`, the notes' event streams follow the server's stream hub, and Cedar's
    // `subscribe` is declared for `Note` too when the policies have a schema.
    #[cfg(feature = "streams")]
    let feed = server.feed()?;
    #[cfg(feature = "streams")]
    let server = server.stream_resource_kinds(["Note"]);
    let rest = RestAdapter::new("my-notes")?
        .describe("Note taking")
        .accept_json_patch()?
        .mount(adapter::inbound::rest::routes(
            notes,
            #[cfg(feature = "streams")]
            feed.clone(),
        ))?;
    // Layered after mounting, and the authorization layer first, so it runs inside
    // authentication and sees the principal.
    #[cfg(all(feature = "security", feature = "grpc"))]
    let grpc_gate = security
        .as_ref()
        .map(|gate| (gate.authenticator.clone(), gate.authorizer.clone()));
    #[cfg(feature = "security")]
    let rest = match security {
        Some(gate) => {
            let rest = match gate.profiles {
                Some(profiles) => rest.mount(adapter::inbound::profiles::routes(profiles))?,
                None => rest,
            };
            rest.layer(jenny::rest::security::Authorization::new(gate.authorizer))
                .layer(jenny::rest::security::Authentication::required(
                    gate.authenticator,
                ))
        }
        None => rest,
    };

    #[cfg(feature = "grpc")]
    let server = {
        // The same adapter and resource names as the REST routes: one `Resource` entity,
        // so one Cedar policy, for both protocols. Served on the API's port, routed by
        // `content-type: application/grpc`, unless `server.grpc.address` is set.
        let grpc = jenny::grpc::GrpcAdapter::new("my-notes")?
            .contract(adapter::inbound::grpc::contract())
            .mount(
                "notes",
                adapter::inbound::grpc::service(
                    grpc_notes,
                    #[cfg(feature = "streams")]
                    feed,
                ),
            )?;
        #[cfg(feature = "security")]
        let grpc = match grpc_gate {
            Some((authenticator, authorizer)) => grpc
                .authenticate(jenny::grpc::security::Authentication::required(
                    authenticator,
                ))
                .authorize(jenny::grpc::security::Authorization::new(authorizer)),
            None => grpc,
        };
        server.register_grpc(grpc)?
    };

    server.register(rest)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
