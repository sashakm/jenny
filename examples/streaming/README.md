# The `streaming` example

A live board of cards that streams its changes as they happen, over Server-Sent
Events, WebSocket and gRPC, to clients of any replica (ADR-022).

```text
domain/            a card (title, column, position, assignee), its events, its port
application/       the use cases: a board's cards, create, read, move, assign
adapter/
  inbound/streams  what a board's stream and a live card are, declared once
  inbound/rest     HTTP in, and the streams as SSE
  inbound/socket   the board's WebSocket: its events out, moves in
  inbound/grpc     the streams as `boards.v1.Boards/Watch` and `WatchCard`
policies/          who may read, move and follow (Cedar)
main.rs            the composition root
```

One domain on one backend: cards in a NATS key-value bucket, their events on a
JetStream stream, no in-memory fallback. The three transports are thin adapters over
one source (`JennyServer::feed`) and one declaration (`adapter/inbound/streams.rs`):
streaming is an adapter's concern, and no use case knows it happens.

## What streams

- **A board's events.** `GET /api/boards/{id}/events` (SSE), `GET /api/boards/{id}/ws`
  (WebSocket) and `boards.v1.Boards/Watch` (gRPC, `{"resource": "<board>"}`) carry the
  events whose resource is that board (`#[event(resource = board)]`), and of the listed
  kinds only: `card.created` and `card.moved`. `card.assigned` is about the board too and
  is not on the list, so no client ever receives it: it names a person, and is for a
  notification service, not for everyone watching. Nothing a client sends adds a kind.
- **A live card.** `GET /api/cards/{id}/live` (SSE) and `boards.v1.Boards/WatchCard`
  (gRPC) carry a card's `card.updated` patches (RFC 6902), which every change announces
  (`announcing_changes`). Read the card (`ETag: "3"`), open
  `/api/cards/{id}/live?since=3` (or send `Last-Event-ID: 3`), and apply each `patch`
  event's operations to the copy you read; its `id` is the version the card is at then.

Each opens like a request: the gate on the route or method (a `GET`, or
`/boards.v1.Boards/Watch`), then Cedar's `subscribe` on `Board::"<id>"`, or on
`Card::"<id>"` within its board. No route grant covers `subscribe`: `policies/board.cedar`
grants it to editors and viewers on purpose; an auditor may read every card and opens
no stream.

**Which transport when.** SSE first: it is plain HTTP, a browser's `EventSource`
reconnects by itself, and every proxy understands it. WebSocket where the client talks
back: here, a board view that moves cards by sending
`{ "card": "<id>", "column": "doing", "position": 0 }` on the socket it watches with.
gRPC for services and clients that already speak it.

**A WebSocket message passes no gate.** The handshake does (the `GET`, then
`subscribe`), and its `Context` is kept for the connection. Each move goes to the same
`move_card` use case as `POST /api/cards/{id}/move`, which asks Cedar about `move-card`
on the card with that context. A viewer may open the socket and may not move: the move
is answered `{ "error": <problem JSON> }`, and the socket stays open.

**One replica or more.** With `server.streams.source: bus` a stream sees the events of
its own replica only. That is enough for one replica, and wrong for more: a client of
replica A would never hear of a card moved through replica B. With
`{ nats: { stream: BOARD } }` (`config.yaml`), `main.rs` subscribes a gateway that sends
every event of the service to the JetStream stream `BOARD`, as
`BOARD.<namespace>.<event name>`, and every replica's streams follow those subjects. The
NATS must require authentication, because the streams filter on event headers, which
are trusted only then: the service refuses to start otherwise. The stream must exist; jenny
never creates one.

**Reconnecting: the "cannot resume, re-read" marker.** There is no replay. A client
that reconnects with `Last-Event-ID` (over WebSocket `?last_event_id=`, over gRPC
`last_event_id`) first gets `reset`, then new events only: what happened while it was
away is lost to the stream. On `reset`, re-read the board (`GET
/api/boards/{id}/cards`) and carry on from the stream. A live card does the same with
versions: a client whose version is not the current one, or whose stream misses a patch,
gets `reset` with `{ "version": n }`; it re-reads the card and opens the stream again
from that version. A stream also ends when its client falls too far behind, when the
key it opened with expires (SSE ends, the WebSocket closes 1008, gRPC ends
`UNAUTHENTICATED`) and at shutdown (WebSocket 1001, gRPC `UNAVAILABLE`); in each case the
client reconnects, with a fresh key after an expiry.

**Heartbeats and idle timeouts.** An idle SSE stream gets a comment line, and a
WebSocket a ping, every `server.streams.heartbeat_seconds` (15). Ingress and
load-balancer idle timeouts must be longer than that (ADR-027), or they cut streams
that are only quiet. gRPC streams get no heartbeat from jenny: HTTP/2 keep-alive is the
transport's.

