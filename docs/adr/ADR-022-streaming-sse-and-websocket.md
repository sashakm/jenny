# ADR-022: Streaming with Server-Sent Events and WebSocket

**Status:** Accepted — not implemented: the event feed is built by #51, SSE streams by #52, WebSocket by #53, the live resource by #54
**Date:** 2026-11-20 (accepted 2026-12-01)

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

### SSE first, WebSocket where the client talks back

**Server-Sent Events** (`text/event-stream`, axum's `Sse`) for server-to-client streams.
SSE is plain HTTP, passes proxies and HTTP/2, and browsers reconnect by themselves with
`Last-Event-ID`. It needs nothing new from the gate, because opening a stream is a `GET`
on a route template, authorized like any other.

**WebSocket** (axum's `ws`) where the client sends as well: collaborative editing,
interactive sessions. The upgrade is a `GET` and is authorized at the handshake. Messages
after it are not requests, so authorizing each one is the use case's job, with the
`Context` of the handshake.

gRPC server streaming (ADR-021) would share the same source, and waits for `jenny-grpc`
(#18).

### The source is a port, `EventFeed`

A stream does not subscribe to the bus itself. `jenny-rest` must not depend on
`jenny-messaging` (ADR-001, ADR-002), so a stream cannot be a `BusHandler` written in the
REST adapter. Instead `jenny_core::port::EventFeed` hands a subscriber the events of an
explicit list of kinds, optionally only those about one resource. `jenny-messaging`'s
`StreamHub` implements it: one bus subscription per event kind, fanned out to a bounded
queue for each subscriber, indexed by resource. `jenny-rest` depends only on the port,
and `jenny-server` wires the hub, as it wires bus handlers (`JennyServer::handle`).

One bus subscription per connection was rejected: it does not scale with NATS, where each
would be a subscription on the server, and it leaves the limits and the metrics nowhere
to live.

With the in-process bus a client sees only the events of the replica it is connected
to. With NATS subjects every replica sees every event. Streams work on the in-process bus
for one replica and development, and streaming across replicas needs the events on NATS
subjects. Both are documented where streams are configured, because a stream that
silently misses half the events is the failure everyone hits first.

### Which events, to whom

Events are internal contracts, so a stream exposes an explicit list of event kinds, not
everything on the bus. A `DomainEvent` so far has only a name and a payload; only
`<kind>.updated` (`jenny_core::port::Updated`) carries the id of what it is about. So
`DomainEvent` gains `fn resource(&self) -> Option<String>`, which the bus writes as the
reserved `resource` header (beside `event-id` and the others, ADR-006; an enricher
cannot set it, ADR-032), and a stream opened for `/notes/{id}/events` delivers the
events about that note only, whatever their kind, reading the header without decoding
the payload. Evaluating Cedar for every event is possible, at a cost per
event and per subscriber; streams authorize the subscription and filter by kind and
resource instead.

### Resuming

`Last-Event-ID` can only resume from a log that can be replayed, keyed by the event id
that already travels as the `event-id` header (ADR-006). The outbox is not one: the relay
deletes the rows it published (ADR-016). A JetStream stream could be, and is not used
yet. So a reconnecting client gets new events only, and the stream says so with a
`reset` event first, so the client knows to re-read.

### The runtime around long-lived responses

- On shutdown, streams end when the drain starts. SSE ends the response, and the client
  reconnects to another replica. WebSocket sends close code 1001 (going away). The drain
  (ADR-007) then does not wait on them.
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

## Decisions

The questions this ADR left open, and what planning found, as answered on acceptance:

1. **What is built.** SSE streams (#52), WebSocket (#53), and the live resource over SSE
   (#54), on an `EventFeed` port (#51). gRPC server streaming is not built: it waits for
   ADR-021's `jenny-grpc` (#18). Neither is the live resource over WebSocket or gRPC.
2. **The source is a port.** `jenny_core::port::EventFeed` hands a subscriber the events
   of an explicit list of kinds, optionally only those about one resource.
   `jenny-messaging`'s `StreamHub` implements it: one bus subscription per event kind,
   fanned out to bounded queues for each subscriber, indexed by resource. `jenny-rest`
   depends only on the port, and `jenny-server` wires the hub. One bus subscription per
   connection was rejected, because it does not scale with NATS and leaves limits and
   metrics nowhere to live.
3. **Which replica sees what.** On the in-process bus, a stream sees the events of its
   own replica only, which is enough for one replica and for development. Streaming
   across replicas needs the events on NATS subjects. Both cases are documented where
   streams are configured.
4. **Resources.** `DomainEvent` gets `fn resource(&self) -> Option<String>` (default
   `None`), set by `#[event(resource = <field>)]` in the derive. The bus writes it as the
   reserved `resource` header, which envelope headers cannot overwrite (ADR-032), and
   `Updated` fills it with its id. Filtering reads the header and never decodes the
   payload.
5. **Authorization.** Opening a stream (the SSE `GET`, the WebSocket handshake) is
   authorized like any route (ADR-011). After that, a stream filters by kind and
   resource. Per-event Cedar checks are not built. WebSocket messages after the
   handshake are authorized by the use case, with the handshake's `Context`.
6. **Credential expiry.** Each authenticator records the expiry of the credential it
   accepted as a `Context` extension: a JWT's `exp`, a signed API key's `exp` (ADR-023),
   a stored API key's `expiration` when it has one. A credential without an expiry
   records none. A stream ends at that time: SSE ends the response, and WebSocket closes
   with 1008 (policy violation). The client reconnects with a fresh credential.
7. **Resuming.** No replay. On an event stream, a request carrying `Last-Event-ID`
   first receives a `reset` event, then new events only, and the client re-reads. The
   live resource resumes by version instead (10).
8. **WebSocket frames.** `Sec-WebSocket-Protocol` selects the encoding. `jenny.json`
   (text frames, JSON) is built. `jenny.proto` (binary protobuf, ADR-021) is reserved. A
   handshake that names no subprotocol gets JSON, and one that names only unknown
   subprotocols is refused.
9. **Runtime.** Streams end when the drain starts, and the drain does not wait for them.
   SSE ends the response, and WebSocket closes with 1001. Heartbeats are SSE comment
   lines and WebSocket pings. A `server.streams` section sets the heartbeat interval, the
   open-stream limits per instance and per principal (exceeding either answers `429`
   problem JSON), and the queue size for each subscriber. A subscriber whose queue is
   full is disconnected and counted (ADR-026), never buffered without bound.
10. **The live resource.** Unlike an event stream, which carries events of the kinds
    it lists, the live resource carries only the patches of one resource.
    `GET <resource>/changes`, with `Last-Event-ID: <version>` or
    `?since=<version>`, streams `<kind>.updated` patches. Each SSE event's id is the
    version that patch produces. A client whose version is behind the current one
    receives `reset` and re-reads.

## Consequences

- Streaming depends on messaging inbound dispatch, through `StreamHub` (so streams need
  the `messaging` feature), and multi-replica streaming on NATS.
- Ingress and load-balancer timeouts become deployment settings that matter (ADR-027).
- The feed's per-subscriber queues bound the memory each stream can hold; a client that
  cannot keep up loses its stream instead of growing the server's memory.

## Not built yet

- Replaying `Last-Event-ID` from a JetStream stream.
- Retaining outbox rows for replay: the relay deletes what it published (ADR-016).
- Per-event Cedar checks.
- gRPC server streaming (ADR-021, #18).
- The live resource over WebSocket and gRPC.
- The `jenny.proto` WebSocket subprotocol.
- A scaffold option for streams (`cargo jenny`).
