# ADR-022: Streaming with Server-Sent Events, WebSocket and gRPC

**Status:** Accepted — implemented: the event feed by #51, its NATS source by #109, SSE streams and the shared runtime (`jenny_core::streams`) by #52, WebSocket by #53, the live resource over SSE by #54, and gRPC by #110 (the runtime for every service stream, event streams and the live resource)
**Date:** 2026-11-20 (accepted 2026-12-02)

## Context

Clients want to be told when something happens: a note changed, an export finished, a
job moved on. Today they poll. The events already exist: aggregates raise them
(ADR-012), they reach the in-process bus, and with the outbox they reach it once
committed (ADR-016). What is missing is a way out to a client, and the runtime is built
around requests that end:

- the graceful drain waits for in-flight requests, and a stream never finishes;
- authorization is decided once per request, and a stream outlives the decision;
- the in-process bus delivers in one replica, and a client is connected to one replica,
  usually not the one that handled the write;
- consuming events is inbound dispatch (ADR-006), whose handlers so far call use cases,
  not connections.

## Decision

### SSE first, WebSocket where the client talks back, gRPC where it already streams

**Server-Sent Events** (`text/event-stream`, axum's `Sse`) for server-to-client streams.
SSE is plain HTTP, passes proxies and HTTP/2, and browsers reconnect by themselves with
`Last-Event-ID`. Opening a stream is a `GET` on a route template, which the gate
authorizes like any other, followed by the subscription check below.

**WebSocket** (axum's `ws`) where the client sends as well: collaborative editing,
interactive sessions. The upgrade is a `GET` and is authorized at the handshake. Messages
after it are not requests, so authorizing each one is the use case's job, with the
`Context` of the handshake.

**gRPC server streams** already exist: `GrpcRoutes::server_streaming` (ADR-021, #18)
serves a handler's stream and ends it with `UNAVAILABLE` on shutdown. A service's own
streaming methods get the same runtime as SSE and WebSocket (the credential's expiry,
the limits), and event streams and the live resource are offered over gRPC too, from the
same feed. ADR-021 left ending them at the credential's expiry to this ADR.

### The source is a port, `EventFeed`

A stream does not subscribe to the bus itself. `jenny-rest` and `jenny-grpc` must not
depend on `jenny-messaging` (ADR-001, ADR-002), so a stream cannot be a `BusHandler`
written in a driving adapter. Instead `jenny_core::port::EventFeed` hands a subscriber
the events of an explicit list of kinds, about one resource, within one scope, or
(explicitly) unfiltered. `jenny-messaging`'s `StreamHub` implements it: one subscription
per event kind, fanned out to a bounded queue for each subscriber, indexed by resource
and by scope. The adapters depend only on the port, and `jenny-server` wires the hub, as
it wires bus handlers (`JennyServer::handle`).

One bus subscription per connection was rejected: it does not scale with NATS, where each
would be a subscription on the server, and it leaves the limits and the metrics nowhere
to live.

### Which replica sees what

By default the hub listens on the in-process bus, so a client sees only the events of
the replica it is connected to: enough for one replica and for development. Putting
events on NATS does not change that by itself. `NatsGateway` publishes them to
`<stream>.<namespace>.<event name>`, and the inbound side is one durable JetStream consumer per
adapter, shared by the replicas, so each message reaches one replica, and its handlers
rather than the bus. Streaming across replicas therefore gives the hub a source of its
own: a plain (non-durable, at-most-once) NATS subscription per replica on the subjects
the gateway publishes to, used instead of the bus. Every replica then sees every event
the gateway forwards, its own included. Both setups are documented where streams are
configured, because a stream that silently misses half the events is the failure
everyone hits first.

### Which events, to whom

Events are internal contracts, so a stream exposes an explicit list of event kinds, not
everything on the bus. A `DomainEvent` so far has only a name and a payload; only
`<kind>.updated` (`jenny_core::port::Updated`) carries the id of what it is about. So an
event says what it is about and where: `DomainEvent` gains `resource()` and `scopes()`,
which are captured into the `EventEnvelope` when the event is encoded and travel as the
reserved headers `event-resource` and `event-scopes` (beside `event-id` and the others,
ADR-006). They are envelope fields, not enriched headers, so an enricher cannot set them
(ADR-032), and the outbox keeps them, since it stores the envelope (ADR-016). The hub
filters on them without decoding the payload.

Scopes make the filter a matter of isolation, not convenience: a root scope is a tenant
(ADR-025), and a stream of every `note.updated`, authorized once when it opens, would
hand one tenant's notes to another. The gate cannot prevent that: it asks about the
route template or the gRPC method (ADR-011, ADR-021), never about a note or a scope, and
any grant on the route would open any stream behind it. So opening a stream takes a
second check, on an action of its own, `subscribe`, that no route grant covers: on the
resource the stream names, on the `Scope` it names, or on the adapter for a stream that
explicitly names neither. Policies then say who may follow what, in the scopes'
terms. Evaluating Cedar for every event is possible, at a cost per event and per
subscriber; streams authorize the subscription and filter by kind, resource and scope
instead.

### Resuming

`Last-Event-ID` can only resume from a log that can be replayed, keyed by the event id
that already travels as the `event-id` header (ADR-006). The outbox is not one: the relay
deletes the rows it published (ADR-016). A JetStream stream could be, and is not used
yet. So a reconnecting client gets new events only, and the stream says so with a
`reset` event first, so the client knows to re-read.

### The runtime around long-lived responses

- On shutdown, streams end when the listeners close, after `shutdown_delay` (ADR-007),
  which is when gRPC's streams already end. SSE ends the response, and the client
  reconnects to another replica. WebSocket sends close code 1001 (going away). The drain
  then does not wait on them.
- Heartbeats (SSE comment lines, WebSocket pings) keep idle-timeout proxies from cutting
  the connection.
- Limits on open streams per instance and per principal. A slow client is disconnected,
  never buffered without bound.
- jenny adds no request-timeout layer today; one added later, by jenny or by a service
  through `tower_http`, must exempt streams. ADR-026 counts open streams, messages and
  drops.

### A live resource, from pieces already built

A `change(…)` can already publish `<kind>.updated`, carrying the id, the new version and
what changed as an RFC 6902 patch (`Changes`, ADR-012). A client that read a resource at
`ETag: "3"` subscribes to its changes and receives the patches from then on, each tagged
with the version it produces. That makes a live view without a new wire format.

Built by #54 as `jenny_core::streams::LiveResource` (the aggregate, the path parameter,
the opening read returning the version and the Cedar resource, the feed) and
`LiveVersions` (which patch is sent, dropped, or turned into a `reset`), served over SSE
by `jenny_rest`'s `Routes::changes` (see `jenny_rest::changes`) and, in the reference
service, at `GET /api/notes/{id}/changes`. The read runs twice: before the `subscribe`
check, for the resource, and after subscribing, for the version the stream starts from,
so that no change made in between is lost.

## Decisions

The questions this ADR left open, what planning found, and what ADR-021 and ADR-025
changed since, as answered on acceptance. The series is 0/6 #50 (this record), 1/6 #51,
2/6 #109 (the NATS source), 3/6 #52, 4/6 #53, 5/6 #54 and 6/6 #110 (gRPC):

1. **What is built.** The event feed and its in-process hub (#51), the hub's NATS
   source (#109), SSE streams (#52), WebSocket (#53), the live resource over SSE (#54),
   and the gRPC side (#110): the runtime below for a service's own `server_streaming`
   methods, event streams over gRPC, and the live resource over gRPC. The live resource
   over WebSocket is not built.
2. **The source is a port.** `jenny_core::port::EventFeed` hands a subscriber the events
   of an explicit, non-empty list of kinds, filtered to one resource, to one scope and the
   scopes below it, or, for a stream declared unscoped, not at all. `jenny-messaging`'s
   `StreamHub` implements it: one subscription per event kind, fanned out to bounded
   queues for each subscriber, indexed by resource and by scope. `jenny-rest` and
   `jenny-grpc` depend only on the port, and `jenny-server` wires the hub. One bus
   subscription per connection was rejected, because it does not scale with NATS and
   leaves limits and metrics nowhere to live.
3. **Which replica sees what.** The hub's source is the in-process bus by default: a
   stream sees its own replica's events only, which is enough for one replica and for
   development. On the bus, one kind's events reach each subscriber in the order they
   reached the bus: the hub's subscription for a kind handles one delivery at a time
   (topmesys's `with_concurrency(1)`; #243); no order is kept across kinds.
   `server.streams.source` (`jenny_server::StreamsConfig`: `bus`,
   or `{ nats: { stream: <name> } }`) can name the gateway's NATS stream instead
   (`StreamHub::on_nats`): each replica's hub then holds a plain (core, at-most-once)
   NATS subscription on `<stream>.<namespace>.<event name>`, the subject the gateway
   publishes to, for each kind it serves, made on its first subscriber, sees every event
   the gateway forwards (its own included), and nothing from the bus, so no event
   arrives twice. A kind the gateway does not forward is never streamed, and the gateway
   forwards concurrently, so events may arrive in another order than they were raised.
   A lost connection keeps open streams; the client subscribes again on reconnect
   (logged at `warn`, unless a `nats_options` hook replaced the connect options), and
   what was published in between is lost; a gateway retry after a lost acknowledgement
   arrives again. The subscriptions are
   dropped at shutdown before the NATS connection closes. JetStream's durable consumers
   are not used for this: they hand each message to one replica. Both setups are
   documented where streams are configured.
4. **Resources and scopes.** `DomainEvent` gets `fn resource(&self) -> Option<String>`
   and `fn scopes(&self) -> Vec<ScopeId>` (defaults `None` and empty), set by
   `#[event(resource = <field>)]` and `#[event(scopes = <field>)]` in the derive (a
   field holding one `ScopeId` or a collection of them). The scopes are the ones the
   resource sits in directly; ADR-025 allows several. `EventEnvelope` captures both when
   the event is encoded, before any enricher runs; the bus writes them as the reserved
   headers `event-resource` and `event-scopes` (comma-separated, which scope ids cannot
   contain) after the envelope's own headers, so neither a service's header nor an
   enricher can set them (ADR-006, ADR-032). The outbox stores them in its `headers`
   column under the same reserved names, and the relay reads them back into the
   envelope, so the table does not change. `Updated` fills `event-resource` with its id,
   and `event-scopes` from the aggregate, which declares them with
   `#[aggregate(scopes = <field>)]` (`Aggregate::scopes`, default empty). Filtering reads
   the headers and never decodes the payload.
5. **Scope matching.** A scope filter matches an event when one of its `event-scopes` is
   that scope or one below it. The hub asks a read-only core port, `ScopeTree`, which
   `CedarAuthorizer` implements from the scope snapshot it already holds (ADR-025) and
   `jenny-server` wires, so the hub and the authorizer judge from one snapshot. When the
   snapshot is past `max_staleness`, `ScopeTree` says so, and scope-filtered streams end
   rather than deliver on stale ancestry. Without stored scopes, a scope matches
   exactly. An event without `event-scopes` never reaches a scope-filtered stream, so an
   event that forgets its scopes is missing, not leaked. Read from NATS, `event-resource`
   and `event-scopes` are trusted as the caller headers are (ADR-006): only when the
   NATS server required authentication (`Nats::is_authenticated`). The NATS source
   refuses to start otherwise, since isolation would rest on headers anyone can write.
6. **Authorization.** Opening a stream (the SSE `GET`, the WebSocket handshake, the gRPC
   call) passes the gate like any route or method (ADR-011, ADR-021), and then a
   subscription check through the `Authorizer` port, with action `subscribe`:
   - a stream about one resource asks about that resource, which a loader the service
     gives the stream builds with its parents (usually the use case's read), because
     only the service knows which scopes a note is in;
   - a stream within a scope (`?scope=`, or the gRPC request's `scope`) asks about
     `Scope::"<id>"`;
   - a stream declared unscoped asks about the adapter (`Adapter::"urn:<adapter>"`),
     and sees every tenant.
   A route grant does not cover `subscribe`, so a policy must grant it, in the scopes'
   terms (`resource in Scope::"acme"`). `jenny-server` merges the action into the
   service's Cedar schema, as it merges gRPC's methods (`add_schema_fragment`), once the
   service uses the feed: for `User`, `System` and `Certificate` (since #69, ADR-023
   Decisions 4) on `Scope`, `Adapter` and the kinds
   its loaders build. Cedar declares an action's `appliesTo` once, so a service lists
   those kinds (`JennyServer::stream_resource_kinds`) rather than declaring `subscribe`
   itself, and its schema declares `Scope` once, as the reference `http.cedarschema` does. A
   refused check answers `403` problem JSON, or `PERMISSION_DENIED`. After opening, a
   stream filters by kind, resource and scope. Per-event Cedar checks are not built.
   WebSocket messages after the handshake are authorized by the use case, with the
   handshake's `Context`.
7. **Credential expiry.** Each authenticator whose credential expires records when, as a
   `Context` extension (`CredentialExpiry`): a JWT's `exp`, a signed API key's `exp`
   (ADR-023), a stored API key's `expiration` when it has one, an introspected token's
   `exp` (ADR-024), and a client certificate's `notAfter` (ADR-023). A credential without
   an expiry records none. A stream ends at that time: SSE ends the response, WebSocket
   closes with 1008 (policy violation), and a gRPC server stream ends with
   `UNAUTHENTICATED`. The client reconnects with a fresh credential.
8. **Resuming.** No replay. On an event stream, a request carrying `Last-Event-ID` (over
   WebSocket `?last_event_id=`, since a browser cannot set headers on one; over gRPC, a
   `last_event_id`) first receives a `reset` event, then new events only,
   and the client re-reads. Over SSE its data is `{}`: `EventSource` dispatches no event
   without a `data` line, and axum writes none for empty data. The live resource resumes
   by version instead (11).
9. **Frames.** `Sec-WebSocket-Protocol` selects the WebSocket encoding. `jenny.json`
   (text frames, JSON) is built. `jenny.proto` (binary protobuf, ADR-021) is reserved. A
   handshake that names no subprotocol gets JSON, and one that names only unknown
   subprotocols is refused. A message the handler fails is answered with the text frame
   `{ "error": <problem JSON> }`; since #122, a problem that REST would send with
   `Retry-After` (a 503) adds `"retry_after": <seconds>` beside `error`, in the same
   whole seconds, since a frame has no headers. The field is additive and present exactly
   when the problem has one. Over gRPC an event is a message of jenny's own (`id`, `name`,
   `resource`, `scopes`, `occurred_at`, and the payload as `google.protobuf.Value`,
   since event payloads stay JSON, ADR-021), or a `reset`. Built by #110 as
   `jenny_grpc::streams`: `Subscribe`, `StreamEvent` (`oneof kind { Event, Reset }`),
   `Event`, `Reset` (with the version a live resource's client re-reads at least, 0 on an
   event stream), `WatchRequest`, `Change` (`oneof kind { Patch, Reset }`) and `Patch`.
   ADR-021 keeps one package per contract, and a contract cannot import another, so they
   are not a `jenny.streams.v1` package of their own: `streams::messages` registers them
   into the service's contract, and its `.proto` declares them in its own package (decided
   on 2026-12-03, in #110; their names are then taken there).
10. **Runtime.** Streams end when the listeners close after `shutdown_delay`, and the
    drain does not wait for them. SSE ends the response, WebSocket closes with 1001 (and
    with 1011, internal error, if its feed ends while the server runs), and
    gRPC ends with `UNAVAILABLE` (already built, ADR-021). Heartbeats are SSE comment
    lines and WebSocket pings; gRPC streams get none in this series. A `server.streams`
    section sets the heartbeat interval, the open-stream limits per instance and per
    principal, shared by SSE, WebSocket and a service's gRPC streams (exceeding either
    answers `429` problem JSON, or `RESOURCE_EXHAUSTED`), the queue size for each feed
    subscriber, and the source (3): `heartbeat_seconds` (15), `max_per_instance` (1000),
    `max_per_principal` (10), `queue` (64) and `source`, built by #52 and #109; the
    runtime is `jenny_core::streams`' `StreamRuntime`, which `jenny-server` hands to every
    request and stops when the listeners close. The framework's own gRPC streams (`grpc_health`'s
    `Watch`, reflection) are not counted, nor ended at expiry: they are not the
    service's. A gRPC adapter gets the same `StreamLimits` from `jenny-server`
    (`GrpcAdapter::stream_limits`), and a service's plain server stream holds a slot
    from them, taken after the request is decoded and before the handler runs; one called
    without a principal (no authentication) counts against the instance's limit only
    (`StreamLimits::acquire_anonymous`). Without `streams` no limits are handed over and
    plain server streams are unlimited; they still end at expiry. A feed subscriber whose queue is full is disconnected and counted
    (ADR-026), never buffered without bound.
11. **The live resource.** Unlike an event stream, which carries events of the kinds
    it lists, the live resource carries only the patches of one resource.
    `GET <resource>/changes`, with `Last-Event-ID: <version>` or `?since=<version>`,
    streams `<kind>.updated` patches. Each SSE event's id is the version that patch
    produces. A client whose version is not the current one, or that gave none,
    receives `reset` (`{ "version": n }`, no id), as does one whose stream misses a
    patch, and re-reads. Its opening read, through the use case, is also the resource stream's
    loader (6). Over gRPC it is a server-streaming method (`GrpcRoutes::live`; `Watch` in the example service)
    taking the id and `since`, each message holding the version and the patch's
    operations, or a `reset`; it is authorized and resumed the same way.

## Consequences

- Feed-backed streams depend on messaging, through `StreamHub` (so they need the
  `messaging` feature), and multi-replica streaming on NATS subjects and an
  authenticated NATS. The expiry of a service's plain gRPC streams does not; the limits
  they share with the other streams come from `jenny-server`'s `streams` feature, which
  implies `messaging`, unless code sets them (`GrpcAdapter::stream_limits`).
- Turning on `streams` beside `grpc` puts a service's existing plain server streams
  under `server.streams`' limits, by default 1000 per instance and 10 per principal.
- Ingress and load-balancer timeouts become deployment settings that matter (ADR-027).
- The feed's per-subscriber queues bound the memory each stream can hold; a client that
  cannot keep up loses its stream instead of growing the server's memory.
- Events about scoped resources must name their scopes, or scope-filtered streams do not
  see them: declaring them on the event and the aggregate becomes part of writing one.
- Policies gain an action, `subscribe`, that each service grants on purpose: a stream is
  closed until a policy opens it.

## Not built yet

- Replaying `Last-Event-ID` from a JetStream stream.
- Retaining outbox rows for replay: the relay deletes what it published (ADR-016).
- Per-event Cedar checks.
- The live resource over WebSocket.
- The `jenny.proto` WebSocket subprotocol.
- Heartbeats for gRPC streams (HTTP/2 keep-alive pings on the listeners).
- A scaffold option for streams (`cargo jenny`).