**Limits.** A principal may hold `server.streams.max_per_principal` streams (10) on a
replica, SSE, WebSocket and gRPC together; past it a stream is refused with 429 (gRPC
`RESOURCE_EXHAUSTED`). The limit is each replica's.

## Run it

A NATS with JetStream that requires authentication, and the stream:

```sh
docker run -d --rm -p 4222:4222 nats -js --user board --pass board
docker run --rm --network host natsio/nats-box nats -s nats://board:board@localhost:4222 \
  stream add BOARD --subjects 'BOARD.>' --max-age 1h --defaults
```

Two replicas, on two ports:

```sh
F=server,messaging,streams,websocket,security,grpc
export JENNY__MESSAGING__NATS__AUTH__PASSWORD=board
cargo run --example streaming --features $F -- --config-path examples/streaming/config.yaml
cargo run --example streaming --features $F -- --config-path examples/streaming/config.yaml \
  --address '[::]:8001'
```

Keys for an editor and a viewer, minted offline with the example's signing key:

```sh
ED=$(cargo run -q --example streaming --features $F -- \
  --config-path examples/streaming/config.yaml keys mint --owner ada --expires 1h \
  --attr 'roles=["Editor"]')
VI=$(cargo run -q --example streaming --features $F -- \
  --config-path examples/streaming/config.yaml keys mint --owner vic --expires 1h \
  --attr 'roles=["Viewer"]')
```

Follow board `launch` on the first replica, three ways:

```sh
curl -N localhost:8000/api/boards/launch/events -H "authorization: ApiKey $VI"
websocat -H "authorization: ApiKey $VI" --protocol jenny.json ws://localhost:8000/api/boards/launch/ws
grpcurl -plaintext -H "authorization: ApiKey $VI" -d '{"resource": "launch"}' \
  localhost:8000 boards.v1.Boards/Watch
```

Change it through the second, and all three see it:

```sh
CARD=$(curl -s -X POST localhost:8001/api/boards/launch/cards -H "authorization: ApiKey $ED" \
  -H 'content-type: application/json' -d '{"title": "Write the post", "column": "todo"}' | jq -r .id)
curl -X POST localhost:8001/api/cards/$CARD/move -H "authorization: ApiKey $ED" \
  -H 'content-type: application/json' -d '{"column": "doing"}'          # card.moved
curl -X PUT localhost:8001/api/cards/$CARD/assignee -H "authorization: ApiKey $ED" \
  -H 'content-type: application/json' -d '{"assignee": "ada"}'          # not streamed
curl -X POST localhost:8001/api/cards/$CARD/move -H "authorization: ApiKey $VI" \
  -H 'content-type: application/json' -d '{"column": "done"}'           # 403
```

Into the `websocat` session, as the editor rather than the viewer, type
`{"card": "<id>", "column": "done", "position": 0}` to move a card; as the viewer, the
same gets an error frame. A live card:

```sh
curl -i localhost:8000/api/cards/$CARD -H "authorization: ApiKey $VI"   # ETag: "3"
curl -N "localhost:8000/api/cards/$CARD/live?since=3" -H "authorization: ApiKey $VI"
grpcurl -plaintext -H "authorization: ApiKey $VI" -d "{\"id\": \"$CARD\", \"since\": 3}" \
  localhost:8000 boards.v1.Boards/WatchCard
```

## Test it

```sh
just test-nats
```

The recipe starts a NATS with mutual TLS (which requires authentication) and runs
`cargo test -p jenny --features server,messaging,streams,websocket,security,grpc
--example streaming` against it. Each test boots two `build()`s on that NATS, with a
namespace and a JetStream stream of its own that it removes after, a one-second
heartbeat and three streams per principal, and covers:

- an SSE, a WebSocket and a gRPC `Watch` client of replica A seeing a card moved
  through replica B; a stream for one board receiving nothing of another; an unlisted
  kind (`card.assigned`) never sent; heartbeats on an idle stream; an auditor, who
  passes the gate, refused by `subscribe`;
- resuming: an SSE client that reconnects with `Last-Event-ID` after missing a move gets
  `reset`, and its re-read shows the move;
- a live card read at version `n` on A receiving the patches of two changes made on B,
  tagged `n+1` and `n+2`, which applied to the body read give the current one; `reset`
  for a client behind; `WatchCard` over gRPC;
- a WebSocket move refused by the use case answered with an error frame, the socket
  still working;
- the per-principal limit across protocols, per replica; streams ended when their key
  expires;
- at shutdown the SSE response ends, the WebSocket closes with 1001 and gRPC ends with
  `UNAVAILABLE`, and shutdown does not wait for them.

`JENNY__MESSAGING__NATS__URL`, with the rest of `messaging.nats` from the environment,
points it at a NATS of your own instead. Without either it prints "skipping" and
passes, except under `CI`.
