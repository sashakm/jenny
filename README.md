# <img src="https://raw.githubusercontent.com/sashakm/jenny/main/docs/media/Logo/jenny-logo.svg" alt="" height="80" align="center"> jenny

A pragmatic hexagonal webservice framework for Rust.

[![CI](https://github.com/sashakm/jenny/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/sashakm/jenny/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/sashakm/jenny/graph/badge.svg?branch=main)](https://codecov.io/gh/sashakm/jenny)
[![crates.io](https://img.shields.io/crates/v/jenny.svg)](https://crates.io/crates/jenny)
[![docs.rs](https://img.shields.io/docsrs/jenny)](https://docs.rs/jenny)
[![dependency status](https://deps.rs/repo/github/sashakm/jenny/status.svg)](https://deps.rs/repo/github/sashakm/jenny)
[![MSRV](https://img.shields.io/badge/MSRV-1.94-blue.svg)](https://github.com/sashakm/jenny/blob/main/Cargo.toml)
[![downloads](https://img.shields.io/crates/d/jenny.svg)](https://crates.io/crates/jenny)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](https://github.com/rust-secure-code/safety-dance/)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

## The one rule

**Dependencies point inward.** The domain depends on nothing external. Infrastructure
depends on the domain, never the reverse.

jenny is a single workspace on purpose — the layering is a design rule, not a crate
boundary, and it is upheld by code review. What the framework does is make the
inward-pointing version the easy one to write: its own module tree encodes the ring
each item belongs to, so a misplaced dependency is visible in the `use` statement that
introduces it.

```
  HTTP ─┐
  gRPC ─┼─▶ adapter/inbound ──▶ use case ──▶ domain
  bus  ─┤     DTO -> command        │          entities · rules · events
  cron ─┘                           │
                                    ▼
                             outbound ports          ← traits the domain owns
                       store · event publisher · storage
                                    │
                            adapter/outbound         ← infrastructure
                    postgres · eventbus · object store
```

## Ports are traits, adapters are impls

| Term | In jenny |
|---|---|
| **Driving (inbound) port** | a use case — a method on a plain struct, observed by `#[jenny::use_cases]` |
| **Driving adapter** | `Routes` (REST), `MessagingAdapter`, `Task` — translates a protocol into a use-case call |
| **Driven (outbound) port** | [`Store<A>`] for aggregates (extended by your own port when the domain needs its own queries), `Blobs` for files, plus `EventPublisher`, `Authenticator`, `Authorizer` |
| **Driven adapter** | the implementation: an in-memory or database store, the event bus, JWT verification |
| **Composition root** | `JennyServer` — the only place that knows every layer |

Use cases hold their ports as `Arc<dyn Trait>`. Every port is `#[async_trait]`, which
boxes each call's future whatever the dispatch, so a generic parameter would buy one
saved vtable lookup and cost a type parameter on every handler.

## Project layout

The layout a jenny service is expected to have — mirrored exactly by
[`examples/basic`](examples/basic), which is what `cargo jenny new` generates:

```
src/
  domain/
    model/          entities and value objects; invariants enforced by smart
                    constructors and types, so illegal states cannot be built
    event/          domain event definitions — no dispatch
    service/        cross-aggregate rules and fine-grained authorization
    port/           the outbound traits the domain owns
  application/      use cases; load, change, save through Store, publish what was raised
  adapter/
    inbound/        driving: rest · grpc · events · tasks
    outbound/       driven: persistence · storage · eventbus · telemetry · security
  main.rs           composition root: hand-wired, no DI container
```

Two notes on that tree. `in`/`out` are the usual diagram labels but `in` is a Rust
keyword, so `inbound`/`outbound` it is. And there is no `domain/port/in/` — an inbound
port is a method signature, and nothing more is needed.

### What goes where

| Concern | Belongs in |
|---|---|
| Input **format** validation | inbound adapter — the `TryFrom<Dto> for Command` *is* the validation |
| Business / invariant validation | the domain — [`Validate`], or a newtype that cannot hold a bad value |
| Credential extraction | inbound adapter (differs per protocol) |
| Credential **verification** | driven adapter, behind [`Authenticator`] |
| Coarse endpoint authorization | inbound adapter, via [`Authorizer`] |
| Data-dependent authorization | the domain, via `Context::authorize` — written once, enforced on every transport |
| Protocol status mapping | inbound adapter — `DomainError` → HTTP or gRPC status |

What makes REST, gRPC and a message consumer interchangeable drivers is that each
converts into the same domain command — the convergence is on the command. One `Dto`
serves REST and gRPC alike (ADR-021): with `protobuf` it is a protobuf message too, its
`.proto` derived and checked against a committed copy.

## Quick start

```toml
[dependencies]
jenny = { version = "0.1", features = ["server"] }
```

A driving adapter is a function that returns routes. No trait to implement:

```rust,ignore
// adapter/inbound/rest.rs
use jenny::rest::{ApiResult, Body, Ctx, Listing, Routes, StatusCode};
use jenny::{Dto, Validate};

/// One set of constraints; `Validate` and the OpenAPI schema both come from it.
#[derive(serde::Deserialize, Dto)]
struct NoteRequest {
    #[dto(not_empty, max_len = 120, example = "Shopping")]
    title: String,
    #[dto(max_len = 10_000)]
    body: String,
}

/// The TryFrom is the input validation.
impl TryFrom<NoteRequest> for CreateNote {
    type Error = DomainError;
    fn try_from(dto: NoteRequest) -> Result<Self, Self::Error> {
        dto.validate()?;                                  // format rules
        Ok(CreateNote { title: NoteTitle::new(dto.title)?, body: dto.body })
    }
}

async fn create(
    State(notes): State<Notes>,
    cx: Ctx,
    Body(dto): Body<NoteRequest>,                       // JSON (and protobuf, ADR-021)
) -> ApiResult<(StatusCode, Body<Created>)> {
    let id = notes.create(dto.try_into()?, &cx).await?;
    Ok((StatusCode::CREATED, Body(Created { id: id.as_uuid() })))
}

/// `Listing` is paging, sorting and filtering, parsed and validated.
async fn list(
    State(notes): State<Notes>,
    listing: Listing,
    cx: Ctx,
) -> ApiResult<Body<NoteList>> {
    let items = notes.list(&listing, &cx).await?.iter().map(Into::into).collect();
    Ok(Body(NoteList { items }))                        // a message, not a bare array
}

pub fn routes(notes: Notes) -> Routes {
    Routes::new("notes")
        .get("/notes", list)
        .post("/notes", create)
        .get("/notes/{id}", fetch)
        .with_state(notes)
}
```

A use case takes a domain command plus the invocation [`Context`] — no envelope to
unwrap, and the same signature whether the call arrived over HTTP, off a queue, or
from the clock. `Store::change` is load, apply a domain method, save with a version
check, in one call:

```rust,ignore
// application/notes.rs
#[derive(Clone)]
pub struct Notes {
    notes: Arc<dyn Store<Note>>,
    events: Events,
}

#[jenny::use_cases]                         // a span and a duration metric per method
impl Notes {
    pub async fn create(&self, cmd: CreateNote, cx: &Context) -> DomainResult<NoteId> {
        let (note, created) = Note::create(cmd.title, cmd.body);
        let note = self.notes.add(note, created).raising(&self.events, cx).await?;
        Ok(note.id())
    }

    pub async fn archive(&self, id: NoteId, cx: &Context) -> DomainResult<()> {
        self.notes.change(&id, Note::archive).raising(&self.events, cx).await?;
        Ok(())
    }

    pub async fn edit(&self, id: NoteId, cmd: EditNote, expected: Option<Version>,
                      cx: &Context) -> DomainResult<()> {
        self.notes
            .change(&id, |note| note.edit(cmd.title, cmd.body))
            .expecting(expected)                // If-Match: 412 when it moved on
            .raising(&self.events, cx)
            .announcing_changes()               // also `note.updated`, with the patch
            .await?;
        Ok(())
    }
}
```

`.raising(…)` publishes what the domain method returned *with* the write. With a
Postgres store and `persistence.postgres.outbox: true`, the aggregate and its events are
committed in one transaction and a relay forwards the events to the bus, so a crash can
lose neither one without the other; any other store publishes right after the write.

The aggregate derives serde and `Aggregate`, and its value objects deserialise through
their constructors — so a store needs no mapping code, and stored data that breaks an
invariant fails to load instead of becoming a state the domain would never build.

And `main` is the dependency graph, readable top to bottom:

```rust,ignore
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = JennyServer::from_args(jenny::service!())?; // config + telemetry

    let store: Arc<NoteStore> = match server.postgres()? {        // driven adapter
        Some(postgres) => Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)),
        None => Arc::new(Memory::<Note>::new().queryable(QUERYABLE)),
    };
    let events = server.events()?;                    // the in-process bus (`messaging`)
    let notes = Notes::new(store, events);                            // application

    let rest = RestAdapter::new("my-notes")?                     // driving adapter
        .accept_json_patch()?
        .mount(adapter::inbound::rest::routes(notes))?;           // mounts at /api

    server.register(rest)?.run().await
}
```

Run the real thing:

```sh
cargo run --example basic --features server -- --config-path examples/basic/config.yaml

curl localhost:8000/j/health/ready
curl -X POST localhost:8000/api/items -H 'content-type: application/json' \
  -d '{"name": "Shopping"}'
curl 'localhost:8000/api/items?sort=-name&filter=name:contains:shop&page_size=10'
```

[`examples/kitchen-sink`](examples/kitchen-sink) is the complete version of the notes
above — domain, use cases, both adapter directions, memory, Postgres or NATS from
configuration, attachments in memory or an object store, links between notes in memory
or an AGE graph, and an end-to-end test that boots the actual composition root
(`just test-postgres`, `just test-nats`, `just test-objects` and `just test-age` run it
against each backend too). It is jenny's testbed, not a pattern to copy whole.

### Examples

| Example | What it shows |
|---|---|
| [`basic`](examples/basic) | exactly what `cargo jenny new` generates: one resource with its value-object rule, a `Memory` store, REST CRUD and a listing, and its end-to-end test |
| [`kitchen-sink`](examples/kitchen-sink) | every backend and most of the framework in one service: Postgres, NATS, object storage, AGE, events, tasks, gRPC, streams and security |
| [`postgres`](examples/postgres) | a small shop with all its state in one Postgres: products in a `PgTable`, orders as `PgDocuments`, events through the outbox, a migration, and a task leased in `jenny_leases` that runs once per slot across replicas |
| [`feature-flags`](examples/feature-flags) | flags every replica shares, in a NATS key-value bucket: `ETag` and `If-Match` on its versions, and a greeting that reads its flag on each request |
| [`file-drop`](examples/file-drop) | a shared drop folder in an S3 bucket through the `Blobs` port: uploads keep their content type, `If-None-Match: *` and `If-Match` become conditional writes, listing by folder |
| [`follows`](examples/follows) | a small social graph on Apache AGE, in the same Postgres as the people: follows as edges behind a port of the domain's own, and suggestions two hops out, ranked, in one openCypher query |
| [`scoped-policies`](examples/scoped-policies) | a multi-tenant project tracker whose README is the guide to scoped Cedar policies (ADR-025): tenants, teams and projects as stored scopes, issues placed in them with `Resource::within`, grants through memberships and `@delegable` templates, a ceiling `forbid`, a key held to one project, policies reloaded at runtime, and merging scopes |
| [`identity`](examples/identity) | accounts and reports for users of a real OIDC provider (Keycloak, with the example's own realm): tokens verified against its JWKS, the identity attribute schema (claims, `userinfo`, the `claimed` namespace, `on_api_key`) behind a generated Cedar `User`, stored profiles at `/j/me/profile`, opaque tokens through introspection, and a signed key a user mints for a script, held to one action, then revokes |
| [`multi-protocol`](examples/multi-protocol) | one set of use cases served as HTTP with JSON, HTTP with protobuf and gRPC on one port (ADR-021): bookmarks whose `#[derive(Dto)]` types are the contract, the committed `.proto` rendered from them and checked for breaking changes, a retired field kept `reserved`, `ETag`/`If-Match` beside `expected_version`, 415 and 406, one Cedar policy over both protocols, gRPC health and reflection, and a test that writes in one protocol and reads in the others |
| [`streaming`](examples/streaming) | a live board of cards on NATS, streamed to clients of every replica over SSE, WebSocket and gRPC (ADR-022): a board's events of the listed kinds only, a live card's JSON Patches from the version read, moves sent over the WebSocket and authorized by the use case, heartbeats, `reset` on resume, per-principal limits, credential expiry and shutdown |
| [`helpdesk`](examples/helpdesk) | the integrated one: a multi-tenant support-ticket service on Postgres, NATS JetStream and S3 at once. Tenants and teams as stored scopes and Cedar policies over memberships, tickets as `jsonb` documents and agents as a table, events committed with each write and relayed to JetStream, a consumer that notifies idempotently with dead letters, a leased SLA task running as `System[helpdesk/tasks]`, attachments through `Blobs`, people's JWTs beside integrations' signed keys held to a tenant and `ticket.open`, a domain metric and a management listener |
| [`tasks`](examples/tasks) | a `TaskScheduler` on its own, outside the server runtime |

`basic` and `kitchen-sink` need the `server` feature, `postgres` also `persistence`,
`messaging` and `JENNY__PERSISTENCE__POSTGRES__URL`, `feature-flags` also `messaging`
and a NATS with JetStream (`messaging.nats.url`), `file-drop` also `objects` and an
S3 bucket (`JENNY__OBJECTS__URL` with the `AWS_*` variables), and `follows` also `graph`
and a Postgres with Apache AGE (`JENNY__PERSISTENCE__POSTGRES__URL`), while
`scoped-policies` needs `server` and `security` and no backend, and `identity` the same
and a Keycloak with its realm (`just test-identity` starts one), and `helpdesk` needs
`server`, `persistence`, `messaging`, `objects` and `security` and all three backends
(`just test-helpdesk` starts them); each takes
`--config-path examples/<name>/config.yaml`. Each example's `README.md` (the helpdesk's
module doc, in `main.rs`, which the website's tutorial quotes) says what it shows, how
to run it and how it is tested; the kitchen sink's lists the features and
environment each backend needs.

### Two REST modes

An adapter is plainly representational unless told otherwise: `PUT` replaces, `PATCH` is
`405`. With `.accept_json_patch()?` it also takes RFC 6902 JSON Patch on every route that
has a `GET` and a `PUT` — derived from those two, so there is no `PATCH` handler to write.
A patch is applied to what `GET` returns and handed to `PUT`, so it gets the same
validation and use case; changing a field the `PUT` ignores is `422`, not a silent no-op.

Writes are conditional when a client wants them to be. `Versioned` sends a store version
as the `ETag`, `IfMatch` hands `If-Match` to the use case, and the store's
compare-and-swap refuses a stale write with `412`:

```rust,ignore
async fn update(State(notes): State<Notes>, Path(id): Path<Uuid>,
                IfMatch(expected): IfMatch, cx: Ctx, Body(dto): Body<NoteRequest>)
    -> ApiResult<StatusCode>
{
    notes.edit(NoteId::from_uuid(id), dto.try_into()?, expected, &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

## Storage

Use cases hold a `Store<A>`, and which one they get is a line in the composition root.
`Memory<A>` needs nothing; with the `persistence` feature and
`persistence.postgres.url` set, `PgDocuments<A>` keeps each aggregate as one `jsonb`
row. Both take the same allowlist, and neither needs mapping code, because the aggregate
derives serde:

```rust,ignore
const QUERYABLE: [(&str, ValueKind); 2] = [("title", ValueKind::Text), ("archived", ValueKind::Bool)];

let notes: Arc<dyn Store<Note>> = match server.postgres()? {
    Some(postgres) => Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)),
    None => Arc::new(Memory::<Note>::new().queryable(QUERYABLE)),
};
```

```yaml
persistence:
  postgres:
    url: postgres://notes:secret@db/notes   # better: JENNY__PERSISTENCE__POSTGRES__URL
    max_connections: 10
    outbox: true      # events committed with their write, relayed to the bus (`messaging`)
```

The runtime does the rest before it binds its socket. It runs your migrations
(`postgres.migrate(sqlx::migrate!())`), creates the document tables under an advisory
lock so replicas can start together, and adds `postgres` to `/j/health/ready`. Every
save is a compare-and-swap on the version; listings filter, sort and page inside the
database. For data other systems query relationally, `postgres.table::<Note>("notes")`
is the same store over a table of your own with a column per field.

Services that already run NATS can keep aggregates in a JetStream key-value bucket
instead: with the `messaging` feature and `messaging.nats.url` pointing at a NATS with
JetStream enabled (`nats-server -js`), `server.nats()` hands out a connection and
`nats.kv::<Session>()` a store in the bucket `<namespace>-session`, created before the
server starts. Versions, conditional writes and listings behave exactly as in memory —
listing reads every key, so it suits hundreds of aggregates, not millions.

That connection is the service's only one: `nats.gateway("my-notes", "my-notes.*")`
forwards events to JetStream over it, with the same credentials. `messaging.nats`
secures it and says who the service is (ADR-031): a client certificate first, or a
`.creds` file, an NKey, a user and password, or a token.

```yaml
messaging:
  nats:
    url: tls://nats-1:4222,tls://nats-2:4222
    refresh_interval: 30              # seconds between looks at the files below
    tls:                              # present, even empty: TLS on every server
      ca: /etc/nats-tls/ca.crt        # default: the system's roots
      cert: /etc/nats-tls/tls.crt     # mTLS; the server maps the subject to a user
      key: /etc/nats-tls/tls.key
      # handshake_first: true         # for a server with `handshake_first`
      # server_name: nats.internal    # when the URL names an IP address
    auth:                             # at most one of:
      creds: /etc/nats/service.creds  # user JWT + NKey seed
      # nkey: …                       # JENNY__MESSAGING__NATS__AUTH__NKEY
      # user: notes                   # with password: JENNY__MESSAGING__NATS__AUTH__PASSWORD
      # token: …                      # JENNY__MESSAGING__NATS__AUTH__TOKEN
```

Certificates, keys and `.creds` are paths, read again at each connect. The runtime
looks at them every `refresh_interval` seconds and reconnects once a rotated set is
complete — the key belongs to the certificate, the `.creds` file holds a seed — so
cert-manager can renew them under a running service. Whenever `url` is set, the runtime
connects before it binds, so a server that refuses the service stops it at startup with
the server's reason. For credentials from elsewhere (Vault, a sidecar),
`server.nats_options(|options| …)` adjusts or replaces the `ConnectOptions` before
`server.nats()`.

Files are not aggregates, so they have a port of their own: `Blobs` — put (also only
if absent, or only if unchanged since an entity tag), get, list by path, delete, and
signed URLs that let a browser upload or download directly. With the `objects` feature,
`objects.url` picks the store and `server.objects()` hands it out:

```yaml
objects:
  url: s3://attachments/notes        # AWS S3, or anything S3-compatible
  options:                           # object_store's option names, over AWS_*
    endpoint: http://localhost:9000
    conditional_put: etag            # only if the service writes conditionally
```

On AWS the URL is enough; credentials come from the role, as for any AWS SDK. Over S3
the conditional writes are refused until `conditional_put: etag` turns them on: a
server that ignored their headers would overwrite instead, and nothing could tell.
`file:///var/lib/blobs` and `memory://` need no infrastructure, and
`jenny::memory::MemoryBlobs` keeps the same contract in tests. A blob that passes
through the service is bounded by `server.body_limit` (256 KiB by default); a signed URL
is the way around it for anything larger. The example keeps note attachments this way
(ADR-018).

A graph is for questions no store answers — what is connected to what — so its port is
your domain's own, and its adapter queries Apache AGE in the same Postgres. With the
`graph` feature, `postgres.graph("social")` hands out a graph the runtime creates before
serving. Queries are static Cypher: values are bound, and labels come from an
allowlist, because Cypher cannot take them as parameters. Each row decodes with serde:

```rust,ignore
let social = postgres.graph("social").identifiers(["KNOWS", "FOLLOWS"]);
let names: Vec<String> = social
    .cypher("MATCH (:Person {id: $id})-[:{{relation}}]->(f:Person) RETURN f.name")
    .bind("id", 7)
    .identifier("relation", "KNOWS")
    .fetch_all()
    .await?;
```

The kitchen sink keeps the links between notes this way, or in memory without a
database, and [`examples/follows`](examples/follows) a social graph with suggestions two
hops out (ADR-019).

## Scaffolding

```sh
cargo install cargo-jenny
cargo jenny new my-notes --features persistence,messaging
cargo jenny add resource order
cargo jenny add idp keycloak   # a dev identity provider, and tokens on the API
cargo jenny add agents   # AGENTS.md and CLAUDE.md for coding agents (or `new --agents`)
cargo jenny dev          # inside the project: the service and its dependencies, in containers
cargo jenny proto        # with --features grpc: write proto/<package>.proto; --check compares
```

`new` writes a project that compiles and passes `cargo test` immediately — the full
ring structure, a starter resource, `Cargo.toml`, `config.yaml`, `justfile`,
`Containerfile` (ADR-027) with a `.dockerignore` and a `renovate.json`, a Helm chart under
`deploy/helm/<name>/` with cert-manager certificates for the listeners, NATS and Postgres, a `compose.yaml` with
the services your features actually need plus the service itself under an `app` profile,
a `.devcontainer/devcontainer.json` for that same service, and an end-to-end test that
boots the real composition root. With `--features grpc` the resource is served over gRPC
too, on the same port and under the same Cedar resource, with a committed `.proto` that
`cargo jenny proto` rewrites and a contract test that fails on a breaking change (ADR-021).

`dev` runs the project's `compose.yaml` with the `app` profile (ADR-034): the service is
built from the `Containerfile`'s `dev` stage, runs from the mounted sources and restarts
when one changes, and reaches its dependencies by their compose names. It follows the
service's logs until Ctrl-C, which stops the containers; `--down` removes them and their
volumes, `--no-follow` returns once they are up, `--engine docker|podman` picks the
engine (Docker is tested, Podman best-effort), and arguments after `--` go to `compose
up`. It only shells out: `docker compose --profile app up --build` by hand, `just dev`,
or the IDE's dev container do the same, and host `cargo run` keeps working without it.

That dev environment talks TLS by default (ADR-034): a step-ca in `compose.yaml`
issues the certificates. The service serves HTTPS on `https://localhost:8000`, and its
health, metrics and OpenAPI on a management port, `https://localhost:8081`, that
requires a client certificate from the dev CA (the developer's is in
`.dev/certs/developer/`; `just ready` uses it). With `messaging` or `persistence`, NATS
requires the service's client certificate (mutual TLS) and Postgres refuses plaintext
from other hosts. The service's own certificates live an hour and are renewed in place
by a sidecar, so jenny's certificate reloading runs in every development session. The
files land in `.dev/certs/<name>/` in cert-manager's layout; compose sets the listeners'
TLS through the environment, so `just run` on the host stays plain HTTP. `new
--no-dev-tls` keeps the dev environment plaintext. The chart's `tls.listeners` does the
same in a cluster: a cert-manager certificate (or a Secret of yours) for `server.tls`
and `server.management.tls`, client CAs per listener, probes over HTTPS.

`new --idp keycloak|zitadel|dex` (which implies `security`) puts a dev identity
provider in `compose.yaml` (ADR-034), pre-seeded with clients and the users `alice` and
`bob`, and makes every route of the starter resource require its tokens (`OidcConfig`
under `applications.<project>.authentication`). Tokens name the provider as
`localhost`, the service fetches its keys from inside compose, and `just token` gets
one for alice; the project's own tests authenticate with an API key, so they need no
provider. `add idp <name>` adds the same provider to an existing project, editing
`compose.yaml`, `config.yaml` and the `justfile` as text; it adds only what is missing
when run again, refuses a second provider, and prints the `src/lib.rs` wiring, leaving
it and the tests to you.

`new --agents` also writes instructions for coding agents: an `AGENTS.md` of about a
hundred lines with the project's layout, the one rule, notes for the features and the
identity provider it was generated with, and which `just` recipes to run when, linking
to the [agents guide](https://sashakm.github.io/jenny/agents/) and
[`llms-full.txt`](https://sashakm.github.io/jenny/llms-full.txt) for the rest; and a
`CLAUDE.md` that only imports it. They are opt-in: without the flag neither is written.
`add agents` writes the same two files into an existing project, for the features its
`Cargo.toml` gives jenny, and refuses if either exists.

`add resource` stubs a vertical slice across every ring — aggregate, store port, use
cases, REST routes (and in a `grpc` project its gRPC service), tests — inserts the `mod` declarations, and prints the wiring
snippet rather than editing `src/lib.rs`, because the composition root is the one file
worth reading top to bottom.

### gRPC beside REST

With the `grpc` feature, the same use cases answer gRPC (ADR-021), over the same `Dto`
types and with no generated code:

```rust
let grpc = GrpcAdapter::new("my-notes")?          // the REST adapter's name
    .contract(notes_contract())                    // ProtoContract::new("notes.v1").message::<…>()
    .mount("notes", GrpcRoutes::service("notes.v1.Notes")
        .unary("Get", get)                         // async fn(State<Notes>, Context, NoteRef) -> GrpcResult<…>
        .with_state(notes))?                       // the REST resource's name: one Cedar Resource
    .authenticate(Authentication::required(authenticator))
    .authorize(Authorization::new(authorizer));
let server = server.register_grpc(grpc)?;
```

It shares the API port, where `content-type: application/grpc` reaches it before REST,
unless `server.grpc.address` (with `server.grpc.tls`) gives it one of its own. Calls get
the same credentials, Cedar (`Action::"/notes.v1.Notes/Get"` on
`GrpcService::"notes.v1.Notes"` in `Resource::"urn:my-notes:notes"`, merged into the
schema for you), request ids, trace context and `DomainError` statuses as requests. An
update carries `expected_version` as a field, and a listing REST's filter syntax in
string fields (`jenny::grpc::listing`). `examples/kitchen-sink/adapter/inbound/grpc.rs` is the
whole of it; `cargo jenny new --features grpc` generates it.

## What the runtime gives you

`JennyServer` loads configuration (YAML → environment → CLI), brings telemetry up,
mounts every registered adapter on one axum server, drives scheduled tasks, and shuts
down gracefully on `SIGTERM` or `SIGINT`: readiness turns 503 first, the listener stays
open for `server.shutdown_delay_seconds` so a load balancer can catch up, then in-flight
requests, scheduled runs and messages being handled get `server.shutdown_timeout_seconds`
to finish.

With several replicas, `tasks.lease` (`backend: memory | postgres | nats`, `ttl: 30`)
makes each slot of a scheduled task run on one replica only, the one that acquires its
lease; the run's `Context` carries a `TaskLease` with a fencing token, and
`ScheduledTask::per_replica()` keeps a task on every replica. `JennyServer::lease()`
hands the same `Lease` to services for leader election of their own (ADR-029). A lease
keeps a slot from running twice, not two slots apart: a run that outlasts its interval
can overlap the next slot's run on another replica, so pass the token on to what it
writes.

Its own endpoints live under `server.framework_path` (`/j`), namespaced away from
`server.api_path` (`/api`) so the framework can never collide with a route you wanted.
They come in groups, each configured under `server.endpoints.<group>`:

| Group | Path | |
|---|---|---|
| `probes` | `GET /j/health/live` | is the process alive — for the restart policy |
| `probes` | `GET /j/health/ready` | should it get traffic — for the load balancer |
| `status` | `GET /j/health/status` | what is mounted, both versions, every dependency's state |
| `metrics` | `GET /j/metrics` | Prometheus scrape (`telemetry-prometheus`), optionally behind Basic auth |
| `openapi` | `GET /j/openapi.json` | the API description (`openapi`) |
| `swagger` | `GET /j/swagger` | a browsable UI over that document, assets compiled in (`swagger-ui`); off by default, follows `openapi` |
| `public_status` | `GET /j/health/public` | `up`, `degraded` or `down` and nothing else; off by default |
| `jwks` | `GET /j/jwks.json` | the public signing keys of signed API keys (`security`, with `security.signed_keys`) |
| `keys` | `POST /j/keys`, `DELETE /j/keys/{jti}` | mint a signed API key (the same, with an authenticator and an authorizer); revoke one, with `security.signed_keys.revocation` |
| `profile` | `GET`, `PATCH /j/me/profile` | the caller's own `user_editable` attributes (`security`, with `with_profiles`, an authenticator and an authorizer) |
| `scopes` | `POST /j/scopes`, `GET`/`DELETE /j/scopes/{id}`, `PUT /j/scopes/{id}/parents`, `PUT`/`DELETE /j/scopes/{id}/members/{principal}`, `POST /j/scopes/{id}/merge`, `GET`/`POST /j/scopes/{id}/links`, `DELETE /j/scopes/{id}/links/{link}` | stored scopes, their members and the policy links delegated in them, each asking Cedar (`security`, with `with_scopes` or `security.scopes.store`, an authenticator and an authorizer; the links with `with_policy_links` or `security.scopes.store`) |
| `grpc_health` | none: `grpc.health.v1.Health` | `Check` and `Watch`, from the same readiness as `ready` (`grpc`) |
| `grpc_reflection` | none: `grpc.reflection.v1` and `v1alpha` | the services' descriptors, for `grpcurl` (`grpc`); off by default, and anonymous: it hands out the whole contract |

Every group has `enabled`, `listener` (`api` or `management`, and `grpc` for the gRPC
groups), `path` (replacing the default; not on the gRPC groups, as gRPC fixes each
method's) and `log_requests`; probes, status, public status, metrics and jwks are not
access-logged unless that is turned on. With `server.management.address` set (`[::]:8081`,
say), the groups move to a listener of their own at the same paths, and the API's port
answers `/j/…` with 404 whatever sits in front of it, except `jwks`, `keys`,
`profile` and `scopes`, which other services and callers need and so stay on the API's port unless given a `listener`. It stops last on shutdown, so
`/j/health/ready` reports `stopping` for the whole drain rather than refusing the
connection (ADR-020):

```yaml
server:
  management:
    address: "[::]:8081"
  endpoints:
    openapi: { listener: api, path: /docs/openapi.json }
    swagger: { enabled: true }
    public_status: { enabled: true, listener: api, path: /status }
    metrics:
      auth: { username: prometheus, password: change-me }
```

`/j/health/status` reports the framework version, your service's name and version (what
`jenny::service!()` read from your package, unless `service_name` / `service_version`
override it), and a check per dependency. The runtime registers checks
for what it owns — the OTLP endpoint, the in-process bus, the Postgres pool it built from
`persistence.postgres`, the NATS connection from `messaging.nats`, the object store
from `objects.url`. A pool you build yourself is one line:

```rust,ignore
server.register_health_check(DatabaseCheck::new("reporting-db", pool.clone()))
```

A REST adapter mounts at `server.api_path` unless it called `.at("/v2")`, which wins —
an operator moving the convention should not silently relocate a path a developer meant
specifically.

Configuration is layered file → env (`JENNY__SERVER__ADDRESS`) → flags. The framework
reads only `service_name`, `service_version`, `system`, `tasks`, `server`, `telemetry`,
`messaging`, `persistence` and `objects`; your
`applications.<name>` section passes through untyped, so no schema is imposed on it.

Failures are [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem documents —
including 404s and 405s, so every error a client can provoke has one shape:

```json
{ "type": "urn:jenny:problem:conflict", "title": "Conflict",
  "status": 409, "detail": "note is already archived",
  "instance": "urn:uuid:8f14e45f-ea1a-4a2c-9a1e-2d4c1f0b3a77" }
```

`instance` is the request id: the same id as the response's `x-request-id`, the request
span in your logs and traces, and `Context::request_id()`. An inbound `x-request-id`
UUID is kept, so a gateway's id survives the hop. A failed `Validate` lists each issue in
an `errors` member (`[{ "field": "title", "message": "must not be empty" }]`). Details of
5xx failures, with their whole cause chain, are logged rather than sent.

## Observability

Everything instruments with `tracing`; which backends receive it is configuration
(`telemetry`): stdout, OTLP to a collector over gRPC or HTTP (`telemetry-otlp`), or a
Prometheus scrape at `/j/metrics` (`telemetry-prometheus`). Services never depend on
OpenTelemetry (ADR-008). Logs reach Loki over OTLP, through Alloy or an OpenTelemetry
Collector; there is no direct push.

Each sink has a filter of its own, so a terminal shows readable `info` lines while the
collector gets `debug` records and spans:

```yaml
telemetry:
  logs:
    stdout: { format: pretty, level: info }  # pretty | compact | json; RUST_LOG syntax
    otlp:   { level: debug }                 # log records and spans exported over OTLP
  otlp:
    endpoint: "http://otel-collector:4317"
    protocol: grpc                           # or http (http/protobuf, port 4318)
  sampling:
    ratio: 1.0                               # parent-based; 0.0..=1.0
```

`RUST_LOG`, when set, replaces `logs.stdout.level` and nothing else; `--debug` sets it to
`debug`. A filter that does not parse, or a ratio outside `0.0..=1.0`, stops the service
at startup with the key named. With `telemetry-otlp`, a `pretty` or `compact` line inside
a span carries the first 8 hex digits of its trace id after the timestamp, and a `json`
line carries `trace_id` and `span_id` in full.

For a metric of your own, `jenny::metrics` makes counters, histograms, up-down counters
and gauges under your service's meter. Make one wherever is convenient, a `static`
included: it starts recording once telemetry is up.

```rust,ignore
use std::sync::LazyLock;
use jenny::metrics;

static ARCHIVED: LazyLock<metrics::Counter> = LazyLock::new(|| {
    metrics::counter("notes.archived", "{note}")   // the unit is required
        .description("Notes archived, by who asked")
        .build()
});

ARCHIVED.add(1, &[("by", "user")]);
```

Attribute values must come from a set fixed in code or configuration. **Never** an id,
a path or anything else from a request: each distinct value is a time series of its own.

The framework measures what it owns, with bounded labels and a span per operation that
never carries a value:

| Area | Metrics |
|---|---|
| use cases | `jenny.usecase.duration` by use case and outcome |
| REST | `http.server.request.duration`, `http.server.active_requests`, body sizes, by method, route template (`/api/notes/{id}`) and status |
| gRPC | `rpc.server.call.duration` by service, method (`other` for an undeclared one) and status code |
| Postgres | `db.client.operation.duration` by statement name and table, `db.client.connection.count` (idle, used) |
| outbox | `jenny.outbox.lag`, `jenny.outbox.delivered`, `jenny.outbox.failed` |
| stores | `jenny.store.operation.duration` by table, bucket or graph, operation and outcome |
| events | `jenny.events.published`, `.delivered`, `.handler_failures`, by event and `bus`/`jetstream`; `.dropped` (a bus event still unavailable, by `reason`) |
| security | `jenny.auth.failures` by reason, `jenny.authz.denials` by policy id and action, `jenny.identity.source.duration` by source (`introspection`, `userinfo`) and outcome |
| tasks | `jenny.task.duration`, `jenny.task.last_success`, `jenny.task.skipped` |
| runtime | `jenny.build.info` with both versions |

REST request spans are named `<METHOD> <route template>`. Every metric's unit, kind and
labels, and where each label's values come from, are in
[ADR-026](docs/adr/ADR-026-observability-day-two.md).

With `telemetry-otlp` a trace crosses service boundaries as W3C trace context. A request
carrying `traceparent` (and `tracestate`) continues the caller's trace; the events it
raises carry the context in their headers (`messaging.events.headers.trace`, on by
default), through the outbox, to every consumer:

```text
trace 0af7651916cd43dd8448eb211c80319c
└─ POST /api/notes/{id}/archive     the request span, child of the caller's span
   └─ notes.archive                 the use case; its context goes into the event
      ├─ documents.save             the commit, with the outbox row
      ├─ publish note.archived      the relay, a moment later, maybe on another replica
      └─ process note.archived      a bus handler or JetStream consumer, here or in
         └─ audit.record            another jenny service, and what it does
```

A malformed `traceparent` is ignored and the request starts a new trace; each scheduled
run starts one of its own. The request, relay and delivery spans are at `debug` level,
and the context hangs on them: the trace links across hops with `telemetry.logs.otlp.level:
debug` (or `info,jenny_server=debug,jenny_persistence=debug,jenny_messaging=debug`),
which leaves stdout at its own level.

## Listings

Collection endpoints take a `Listing` extractor: paging, sorting and filtering, parsed
and validated before a handler sees them.

```
GET /api/notes?page=2&page_size=20
              &sort=-created_at&sort=title
              &filter=status:eq:active&filter=title:contains:milk
```

`sort` and `filter` repeat. A sort is `field`, `-field` or `field:asc|desc`; a filter is
`field:check:value`, or `field:value` for equality, with checks `eq`, `begins`, `ends`,
`contains`, `gt` and `st`. The split is bounded, so a value may contain colons; a middle
token that is not a check is a 400 rather than a silent misparse.

**Filter paths are attacker-controlled**, so nothing executes one without an explicit
allowlist. Parsing rejects anything that is not a dotted identifier, and every store takes
the allowlist — each path with the `ValueKind` it holds, so `priority:gt:banana` is a 400
— before it will list anything. For a hand-written Postgres port, the SQL translator
takes it as a *required* argument; there is no API that skips it:

```rust,ignore
let columns = Columns::new("id", [                   // `id` breaks ties, so pages
    ("title",      "title",      ValueKind::Text),     // never overlap or skip rows
    ("created_at", "created_at", ValueKind::Timestamp),
]);
let sql = SqlCriteria::build(&criteria, &columns)?;   // identifiers from `columns`,
let statement = format!("SELECT … FROM notes{}", sql.tail());  // values bound, not
                                                     // interpolated
```

Every listing is paged: `page_size` defaults to 50 and may not exceed 1000, so in
Postgres a growing table never turns one request into a full scan. (The NATS store
reads every key to list; see above.)

## Crates

| Crate | Ring | Role |
|---|---|---|
| `jenny` | — | facade: feature-gated re-exports |
| `jenny-core` | domain + ports | the credential lifting both driving adapters call (`credentials`), the listing parser (`Criteria::from_query`), `Aggregate`, `DomainError`, `Validate`, `Principal` + `PrincipalKind` + `CredentialDescriptor`, `Credentials` (with `ClientCertificate`), `Urn`, `Context`, `Store`, `Blobs`, `Events` with `Headers`/`Enrich` (`Caller`, `Source`, `TraceContext`), the trace propagation hook (`trace`), the inbound extensions (`InboundEvent`, `EventCaller`, `RestoredCaller`), the outbound ports, `Lease` + `HeldLease` + `TaskLease`, `Profile` + `Profiles` + `StoreProfiles` (stored profiles over any store), `Scope` + `Membership` + `Scopes` + `StoreScopes` (stored scopes over any two stores) and the `ScopeAdmin` use cases (merging too, with `ScopePolicies`), `PolicyLink` + `PolicyLinks` + `StorePolicyLinks` + `DelegableTemplates` and the `Delegation` use cases, the `EventFeed` port with `MemoryFeed`, the transport-neutral stream pieces (`streams`: `EventStream`, `LiveResource` and `LiveVersions`, the `subscribe` check, `StreamLimits`, `StreamRuntime`, the stream metrics), `Memory`, `MemoryBlobs`, `MemoryLease`, tasks (`per_replica`, `with_lease`, `instance`), `service!()`; with `protobuf`, `proto` (`ProtoContract`, the descriptors, ADR-021) |
| `jenny-grpc` | driving adapter | tonic, no generated code: `GrpcRoutes` (unary and server-streaming methods over the same DTOs; with `streams`, event streams and live resources, ADR-022), `GrpcAdapter` (services under the REST resource names, one Cedar `Resource` for both), `GrpcRouter` (request ids, spans, `rpc.server.call.duration`, the same credentials and Cedar gate as REST), `GrpcError`, health and reflection (ADR-021) |
| `jenny-rest` | driving adapter | axum/tower: `RestAdapter`, `Routes` (with `streams`, `Routes::events` and `Routes::changes`, a live resource: Server-Sent Events; with `websocket`, `Routes::socket`: WebSocket, ADR-022), `Body` (JSON, and binary protobuf with `protobuf`, ADR-021), `Problem`, auth layers (an `Authorization` header, else a client certificate a trusted proxy forwarded or the connection verified) |
| `jenny-messaging` | both | `EventBus` (driven), `StreamHub` (the event feed, from the bus or a JetStream stream), `MessagingAdapter` + `JetStreamConsumer` and the inbound `Handler` dispatch (driving), the `Nats` connection (`NatsConnectionConfig`: TLS, credentials), NATS gateway, `NatsKv` store, `NatsLease` |
| `jenny-persistence` | driven adapter | Postgres: `Postgres` pool, `PgDocuments` and `PgTable` stores, `PgLease`, `OutboxRelay`, criteria to SQL, Apache AGE graphs (`graph`) |
| `jenny-objects` | driven adapter | `ObjectBlobs`: `Blobs` over S3 and compatibles, local files or memory |
| `jenny-security` | driven adapter | JWT, hashed and signed API-key and client-certificate authentication (`SignedKeys`, `CertificateAuthConfig`; users' certificates from listed CAs through a `CertificateUsers` resolver, ADR-023) with a revocation list over a `Store` (`RevocationList`), the key-algorithm policy (`KeyPolicy`), Cedar authorization with a credential's scopes enforced (`CedarAuthorizer`, policies from a `PolicySource` such as `PolicyFiles`, swapped atomically on reload), the identity attribute schema (`IdentitySchema`, `IdentityAuthenticator`, generated Cedar `User` and `Certificate` types, ADR-024), stored profiles (`CachedProfiles`, the `UserProfiles` use cases), stored scopes as Cedar entity parents (`CedarAuthorizer::with_scopes`, `ScopesCheck`, ADR-025; `@delegable` templates linked within a scope, `with_policy_links`, `link_ids`), `userinfo` (`Userinfo`) and token introspection of opaque tokens (`Introspection`) with per-token caches |
| `jenny-server` | composition root | runtime, the service identity, config, with `grpc` `register_grpc` (gRPC beside REST or on `server.grpc.address`, the `grpc_health`/`grpc_reflection` groups), the framework's endpoint groups (`server.endpoints`) on the API or a management listener (`server.management`), TLS and client certificates on either, reloaded when the files change (`server.tls`, `server.management.tls`), client certificates forwarded by trusted proxies (`server.forwarded_client_cert`), the CAs whose client certificates are users' (`security.certificates`, `certificates()`), hosting; `events()` with configured headers, with `streams` `feed()`, `server.streams` and `stream_resource_kinds`, bus handlers (`handle`), JetStream consumers, tasks and handlers as system principals (`with_authorizer`), task leases (`tasks.lease`, `lease()`); the Postgres pool, the NATS connection (`nats_options`) and the object store it builds; with `security`, signing keys (`security.signed_keys`), their JWKS, the mint and revoke endpoints, `keys mint` and `keys revoke`, and the revocation list's store and refresh; `security.identity.attributes` (`identity_schema`, `identity_authenticator`), `security.identity.userinfo` and `security.identity.introspection` (`introspection()`), stored profiles (`with_profiles`, `user_profiles`, `<framework_path>/me/profile`), Cedar policies from `security.policies` (`policies()`), reloaded until shutdown, and stored scopes (`with_scopes` or `security.scopes`, `scope_admin`, `<framework_path>/scopes`, the `scopes` readiness check) and policy links (`with_policy_links`, `policy_delegation`, `<framework_path>/scopes/{id}/links`) |
| `jenny-macros` | — | `Dto` (validation; the OpenAPI schema with `openapi`; with `protobuf`, a `prost::Message` and descriptor, ADR-021), `QueryFormat`, `Aggregate`, `DomainEvent`, `#[use_cases]` |
| `cargo-jenny` | — | `cargo jenny` scaffolding, and `cargo jenny dev` |

Features: `rest`, `server` (implies `rest`), `messaging`, `streams` (implies `messaging`), `websocket` (implies `streams`), `persistence`, `graph` (implies
`persistence`), `objects`, `security`, `openapi`, `protobuf`, `grpc` (implies `protobuf`
and `server`), `swagger-ui`, `telemetry-otlp` / `telemetry-prometheus`, `full`.

## Events

Aggregates raise events, and a use case hands them to the write that persists the
change — `change(…).raising(&events, cx)` — which publishes them through the
[`EventPublisher`] port. Behind that port the in-process bus fans one event
out to many independent listeners — an audit writer, a NATS forwarder, a mailer — each
its own small outbound effect. Nothing depends on listeners, so adding one is additive.

With the `messaging` feature the runtime starts and stops the bus for you, so wiring is
two calls in `main`:

```rust,ignore
server.subscribe(AuditLogWriter::new(pool.clone()))?;   // one listener
let events = server.events()?;                          // `Events`, for use cases
```

Saving and then publishing is two writes, and a crash between them loses the event.
With a Postgres store and `persistence.postgres.outbox: true` they are one: the events
are committed in the same transaction as the change, into `jenny_outbox`, and a relay the
runtime runs forwards them to the bus — in order, at least once, with
`FOR UPDATE SKIP LOCKED` so replicas never forward the same row (ADR-016). The use cases
do not change; any other store publishes right after the write.

Every envelope has its own id and can be correlated with the request that raised it
(`EventEnvelope::json(…)?.correlated_with(&cx)`). The bus carries both as message
headers, and the NATS forwarder passes them on, the id as `Nats-Msg-Id` so JetStream
drops a replayed duplicate.

Who raised an event goes with it when configured: `messaging.events.headers.caller`
writes `caller-subject` (always tagged with the caller's kind: `User[<id>]`,
`System[<service>/<component>]` for the service, `Certificate[<id>]` for a client
certificate's caller; an `envelope` handler refuses any other subject) and
`caller-actor` when someone acted on the subject's behalf (RFC 8693), `source` writes
`source-service` and `source-version`, and `trace`, on unless turned off, writes `traceparent` and `tracestate` (see Observability). `main` adds headers of
its own with `server.events()?.enriched_with(|cx: &Context, headers: &mut Headers| …)`.
They are written before the outbox stores the event, so a replay carries them too
(ADR-032).

Events come in through typed handlers, from the bus and from JetStream:

```rust,ignore
server.handle("my-notes.note.archived", audit::archived)?;       // the in-process bus
let requests = MessagingAdapter::new("note-requests", "notes.requests")?
    .stream("NOTES")                                             // must exist
    .on(SubjectBinding::new("archive"), archive_requested);      // a durable consumer
server = server.register_messaging(requests);
```

A handler gets the payload decoded into its DTO and a `Context` whose request id is the
event's correlation id, and runs as the service itself, `System[my-notes/events]` — a
principal no token can impersonate, which Cedar sees as `System::"my-notes/events"`.
Scheduled tasks run as `System[my-notes/tasks]` the same way (ADR-033). On JetStream a
failure is retried with backoff, then dead-lettered, as `messaging.inbound` says
(ADR-006); an `Unavailable` one (an authorizer that cannot decide now, or an identity
source that is down) is redelivered
after its `retry_after` however often, and never dead-lettered. On the in-process bus an
`Unavailable` failure is retried after its `retry_after` (at least 1 s), up to
`max_deliver` calls, without holding up the publisher, at most 1024 at a time, and given
up at the drain deadline on shutdown; an event dropped then is logged and counted in
`jenny.events.dropped`. Any other failure on the bus is
logged and not retried: a bus handler loses that event.

### Event streams

With the `streams` feature, clients follow events as Server-Sent Events (ADR-022). A
route declares the kinds it streams and what about: one resource, a scope (`?scope=`),
or explicitly every tenant. Nothing the client sends adds a kind.

```rust,ignore
let feed = server.feed()?;                          // the stream hub
Routes::new("notes")
    .events("/notes/{id}/events", EventStream::of(["note.updated", "note.archived"])
        .for_resource("id", load_note)              // the use case's read: 404, scopes
        .feed(feed.clone()))
    .events("/notes/events", EventStream::of(["note.created"]).within_scope().feed(feed))
```

Opening one passes the gate like any `GET`, then a Cedar check on its own action,
`subscribe`, about the note (with the scopes the loader gave it), the `Scope`, or the
adapter. No route grant covers it, and without an authorizer every stream is refused
(403; 503 with `Retry-After` while the authorizer cannot decide). Once `feed()` is used, the server merges `subscribe` into the policies' schema,
which must then declare `Scope` (once), `System` and `Certificate`: the reference
`docs/data/cedar/http.cedarschema` declares all three. Name the entity types a resource stream's loader or a live resource's read returns with `stream_resource_kinds`
(`["Note"]`). A resource or scope stream sees only events that declare what they are
about: `#[event(resource = id, scopes = scope)]`.

```cedar
permit (principal in Role::"Writer", action == Action::"subscribe", resource in Scope::"acme");
```

Each event is `id`, `event` and JSON `data` (`resource`, `scopes`, `occurred_at`,
`payload`); a client that reconnects with `Last-Event-ID` gets `reset` first, as there
is no replay. `server.streams` sets the heartbeat, the open-stream limits per instance
and per principal (429 past either) and each stream's queue (a client that falls behind
is disconnected). A stream ends at its credential's expiry and when the listeners close
at shutdown. With `source: bus`, the default, a stream sees only its own replica's
events; `{ nats: { stream } }` shows every replica's (ADR-022).

A live resource is one resource's patches from the version a client read on: the
`note.updated` a change announces (`announcing_changes()`, ADR-012), and no new wire
format. `Routes::changes` serves a `LiveResource`, opened by a read that returns the
version and the Cedar resource, usually the use case's (so it is authorized and 404s):

```rust,ignore
Routes::new("notes").changes("/notes/{id}/changes", LiveResource::<Note>::of("id",
    move |id: NoteId, cx: Context| {                // `Note::Id` from the path: `FromStr`
        let notes = notes.clone();
        async move {
            let note = notes.fetch(id, &cx).await?;
            Ok((note.version(), Resource::new("Note", note.id()).within(Resource::new("Scope", note.scope()))))
        }
    }).feed(feed))
```

A client that read the note at `ETag: "3"` opens `GET /notes/{id}/changes?since=3` (or
reconnects with `Last-Event-ID: 3`) and applies each `event: patch` (RFC 6902
operations; its `id` is the version it makes) to its copy. `event: reset` with
`{ "version": n }` means its copy cannot be patched, first when its version is not the current one (or
it gave none) and later when a patch went missing: it re-reads and opens the stream again.
It is the same `subscribe` check on the resource, the same limits and ends. The patches
are of the stored form, so they apply to a representation that mirrors it. Versions are per id,
so use ids that are never reused (a note's UUID).

With the `websocket` feature, a route can be a WebSocket where the client talks back:
`Routes::socket` takes a message handler, an `EventStream`, or both.

```rust,ignore
Routes::new("notes").socket("/notes/{id}/socket", Socket::new()
    .events(EventStream::of(["note.updated"]).for_resource("id", load_note).feed(feed))
    .on_message(move |rename: Rename, cx: Arc<Context>, out: SocketSender| {
        let notes = notes.clone();
        async move {
            let id = cx.get::<PathParams>().and_then(|p| p.get("id"))   // the route's `{id}`
                .ok_or_else(DomainError::not_found)?;
            notes.rename(id.parse()?, NoteTitle::new(rename.title)?, &cx).await?;  // it authorizes
            out.send(&json!({ "renamed": id })).await
        }
    }))
```

The handshake is a `GET` through the gate, then, with an `EventStream`, the same
`subscribe` check (403, or 503), then the limits, which count sockets and SSE streams together
(429). Its `Context` is kept for the connection, with the route's `PathParams`
(`cx.get::<PathParams>()?.get("id")`): each message is decoded from a JSON text frame
and handled with it, and no gate sees a message, so the use case the handler calls
authorizes each one. The subprotocol is `jenny.json` (echoed when named, assumed
when none is; a handshake naming only others gets 400). Events are text frames `{ "id",
"event", "resource", "scopes", "occurred_at", "data" }`, `?last_event_id=` gets
`{ "event": "reset" }` first, and a failed message is answered `{ "error": <problem> }`
on a connection that stays open (with `"retry_after": <seconds>` beside it for a 503,
the `Retry-After` a frame has no header for). The server pings every heartbeat and drops a client
that answers nothing for two; it closes with 1001 at shutdown, 1008 at the credential's
expiry, 1013 when the stream falls behind or the scopes go stale, 1011 if its feed
ends while the server runs, and 1003 on a binary frame.

With `grpc` too, the same `EventStream` and `LiveResource` are server-streaming methods,
with request and response messages of jenny's own registered into the service's package:

```rust,ignore
GrpcRoutes::service("notes.v1.Notes")
    .events("WatchEvents", EventStream::of(["note.updated"]).for_resource("id", load_note).feed(feed.clone()))
    .live("Watch", LiveResource::<Note>::of("id", read_note).feed(feed));
// in the adapter: .contract(jenny::grpc::streams::messages(ProtoContract::new("notes.v1")…))
```

The gate authorizes the method, then the request message names the target
(`Subscribe { resource, scope, last_event_id }`, `WatchRequest { id, since }`), and the
`subscribe` check, the limits and the feed follow as over SSE (`INVALID_ARGUMENT`,
`NOT_FOUND`, `PERMISSION_DENIED` or `UNAVAILABLE`, `RESOURCE_EXHAUSTED`). An event stream sends
`StreamEvent`s (an `Event`, its payload a `google.protobuf.Value`, or a `Reset`), a live
resource `Change`s (a `Patch` of RFC 6902 operations, or a `Reset`); both end with
`UNAVAILABLE` when they fall behind or at shutdown, and with `UNAUTHENTICATED` at the
credential's expiry. Every other server-streaming method of a service gets that expiry
too, and the `server.streams` limits it shares with the SSE and WebSocket streams: turning
`streams` on caps existing gRPC server streams (10 per principal by default).

## Authentication

`jenny-security` verifies JWTs against the identity provider's JWKS (`OidcConfig`), and
API keys by their hash. Only the keys and algorithms of one policy (ADR-023) ever verify
a token:

| Family | Accepted | Refused |
|---|---|---|
| EdDSA | Ed25519 | other curves |
| ECDSA | P-256 (ES256), P-384 (ES384) | other curves |
| RSA | PS256/384/512, RS256/384/512, modulus ≥ `min_rsa_bits` (2048) | shorter moduli |
| HMAC, DSA, `none` | — | always: an `oct` key in a published JWKS is a shared secret |

A key outside the policy is dropped from the fetched set with a warning naming its
`kid`, so one bad key does not take authentication down, and a token's `alg` must fit
its key's family and curve whether or not the key declares one. A key published for
encryption (`use: enc`, as Keycloak publishes one) is skipped without a warning. `min_rsa_bits` can be
raised, never below 2048, which NIST SP 800-57 accepts through 2030.

A token's `iss` must be one of `OidcConfig::issuer`, compared as a string. An issuer that
is a bare origin, as Zitadel's and Janssen's are, matches with or without the trailing
slash its parsed URL gains; one with a path (Keycloak's realm, Dex's `/dex`) matches
exactly.

### Signed API keys

A hashed key needs its store on every request. A signed key is a JWS the service minted
itself (`typ: jenny-key+jwt`), so it verifies against a public key in memory with no
lookup at all, and it can be restricted to scopes and actions. With the `security`
feature, the runtime reads the signing keys from PEMs (Ed25519 by default; the same
policy as above), never generating one:

```yaml
security:
  signed_keys:
    max_ttl: 30d
    keys:
      - kid: "2026-11"
        path: /etc/my-notes/keys/2026-11.pem
      - kid: "2026-08"                  # rotating out: still verifies, no longer signs
        path: /etc/my-notes/keys/2026-08.pem
        verify_only: true
```

```rust,ignore
let mut auth = AuthenticationConfig::default();
if let Some(keys) = server.signed_keys() {
    auth = auth.with_signed_keys_enabled(keys);       // `Authorization: ApiKey <jws>`
}
// Resolved through `security.identity.attributes` when set; `auth` itself otherwise.
let auth = server.identity_authenticator(Arc::new(auth));
server.with_authenticator(auth.clone());              // for `/j/keys`: mint and revoke
// The authorizer: `security.policies` already makes it (`server.policies()`); one built
// in code goes to `server.with_authorizer(Arc::new(cedar))?` instead.
```

Keys are minted offline by the service's own binary, with nothing but those keys, or
over `POST /j/keys` by a caller who authenticated otherwise than with a signed key or a
machine certificate (and is not the service itself), when Cedar permits `Action::"mint-key"` on
`Service::"<service_name>"`. The public keys are at `/j/jwks.json`:

```sh
my-notes keys mint --owner ci-bot --scope project-1 --action GET --expires 7d
```

A key with scopes reaches only resources inside `Scope::"<id>"` for one of them, and a
key with actions only those actions: `CedarAuthorizer` forbids anything else whatever
the service's policies permit. A resource is in a scope through its parents, from the
request (`Resource::new("Note", id).within(Resource::new("Scope", "project-1"))`) or
from a static entity, which then repeats the parents the request would give it;
`examples/kitchen-sink` puts its notes resource in `Scope::"notes"` that way. A Cedar schema
declares `Service`, `action "mint-key"` and `action "revoke-key"` if the service uses
them (`Scope` is in the reference schema already).

Without a store, revocation is expiry plus retiring a `kid`: a key is revoked by
expiring, or by removing the `kid` that signed it. With
`security.signed_keys.revocation`, single keys are revoked by their `jti` into a store
(memory, Postgres or NATS), and every replica refuses them from its next refresh:

```yaml
    revocation:
      store: postgres          # memory | postgres | nats
      refresh_interval: 30s
      max_staleness: 5m        # past it, every signed key is refused...
      on_stale: closed         # ...unless `open`; under `closed`, readiness says so
```

```sh
curl -X DELETE localhost:8000/j/keys/$JTI -H "authorization: ApiKey $KEY" \
  -H 'content-type: application/json' -d "{\"key\": \"$KEY\"}"                       # the owner, with the key itself
my-notes keys revoke $JTI --expires-at 2026-12-06T07:06:40Z   # an operator, offline
```

The body is the key itself (`{"key": …}`) or its `exp` (`{"expires_at": …}`). The
owner of a key presented in full may always revoke it; anyone else needs a credential
other than a signed or otherwise restricted one, and Cedar's permit for
`Action::"revoke-key"` on `Service::"<service_name>"`. While a `closed` list is stale,
every signed key is refused, the one in the `authorization` header too: authenticate
with a hashed key or a JWT then.

### TLS and client certificates

`server.tls` serves HTTPS (rustls, TLS 1.2 and up, ALPN `h2` and `http/1.1`), and with
a `client_ca` and `client_auth: optional` or `required` asks for client certificates. `server.management.tls` does the same for
the management listener on its own. The files are reloaded when they change, the way
cert-manager rotates them, and a change that does not load keeps the previous
certificate:

```yaml
server:
  tls:
    cert: /etc/tls/tls.crt
    key: /etc/tls/tls.key
    client_ca: /etc/tls/ca.crt
    client_auth: optional      # none | optional (anonymous too) | required
    crls: [/etc/tls/ca.crl]    # a listed certificate is refused at the handshake
```

A verified certificate authenticates the requests of its connection that carry no
`Authorization` header (a header wins):

```rust,ignore
let auth = AuthenticationConfig::default()
    .with_certificates_enabled(CertificateAuthConfig::default());
```

The principal's id is the first URI SAN, so a SPIFFE id, else the subject's common name
(`principal_id` picks another field), and `subject`, `san_dns`, `san_email`, `san_uri`,
`issuer`, `serial`, `not_before` and `not_after` are its attributes. A leaf past its
`notAfter` is refused, even on a connection opened before; a CRL reloaded applies to
new connections. Without `with_certificates_enabled`, a connection that presents a
certificate and no header is answered 401, not served anonymously.

In Cedar such a machine certificate is `Certificate::"<id>"`, never a `User` (ADR-023,
Decisions 4): a certificate named `admin` matches no `principal == User::"admin"` policy,
and can mint no signed key. Nor is it the user `admin` anywhere else (Decisions 5): it is a scope member
of its own (`?kind=certificate`, keyed `certificate.<id>`), has no stored profile (`/me/profile`
answers 403, and `profile` sources do not apply to it), and the events it raises carry
`caller-subject: Certificate[<id>]`, which an `envelope` handler restores as the
certificate. Grant it by its own type, and with a schema declare `Certificate`, or every
request it makes is denied (`docs/data/cedar/http.cedarschema` does):

```cedar
permit (principal == Certificate::"spiffe://cluster.local/ns/shop/sa/orders", action, resource);
```

An internal CA may issue certificates *to people*, as one more credential of a user the
service knows (ADR-023, Decisions 6). List those CAs in `security.certificates`, and a
certificate whose leaf verifies against one of them (with the intermediates it came
with) is the user your resolver names: `User::"<id>"` in Cedar, the member `user.<id>`,
their profile and `/me/profile`, `caller-subject: User[<id>]`, and it may mint keys.
Certificates from any other CA in `client_ca` stay machine certificates:

```yaml
security:
  certificates:
    principal_id: uri_san_or_common_name   # machine certificates, as above
    user_issuers: [/etc/pki/people-ca.pem]  # certificates from these CAs are users'
```

```rust,ignore
struct Directory; // email SAN → user id, from wherever the service knows its users
#[async_trait]
impl CertificateUsers for Directory {
    async fn user(&self, fields: &CertificateFields, _: &ClientCertificate)
        -> Result<Option<CertificateUser>, DomainError> {
        Ok(lookup(fields.san_email.first()).await?.map(CertificateUser::new))
    }
}

if let Some(certificates) = server.certificates()? {   // the CA files, read once
    auth = auth.with_certificates_enabled(certificates.with_users(Arc::new(Directory)));
}
```

The resolver's `None` refuses the certificate (401), never falling back to a machine
certificate; its error answers 503 (with `DomainError::Unavailable`'s `retry_after`, else
5 s); listed CAs without a resolver refuse such certificates (401). The leaf is verified
against the listed CAs, not matched by issuer name, so a sub-CA of the same name from
another trusted CA does not pass, and a leaf whose chain does not verify (a root listed,
its intermediate not sent) is a machine certificate like any other. A proxy may forward
the leaf alone: list the CA that issues the leaves. A missing or unparseable file stops
the service, naming it.

When TLS ends at an ingress or a mesh sidecar instead, the proxy forwards the client's
certificate in a header, and `server.forwarded_client_cert` reads it from the proxies
listed, by the TCP peer address (never `X-Forwarded-For`):

```yaml
server:
  forwarded_client_cert:
    enabled: true                 # default false: the header is then refused
    format: xfcc                  # xfcc (Envoy, Istio) | nginx (ingress-nginx)
    trusted_proxies: ["10.0.12.34/32"]   # the proxy's own address only
```

The certificate (XFCC's last `Cert`, or nginx's URL-encoded PEM) is authenticated like
one from `server.tls`, with a `forwarded_by` attribute naming the proxy (informational:
a JWT claim of that name sets the same attribute, so tell the two apart in code by
`ClientCertificate::forwarded_by` or the credential's kind). On routes behind
`Authentication`, the header from any other peer, or while disabled, is answered 401
with a warning, and a malformed one too, such as an XFCC without `Cert` (Envoy and
Istio forward the certificate only when configured to). Only the API listener, and gRPC's own listener when `server.grpc.address` is set, read it.
jenny does not verify the certificate again: the proxy did, so `trusted_proxies` is the
security boundary. Keep it to the proxies' own addresses, never a cluster-wide range
that every pod can connect from, and have the proxy replace a header the caller sent.

## Authorization

The `Authorizer` port asks one question, *may this principal do this action on this
resource*, and `jenny-security` answers it with [Cedar](https://www.cedarpolicy.com)
policies. The REST `Authorization` layer asks it for every request, about the matched
route template inside its resource and adapter, never about a path pattern:

```cedar
permit (principal in Role::"Dispatch", action in Action::"read",
        resource in Resource::"urn:shop:orders");

permit (principal is User, action == Action::"archive", resource is Note)
  when { resource.owner == principal.id };
```

The second rule depends on the note, so the use case asks it once the note is loaded,
and it holds on every transport:

```rust,ignore
cx.authorize(&AccessRequest::new("archive",
    Resource::new("Note", note.id()).with_attribute("owner", note.owner()))).await?;
```

`principal is User` matters whenever an id is compared: a machine certificate named
`admin` is `Certificate::"admin"`, a different principal (ADR-023), yet its `id` is
`admin` too, so `resource.owner == principal.id` alone would let it archive the user
`admin`'s notes. An owner recorded from `principal.id()` cannot tell the two apart
either; record `Member::of(principal)` (`user.admin`, `certificate.admin`) when both
kinds create resources.

`CedarAuthorizer::from_path("policies/")?.with_schema_file("schema.cedarschema")?`
validates every policy at startup, so a misspelled type fails the deployment. With the
`server` feature, `security.policies` does the same from configuration and reloads the
files while the service runs: a set that does not parse or validate is logged and the
last good one stays, and every request sees one set or the other, never a mix
(`JennyServer::policies()` is the authorizer to give the `Authorization` layer):

```yaml
security:
  policies:
    files: [policies/]                  # *.cedar files, or directories of them
    schema: policies/schema.cedarschema # optional: strict validation
    entities: policies/entities.json    # optional: a role hierarchy, scopes, …
    namespace: Shop                     # optional: `Shop::User`, `Shop::Role`, …
    reload: { interval: 10s }           # polled; `enabled: false` loads once
```

A denial is 403 (`PERMISSION_DENIED` over gRPC). An authorizer that cannot decide
right now answers `AuthorizationError::Unavailable` with a `retry_after`, as an
authenticator whose source is down does: 503 with `Retry-After` over HTTP, at the gate
and from a use case through `Problem` alike, `UNAVAILABLE` over gRPC, a delayed
redelivery (never a dead letter) for a JetStream event, a retry after `retry_after`
(up to `max_deliver` calls) for a handler on the in-process bus. Cedar does that only for what a later load fixes, stored
[scopes](#scopes) that are stale and a policy source that has not loaded yet; nothing
is allowed meanwhile. A request the schema rejects or a `forbid`
that fails stays a 403.

Policy templates are accepted and grant nothing until they are linked; a delegate links
the `@delegable` ones within a scope (see [Delegation](#delegation), ADR-025).
[`docs/data/cedar`](docs/data/cedar) has a schema for the HTTP gate and an example
policy set; ADR-011 has the reasoning.

### Scopes

Scopes group resources and principals, and nest: a team inside a department, a
department inside a tenant (a root scope). They are stored, as `Scope` and `Membership`
aggregates behind the `Scopes` port, and Cedar sees them as entity parents (ADR-025). A
resource names its nearest scope, and jenny adds the scopes above it, and the
principal's memberships, to every request:

```rust,ignore
Resource::new("Note", note.id()).within(Resource::new("Scope", note.scope()))
```

```cedar
permit (principal, action == Action::"read", resource)
  when { principal in Scope::"acme" && resource in Scope::"acme" };
```

```yaml
security:
  scopes:
    store: postgres       # memory | postgres | nats; or JennyServer::with_scopes
    refresh_interval: 10s # every replica re-reads them; its own writes apply at once
    max_staleness: 5m     # then every request is a 503 with Retry-After, and readiness fails
    max_links_per_scope: 100  # policy links one scope may hold (see Delegation)
```

`JennyServer::scope_admin()` hands out the use cases, and the `scopes` endpoint group
serves them under `<framework_path>/scopes` (`POST /scopes`, `GET`/`DELETE
/scopes/{id}`, `PUT /scopes/{id}/parents`, `PUT`/`DELETE /scopes/{id}/members/{principal}`,
and `POST /scopes/{id}/merge`, below). Each asks Cedar about an action on
`Scope::"<id>"` (`create-scope`, `read-scope`, `update-scope`, `delete-scope`,
`add-member`, `remove-member`, `merge-scope`), refuses a cycle, and raises its event with
the write. `{principal}` is a user's id; `?kind=system` names a system principal
(`<service>%2F<component>`) and `?kind=certificate` a client certificate's caller,
which is never the user of the same id. With a schema, `Scope` must be `entity Scope in [Scope];`, as the reference
schema declares it (once), and the principals `in [Role, Scope]`. `POST /scopes` takes `"open_grants": true` for a scope
whose delegates may grant to anyone, not only its members.

`POST /scopes/{a}/merge` with `{"into": "<b>"}` merges scope A into B (`merge-scope` on
both): A's child scopes and members move to B, and A is removed with a `scope.merged`
event. A merge never rewrites a policy or a link, so it is refused (409) while a policy
link or a policy names `Scope::"a"`, or while a `forbid` names an ancestor of A that B
is not under, as A's subtree would leave it; also when B is A or nested in it, and when
a concurrent write raced it (run it again). Unlink, edit the policy files or nest B
under that ancestor first. The rule reads which scopes a policy names, not whether it
negates them: review policies with `unless { … in Scope::"P" }` on A's ancestors
before a merge. Resources that name A themselves (`Resource::within`) are the
service's to migrate, for example on `scope.merged`. An interrupted merge completes
when run again.

### Delegation

An admin says what may be granted, in a Cedar template annotated `@delegable`; a
delegate links it within a scope, saying to whom and on which scope, without writing
Cedar and without being able to grant more than the template does (ADR-025). A delegable
template is a `permit` whose head constrains `resource in ?resource`; anything else
annotated `@delegable` stops the policies from loading:

```cedar
@id("scope-reader")
@delegable
@description("Read the notes of a scope")
permit (principal in ?principal, action == Action::"GET", resource in ?resource);

permit (
  principal in Role::"Delegate",
  action in [Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"],
  resource in Scope::"acme"
);
```

```sh
curl -X POST localhost:8000/j/scopes/acme/links -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"template": "scope-reader", "principal": {"kind": "user", "id": "u-1"}}'
```

Links are `PolicyLink` aggregates behind the `PolicyLinks` port, kept beside the scopes
(`security.scopes.store`, or `JennyServer::with_policy_links`), and applied as fresh as
the scopes are: at once in the replica that wrote them, on `refresh_interval` elsewhere.
A link's `?resource` is the delegate's scope or one nested in it, and its `?principal`
(`{"kind": "user" | "system" | "certificate" | "scope", "id": …}`)
a member of that scope or a scope nested in it, unless the scope has `open_grants`; a
scope holds at most `security.scopes.max_links_per_scope` (100) links. A link whose
principal leaves the scope, or whose template stops being delegable, is no longer
applied, and a scope a link names cannot be deleted until the link is unlinked. Only
`permit`s are delegable, so an admin's `forbid` always wins over a link.
`JennyServer::policy_delegation()` hands out the use cases, and
`GET <framework_path>/scopes/{id}/links` shows a delegate the scope's links and the
delegable templates, never any other policy.

### Identity attributes

By default every claim of a credential lands in the principal, and in Cedar. With
`security.identity.attributes` (ADR-024), only the declared ones do, each typed and taken
from the first source that applies; what the user says about themselves is kept apart,
as `principal.claimed.<name>`:

```yaml
security:
  identity:
    attributes:
      roles:
        type: { set: string }
        from: [{ claim: realm_access.roles }, { claim: groups }]
      email:
        type: string
        from: [{ claim: email, if: email_verified }, { userinfo: email }]   # else the provider's userinfo
      department:
        type: string
        from: [{ claim: dept }, { profile: department }]   # else what an admin stored
        on_api_key: reread                             # an API key reads the stored one at use
      cert_emails:
        type: { set: string }
        from: [{ certificate: san_email }]             # a client certificate's email SANs
      display_name:
        type: string
        user_editable: true                            # only principal.claimed.display_name
    profiles:
      cache_ttl: 60s
      failure_ttl: 5s
    userinfo:                                          # for `userinfo` sources, bearer tokens only
      url: https://idp.example.com/oauth2/userinfo
      required: false                                  # true: 503 rather than absent attributes
    introspection:                                     # opaque bearer tokens (RFC 7662)
      url: https://idp.example.com/oauth2/introspect
      client_id: notes
      client_secret_path: /etc/jenny-idp/client-secret
```

A `certificate` source reads a field of the client certificate the request
authenticated with, a machine's or a user's (`subject`, `issuer`, `serial`, `san_dns`, `san_email`, `san_uri`,
`not_before`, `not_after`); a SAN list fills a `set`, or a `string` with its first
entry. For an API key, each attribute's `on_api_key` decides what stands: `snapshot`
(the default) keeps what the key carries, a signed key's snapshot from minting, which
needs no store; `reread` reads the owner's stored profile when the key is used, so
withdrawing a value reaches keys already minted. Minting keeps the owner's claimed
values apart, so a key never turns them into trusted ones.

Resolve principals through it with `server.identity_authenticator(authenticator)`, and
give `server.identity_schema()` to `CedarAuthorizer::with_identity_schema` before
`with_schema`: Cedar's `User` and `Certificate` types are then generated from the same
declaration, so the service's schema leaves both out.

What credentials do not carry lives in a stored `Profile` per principal: `attributes`
that admins and sync jobs write (read by `{ profile: <name> }` sources, trusted) and
`claimed` values the user writes. jenny keeps them in any store, with no user tables and
no sign-up, and caches them per principal:

```rust,ignore
server.with_profiles(StoreProfiles::new(postgres.documents::<Profile>()))?; // first
let auth = server.identity_authenticator(Arc::new(auth));
```

Users read and set their own `user_editable` attributes at `GET`/`PATCH
<framework_path>/me/profile` (with `ETag`/`If-Match`; refused for system principals,
signed keys and machine certificates), gated by Cedar's `"read-own-profile"`/`"write-own-profile"` on
`Profile::"<id>"`; admins write either map through `server.user_profiles()` from routes
of their own, gated by `"write-profile"`.

A bearer token that is not a JWS is opaque: with `introspection`, give
`server.introspection()` to `AuthenticationConfig::with_introspection_enabled`, and the
provider's answer authenticates it (its `sub` the id, its fields the claims). Both calls
time out after 2 s, are cached per token (SHA-256) until its `exp`, at most an hour, with
one call for concurrent requests, and remember a failure for 5 s; nothing is served past
its cache time. A failed `userinfo` leaves its attributes absent, so a policy needing one
denies; a `required` one, and introspection always, answer 503 with `Retry-After`
(`AuthenticationError::Unavailable`).

## Roadmap

What comes next is written up as ADRs. Some have the status *Proposed*: the need is
agreed, the design is open for discussion, and each one lists its open questions. Those
marked *accepted* are decided and wait for the issues named, unless marked built.

| ADR | What | Builds on |
|---|---|---|
| **Day 2** | | |
| [ADR-021](docs/adr/ADR-021-protobuf-contracts.md) | Rust-first protobuf contracts from `#[derive(Dto)]`, over gRPC, binary HTTP and JSON: the derive and a committed `.proto` guarded by a contract check, one `Body<T>` for JSON and binary protobuf, `jenny-grpc` on the API listener or its own (accepted; the derive, `ProtoContract` and the contract check are built by [#16](https://github.com/sashakm/jenny/issues/16); `Body<T>` by [#17](https://github.com/sashakm/jenny/issues/17); `jenny-grpc`, `cargo jenny proto` and the `grpc` scaffold by [#18](https://github.com/sashakm/jenny/issues/18) (implemented); protobuf event payloads, client and bidi streaming later) | ADR-005, ADR-011, ADR-020, ADR-023, ADR-026 |
| [ADR-022](docs/adr/ADR-022-streaming-sse-and-websocket.md) | server-sent events, WebSocket and gRPC streams over an `EventFeed` port, opened by a `subscribe` check and filtered by resource or scope, and a live resource of `<kind>.updated` patches (accepted; the event feed built by [#51](https://github.com/sashakm/jenny/issues/51), its NATS source by [#109](https://github.com/sashakm/jenny/issues/109), SSE streams and their shared runtime by [#52](https://github.com/sashakm/jenny/issues/52), WebSocket by [#53](https://github.com/sashakm/jenny/issues/53), the live resource over SSE by [#54](https://github.com/sashakm/jenny/issues/54), gRPC streams by [#110](https://github.com/sashakm/jenny/issues/110)) | ADR-006 inbound dispatch, ADR-007, ADR-011, ADR-012, ADR-016, ADR-021, ADR-023, ADR-025, ADR-026, ADR-032 |
| [ADR-024](docs/adr/ADR-024-identity-attributes.md) | identity attributes, their sources and provenance: an opt-in attribute schema, claimed values apart from trusted ones, stored profiles, `userinfo` and introspection (accepted; the attribute schema over claims built by [#39](https://github.com/sashakm/jenny/issues/39), stored profiles by [#40](https://github.com/sashakm/jenny/issues/40), `userinfo` and introspection by [#41](https://github.com/sashakm/jenny/issues/41), certificates and API keys by [#42](https://github.com/sashakm/jenny/issues/42)) | ADR-011, ADR-023 |
| [ADR-025](docs/adr/ADR-025-scopes-and-delegated-policies.md) | resource scopes and delegated Cedar policies: policies reloaded without a restart, scopes and memberships, delegation through Cedar templates, merging scopes (accepted; policy reload built by [#44](https://github.com/sashakm/jenny/issues/44), scopes and memberships by [#45](https://github.com/sashakm/jenny/issues/45), delegation through templates by [#46](https://github.com/sashakm/jenny/issues/46), merging scopes by [#47](https://github.com/sashakm/jenny/issues/47); implemented, with free-form delegated policies deferred) | ADR-011, ADR-023, ADR-024 |
| [ADR-027](docs/adr/ADR-027-container-image-and-helm-chart.md) | a `Containerfile` and a Helm chart with cert-manager from the scaffold (accepted; the image built by [#31](https://github.com/sashakm/jenny/issues/31), the chart by [#35](https://github.com/sashakm/jenny/issues/35), the listeners' certificates by [#36](https://github.com/sashakm/jenny/issues/36); the platform chart later) | ADR-009, ADR-020, ADR-023, ADR-031 |
| [ADR-034](docs/adr/ADR-034-container-based-dev-environment.md) | a container-based dev environment: `cargo jenny dev`, a step-ca dev PKI, dev identity providers (accepted; built by [#32](https://github.com/sashakm/jenny/issues/32), [#33](https://github.com/sashakm/jenny/issues/33) and [#34](https://github.com/sashakm/jenny/issues/34), and TLS on the listeners by [#36](https://github.com/sashakm/jenny/issues/36)) | ADR-009, ADR-027 |
| **Milestone 2** | | |
| [ADR-028](docs/adr/ADR-028-rust-frontends-with-dioxus.md) | Rust frontends with Dioxus, and a typed `jenny-client` (proposed; the series [#61](https://github.com/sashakm/jenny/issues/61) accepting the ADR, [#62](https://github.com/sashakm/jenny/issues/62) a core that builds for wasm32, [#63](https://github.com/sashakm/jenny/issues/63) `jenny-client` over REST, [#64](https://github.com/sashakm/jenny/issues/64) a UI adapter serving a single-page application, [#157](https://github.com/sashakm/jenny/issues/157) event streams and live resources in `jenny-client`) | most of the above |
| [ADR-030](docs/adr/ADR-030-server-side-wasm-components.md) | server-side WebAssembly components (proposed; the series [#158](https://github.com/sashakm/jenny/issues/158) accepting the ADR, [#159](https://github.com/sashakm/jenny/issues/159) `jenny-wasm`, a runtime with limits, and validator components, [#160](https://github.com/sashakm/jenny/issues/160) signed components installed and reloaded as the `Component` principal, [#161](https://github.com/sashakm/jenny/issues/161) event-handler components with granted capabilities, [#162](https://github.com/sashakm/jenny/issues/162) attribute-resolver components) | ADR-023, ADR-025 |
| **Milestone 3** | | |
| [ADR-029](docs/adr/ADR-029-clustered-deployments.md) | clustered deployments: Raft-replicated state (proposed; step 1, leases, built by [#20](https://github.com/sashakm/jenny/issues/20); the series [#163](https://github.com/sashakm/jenny/issues/163) accepting the ADR, [#164](https://github.com/sashakm/jenny/issues/164) change notification across replicas, [#165](https://github.com/sashakm/jenny/issues/165) `jenny-cluster`, openraft over a pluggable transport, gRPC first, [#166](https://github.com/sashakm/jenny/issues/166) `RaftStore`, `RaftLease` and `RaftChangeNotifier`, [#167](https://github.com/sashakm/jenny/issues/167) a signed hash chain and `cluster verify`, [#168](https://github.com/sashakm/jenny/issues/168) `cargo jenny new --features cluster`, a StatefulSet chart and `just test-cluster`; step 4, several services, is not planned) | everything |

Day 2 is complete, and was released as jenny 0.1.0. Day 2 was built in this order: ADR-031,
authenticating to NATS, ADR-032, enriched event headers, ADR-020, the management
listener, ADR-026, observability for day 2, ADR-029's step 1, leases so a scheduled task
runs once per slot rather than once per replica, ADR-023, signed API keys, a key-algorithm
policy and mTLS, ADR-027 with ADR-034 (the series [#30](https://github.com/sashakm/jenny/issues/30)–[#36](https://github.com/sashakm/jenny/issues/36)), ADR-024 (the series
[#38](https://github.com/sashakm/jenny/issues/38)–[#42](https://github.com/sashakm/jenny/issues/42)), ADR-025 (the series [#43](https://github.com/sashakm/jenny/issues/43)–[#47](https://github.com/sashakm/jenny/issues/47)), ADR-021 (the series [#100](https://github.com/sashakm/jenny/issues/100),
[#16](https://github.com/sashakm/jenny/issues/16)–[#18](https://github.com/sashakm/jenny/issues/18)) and ADR-022 (the series [#50](https://github.com/sashakm/jenny/issues/50)–[#54](https://github.com/sashakm/jenny/issues/54), [#109](https://github.com/sashakm/jenny/issues/109) for its NATS source and
[#110](https://github.com/sashakm/jenny/issues/110) for gRPC).

Milestone 2 comes next, ADR-028 and ADR-030, then Milestone 3, ADR-029. Each series begins
with its "accept the ADR" issue, which settles the open questions before anything is built.

Smaller gaps in what is already built are listed at the end of each accepted ADR, under
*Not built yet*.

## Architecture decisions

[`docs/adr`](docs/adr) — start with
[ADR-001 (hexagonal layering)](docs/adr/ADR-001-hexagonal-layering.md).

## License

Licensed under either of

* Apache License, Version 2.0
   ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
* MIT license
   ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

[`Store<A>`]: https://docs.rs/jenny/latest/jenny/port/trait.Store.html
[`Context`]: https://docs.rs/jenny/latest/jenny/port/struct.Context.html
[`Validate`]: https://docs.rs/jenny/latest/jenny/domain/validation/trait.Validate.html
[`Authenticator`]: https://docs.rs/jenny/latest/jenny/port/outbound/trait.Authenticator.html
[`Authorizer`]: https://docs.rs/jenny/latest/jenny/port/outbound/trait.Authorizer.html
[`EventPublisher`]: https://docs.rs/jenny/latest/jenny/port/outbound/trait.EventPublisher.html
