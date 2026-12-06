//! A complete jenny service, laid out the way jenny expects.
//!
//! ```text
//! domain/          the hexagon — entities, value objects, events, the ports it owns
//! application/     use cases — orchestration, and nothing else
//! adapter/
//!   inbound/rest   HTTP in: DTOs, TryFrom, status codes
//!   inbound/grpc   gRPC in, with the `grpc` feature: the same use cases, on the same port
//!   inbound/events events in, from the bus and JetStream, as System[kitchen-sink/events]
//!   inbound/tasks  the clock in: a scheduled task, as System[kitchen-sink/tasks]
//!   outbound/      the driven side: an event publisher and the links between notes
//!                  (the note and attachment stores are jenny's)
//! main.rs          the composition root — the only file that knows every layer
//! ```
//!
//! Run it:
//!
//! ```sh
//! cargo run --example kitchen-sink --features server -- --config-path examples/kitchen-sink/config.yaml
//! ```
//!
//! That keeps the notes in memory. With the `persistence` feature and a database URL
//! they live in Postgres instead, one `jsonb` row each, the table created at startup —
//! or, with `messaging` and `JENNY__MESSAGING__NATS__URL`, in a NATS key-value bucket:
//!
//! ```sh
//! docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=notes postgres:18
//! JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:notes@localhost/postgres \
//!   cargo run --example kitchen-sink --features server,persistence -- \
//!   --config-path examples/kitchen-sink/config.yaml
//!
//! docker run -d --rm -p 4222:4222 nats:2-alpine -js
//! JENNY__MESSAGING__NATS__URL=nats://localhost:4222 \
//!   cargo run --example kitchen-sink --features server,messaging -- \
//!   --config-path examples/kitchen-sink/config.yaml
//! ```
//!
//! A NATS that wants a client certificate or credentials takes them under
//! `messaging.nats.tls` and `messaging.nats.auth` (`JENNY__MESSAGING__NATS__TLS__CERT`, …);
//! nothing in this file changes, as the runtime builds the connection.
//!
//! Attachments stay in memory too, unless the `objects` feature and an `objects.url` put
//! them elsewhere — a directory is enough to try it, an S3 bucket in production:
//!
//! ```sh
//! JENNY__OBJECTS__URL=file:///tmp/notes \
//!   cargo run --example kitchen-sink --features server,objects -- \
//!   --config-path examples/kitchen-sink/config.yaml
//! ```
//!
//! Links between notes are kept in memory as well, or, with the `graph` feature and a
//! database that has Apache AGE, in a graph beside the notes:
//!
//! ```sh
//! docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=notes apache/age:release_PG18_1.8.0
//! JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:notes@localhost/postgres \
//!   cargo run --example kitchen-sink --features server,graph -- \
//!   --config-path examples/kitchen-sink/config.yaml
//! ```
//!
//! Health, metrics and OpenAPI share the API's port here. With
//! `JENNY__SERVER__MANAGEMENT__ADDRESS=[::]:8081` they move to a port of their own, at
//! the same paths, and port 8000 answers `/j/…` with 404
//! (`the_management_listener_takes_the_framework_endpoints` in the test); with
//! `security`, `/j/jwks.json`, `/j/keys`, `/j/me/profile` and `/j/scopes` stay on 8000.
//!
//! With the `security` feature and `security.signed_keys` set, the notes API wants a
//! key. The service mints them itself, offline with its own binary or over HTTP, and
//! verifies them with no lookup; Cedar (`policies/notes.cedar`, loaded through
//! `security.policies` and reloaded on change) decides what they may do, and
//! a key restricted to scopes or actions can do no more than those allow:
//!
//! ```sh
//! KEY=$(cargo run -q --example kitchen-sink --features server,security -- \
//!   --config-path examples/kitchen-sink/config.yaml keys mint --owner me \
//!   --scope notes --expires 1h --attr 'roles=["Writer"]')
//! curl localhost:8000/api/notes -H "authorization: ApiKey $KEY"   # 200
//! curl localhost:8000/j/jwks.json                                  # the public keys
//!
//! # With `revocation` (in memory here), the owner revokes the key, presenting it in
//! # full; $JTI is its `jti` claim. From then on it is refused.
//! curl -X DELETE localhost:8000/j/keys/$JTI -H "authorization: ApiKey $KEY" \
//!   -H 'content-type: application/json' -d "{\"key\": \"$KEY\"}"     # 204
//! curl localhost:8000/api/notes -H "authorization: ApiKey $KEY"   # 401
//! ```
//!
//! (uncomment `security` in `config.yaml` first; its key is a throwaway test key).
//!
//! With `security.identity` too, profiles live beside the notes, in the same store. A
//! caller sets what the schema lets users set — seen by Cedar only as
//! `principal.claimed.<name>` — and an admin writes the trusted rest through a route of
//! this service's own (the `X` below is any credential other than a signed key, such as
//! a hashed one from `api_keys`):
//!
//! ```sh
//! curl -X PATCH localhost:8000/j/me/profile -H "authorization: ApiKey $X" \
//!   -H 'content-type: application/json' -d '{"display_name": "Ada"}'   # 200, ETag "1"
//! curl -X PUT localhost:8000/api/profiles/alice -H "authorization: ApiKey $ADMIN" \
//!   -H 'content-type: application/json' -d '{"attributes": {"department": "editorial"}}'
//! ```
//!
//! With `security.scopes` too, scopes and memberships live beside the notes as well
//! (ADR-025). The notes are in `Scope::"notes"` (`policies/entities.json`), and a member
//! of that scope, or of one nested in it, may read them (`scope-members`); an `Admin`
//! manages them (`scope-admins`):
//!
//! ```sh
//! curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
//!   -H 'content-type: application/json' -d '{"id": "notes"}'                 # 201
//! curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
//!   -H 'content-type: application/json' -d '{"id": "editorial", "parents": ["notes"]}'
//! curl -X PUT localhost:8000/j/scopes/editorial/members/ada -H "authorization: ApiKey $ADMIN"
//! ADA=$(cargo run -q --example kitchen-sink --features server,security -- \
//!   --config-path examples/kitchen-sink/config.yaml keys mint --owner ada --expires 1h)
//! curl localhost:8000/api/notes -H "authorization: ApiKey $ADA"           # 200 now
//! ```
//!
//! The notes are in `Scope::"shared"` too, where membership alone grants nothing: a
//! `Delegate` there links the `@delegable` template `scope-reader` for a member, who may
//! then read them, and unlinks it again (ADR-025):
//!
//! ```sh
//! curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
//!   -H 'content-type: application/json' -d '{"id": "shared"}'
//! curl -X PUT localhost:8000/j/scopes/shared/members/grace -H "authorization: ApiKey $ADMIN"
//! DELEGATE=$(cargo run -q --example kitchen-sink --features server,security -- \
//!   --config-path examples/kitchen-sink/config.yaml keys mint --owner dee --expires 1h \
//!   --attr 'roles=["Delegate"]')
//! GRACE=$(cargo run -q --example kitchen-sink --features server,security -- \
//!   --config-path examples/kitchen-sink/config.yaml keys mint --owner grace --expires 1h)
//! curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 403: a member only
//! curl localhost:8000/j/scopes/shared/links -H "authorization: ApiKey $DELEGATE"   # what may be linked
//! curl -X POST localhost:8000/j/scopes/shared/links -H "authorization: ApiKey $DELEGATE" \
//!   -H 'content-type: application/json' \
//!   -d '{"template": "scope-reader", "principal": {"kind": "user", "id": "grace"}}'   # 201
//! curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 200 now
//! curl -X DELETE localhost:8000/j/scopes/shared/links/<id> -H "authorization: ApiKey $DELEGATE"
//! curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 403 again
//! ```
//!
//! With `streams` (and `security`, since opening a stream asks Cedar's `subscribe`), a
//! note's events, a scope's notes and a note's patches (a live note) arrive as
//! Server-Sent Events (ADR-022). A `Writer`
//! may follow the notes of `Scope::"notes"` (`stream-followers`); a reader who may `GET`
//! every note follows none. With `server.streams.source: bus`, the default, a stream
//! sees only the events of the replica its client is connected to:
//!
//! ```sh
//! WRITER=$(cargo run -q --example kitchen-sink --features server,security,streams -- \
//!   --config-path examples/kitchen-sink/config.yaml keys mint --owner wes --expires 1h \
//!   --attr 'roles=["Writer"]')
//! NOTE=$(curl -sX POST localhost:8000/api/notes -H "authorization: ApiKey $WRITER" \
//!   -H 'content-type: application/json' -d '{"title": "Followed"}' | jq -r .id)
//! curl -N localhost:8000/api/notes/$NOTE/events -H "authorization: ApiKey $WRITER"
//! curl -N 'localhost:8000/api/notes/events?scope=notes' -H "authorization: ApiKey $WRITER"
//! curl -N "localhost:8000/api/notes/$NOTE/changes?since=1" -H "authorization: ApiKey $WRITER"
//! ```
//!
//! With `websocket` too, a note's socket carries its events and takes renames, as
//! `{ "title": "…" }`. The handshake passes the gate and `subscribe`;
//! each message after it is authorized by the `rename` use case, which asks Cedar about
//! `rename` on the note (`note-renamers`), with the handshake's context:
//!
//! ```sh
//! websocat -H "authorization: ApiKey $WRITER" ws://localhost:8000/api/notes/$NOTE/socket
//! {"title": "Renamed"}     # {"renamed": "<NOTE>"}, then the note.updated frame
//! ```
//!
//! Then poke at it:
//!
//! ```sh
//! curl localhost:8000/j/health/ready
//!
//! ID=$(curl -sX POST localhost:8000/api/notes \
//!   -H 'content-type: application/json' \
//!   -d '{"title": "Shopping", "body": "milk"}' | jq -r .id)
//! OTHER=$(curl -sX POST localhost:8000/api/notes \
//!   -H 'content-type: application/json' -d '{"title": "Recipe"}' | jq -r .id)
//!
//! curl localhost:8000/api/notes                      # {"items": [...]}
//! curl -X PATCH localhost:8000/api/notes/$ID -H 'if-match: "1"' \
//!   -H 'content-type: application/json-patch+json' \
//!   -d '[{"op": "replace", "path": "/body", "value": "eggs"}]'  # 204, 412 once it moved on
//! curl -X PUT localhost:8000/api/notes/$ID/attachment -H 'content-type: text/plain' \
//!   --data-binary 'milk, eggs'                        # 204; GET returns the file
//! curl -X PUT localhost:8000/api/notes/$ID/links/$OTHER   # 204
//! curl localhost:8000/api/notes/$ID/links             # {"to": ["<OTHER>"], "from": []}
//! curl -X POST localhost:8000/api/notes/$ID/archive   # 204
//! curl -X POST localhost:8000/api/notes/$ID/archive   # 409, already archived
//! curl -X POST localhost:8000/api/notes -H 'content-type: application/json' \
//!   -d '{"title": "  "}'                              # 400, title must not be empty
//! ```
//!
//! With the `grpc` feature the same notes answer gRPC on the same port (`adapter::inbound::grpc`,
//! ADR-021). With `JENNY__SERVER__ENDPOINTS__GRPC_REFLECTION__ENABLED=true`, `grpcurl`
//! finds the service by itself:
//!
//! ```sh
//! grpcurl -plaintext localhost:8000 list
//! grpcurl -plaintext -d "{\"id\": \"$ID\"}" localhost:8000 notes.v1.Notes/Get
//! grpcurl -plaintext -d "{\"id\": \"$ID\", \"title\": \"Shopping\", \"expected_version\": 1}" \
//!   localhost:8000 notes.v1.Notes/Update        # FAILED_PRECONDITION once it moved on
//! ```
//!
//! With `streams` too, the note's streams above are gRPC methods as well,
//! `notes.v1.Notes/WatchEvents` and `notes.v1.Notes/Watch`, opened by the same
//! `subscribe` check (see `adapter::inbound::grpc` for the `grpcurl` lines).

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
/// else memory. The runtime creates the graph before serving.
fn note_links(server: &mut JennyServer) -> anyhow::Result<Arc<dyn NoteLinks>> {
    #[cfg(feature = "graph")]
    if let Some(postgres) = server.postgres()? {
        let graph = postgres.graph("notes");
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
    #[cfg(feature = "messaging")]
    let events: Events = {
        server.subscribe(adapter::outbound::events::EventLogListener)?;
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
