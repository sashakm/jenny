# The `kitchen-sink` example

A complete jenny service, laid out the way jenny expects.

```text
domain/          the hexagon — entities, value objects, events, the ports it owns
application/     use cases — orchestration, and nothing else
adapter/
  inbound/rest   HTTP in: DTOs, TryFrom, status codes
  inbound/grpc   gRPC in, with the `grpc` feature: the same use cases, on the same port
  inbound/events events in, from the bus and JetStream, as System[kitchen-sink/events]
  inbound/tasks  the clock in: a scheduled task, as System[kitchen-sink/tasks]
  outbound/      the driven side: an event publisher and the links between notes
                 (the note and attachment stores are jenny's)
main.rs          the composition root — the only file that knows every layer
```

Run it:

```sh
cargo run --example kitchen-sink --features server -- --config-path examples/kitchen-sink/config.yaml
```

That keeps the notes in memory. With the `persistence` feature and a database URL
they live in Postgres instead, one `jsonb` row each, the table created at startup —
or, with `messaging` and `JENNY__MESSAGING__NATS__URL`, in a NATS key-value bucket:

```sh
docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=notes postgres:18
JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:notes@localhost/postgres \
  cargo run --example kitchen-sink --features server,persistence -- \
  --config-path examples/kitchen-sink/config.yaml

docker run -d --rm -p 4222:4222 nats:2-alpine -js
JENNY__MESSAGING__NATS__URL=nats://localhost:4222 \
  cargo run --example kitchen-sink --features server,messaging -- \
  --config-path examples/kitchen-sink/config.yaml
```

A NATS that wants a client certificate or credentials takes them under
`messaging.nats.tls` and `messaging.nats.auth` (`JENNY__MESSAGING__NATS__TLS__CERT`, …);
nothing in `main.rs` changes, as the runtime builds the connection.

Attachments stay in memory too, unless the `objects` feature and an `objects.url` put
them elsewhere — a directory is enough to try it, an S3 bucket in production:

```sh
JENNY__OBJECTS__URL=file:///tmp/notes \
  cargo run --example kitchen-sink --features server,objects -- \
  --config-path examples/kitchen-sink/config.yaml
```

Links between notes are kept in memory as well, or, with the `graph` feature and a
database that has Apache AGE, in a graph beside the notes:

```sh
docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=notes apache/age:release_PG18_1.8.0
JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:notes@localhost/postgres \
  cargo run --example kitchen-sink --features server,graph -- \
  --config-path examples/kitchen-sink/config.yaml
```

Health, metrics and OpenAPI share the API's port here. With
`JENNY__SERVER__MANAGEMENT__ADDRESS=[::]:8081` they move to a port of their own, at
the same paths, and port 8000 answers `/j/…` with 404
(`the_management_listener_takes_the_framework_endpoints` in the test); with
`security`, `/j/jwks.json`, `/j/keys`, `/j/me/profile` and `/j/scopes` stay on 8000.

With the `security` feature and `security.signed_keys` set, the notes API wants a
key. The service mints them itself, offline with its own binary or over HTTP, and
verifies them with no lookup; Cedar (`policies/notes.cedar`, loaded through
`security.policies` and reloaded on change) decides what they may do, and
a key restricted to scopes or actions can do no more than those allow:

```sh
KEY=$(cargo run -q --example kitchen-sink --features server,security -- \
  --config-path examples/kitchen-sink/config.yaml keys mint --owner me \
  --scope notes --expires 1h --attr 'roles=["Writer"]')
curl localhost:8000/api/notes -H "authorization: ApiKey $KEY"   # 200
curl localhost:8000/j/jwks.json                                  # the public keys

# With `revocation` (in memory here), the owner revokes the key, presenting it in
# full; $JTI is its `jti` claim. From then on it is refused.
curl -X DELETE localhost:8000/j/keys/$JTI -H "authorization: ApiKey $KEY" \
  -H 'content-type: application/json' -d "{\"key\": \"$KEY\"}"     # 204
curl localhost:8000/api/notes -H "authorization: ApiKey $KEY"   # 401
```

(uncomment `security` in `config.yaml` first; its key is a throwaway test key).

With `security.identity` too, profiles live beside the notes, in the same store. A
caller sets what the schema lets users set — seen by Cedar only as
`principal.claimed.<name>` — and an admin writes the trusted rest through a route of
this service's own (the `X` below is any credential other than a signed key, such as
a hashed one from `api_keys`):

```sh
curl -X PATCH localhost:8000/j/me/profile -H "authorization: ApiKey $X" \
  -H 'content-type: application/json' -d '{"display_name": "Ada"}'   # 200, ETag "1"
curl -X PUT localhost:8000/api/profiles/alice -H "authorization: ApiKey $ADMIN" \
  -H 'content-type: application/json' -d '{"attributes": {"department": "editorial"}}'
```

With `security.scopes` too, scopes and memberships live beside the notes as well
(ADR-025). The notes are in `Scope::"notes"` (`policies/entities.json`), and a member
of that scope, or of one nested in it, may read them (`scope-members`); an `Admin`
manages them (`scope-admins`):

```sh
curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
  -H 'content-type: application/json' -d '{"id": "notes"}'                 # 201
curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
  -H 'content-type: application/json' -d '{"id": "editorial", "parents": ["notes"]}'
curl -X PUT localhost:8000/j/scopes/editorial/members/ada -H "authorization: ApiKey $ADMIN"
ADA=$(cargo run -q --example kitchen-sink --features server,security -- \
  --config-path examples/kitchen-sink/config.yaml keys mint --owner ada --expires 1h)
curl localhost:8000/api/notes -H "authorization: ApiKey $ADA"           # 200 now
```

The notes are in `Scope::"shared"` too, where membership alone grants nothing: a
`Delegate` there links the `@delegable` template `scope-reader` for a member, who may
then read them, and unlinks it again (ADR-025):

```sh
curl -X POST localhost:8000/j/scopes -H "authorization: ApiKey $ADMIN" \
  -H 'content-type: application/json' -d '{"id": "shared"}'
curl -X PUT localhost:8000/j/scopes/shared/members/grace -H "authorization: ApiKey $ADMIN"
DELEGATE=$(cargo run -q --example kitchen-sink --features server,security -- \
  --config-path examples/kitchen-sink/config.yaml keys mint --owner dee --expires 1h \
  --attr 'roles=["Delegate"]')
GRACE=$(cargo run -q --example kitchen-sink --features server,security -- \
  --config-path examples/kitchen-sink/config.yaml keys mint --owner grace --expires 1h)
curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 403: a member only
curl localhost:8000/j/scopes/shared/links -H "authorization: ApiKey $DELEGATE"   # what may be linked
curl -X POST localhost:8000/j/scopes/shared/links -H "authorization: ApiKey $DELEGATE" \
  -H 'content-type: application/json' \
  -d '{"template": "scope-reader", "principal": {"kind": "user", "id": "grace"}}'   # 201
curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 200 now
curl -X DELETE localhost:8000/j/scopes/shared/links/<id> -H "authorization: ApiKey $DELEGATE"
curl localhost:8000/api/notes -H "authorization: ApiKey $GRACE"         # 403 again
```

With `streams` (and `security`, since opening a stream asks Cedar's `subscribe`), a
note's events, a scope's notes and a note's patches (a live note) arrive as
Server-Sent Events (ADR-022). A `Writer`
may follow the notes of `Scope::"notes"` (`stream-followers`); a reader who may `GET`
every note follows none. With `server.streams.source: bus`, the default, a stream
sees only the events of the replica its client is connected to; with
`{ nats: { stream: NOTES } }` and `messaging.nats.url`, every event also goes to that
JetStream stream (which must exist and capture `NOTES.<namespace>.>`), and the streams
follow every replica's, on a NATS that requires authentication:

```sh
WRITER=$(cargo run -q --example kitchen-sink --features server,security,streams -- \
  --config-path examples/kitchen-sink/config.yaml keys mint --owner wes --expires 1h \
  --attr 'roles=["Writer"]')
NOTE=$(curl -sX POST localhost:8000/api/notes -H "authorization: ApiKey $WRITER" \
  -H 'content-type: application/json' -d '{"title": "Followed"}' | jq -r .id)
curl -N localhost:8000/api/notes/$NOTE/events -H "authorization: ApiKey $WRITER"
curl -N 'localhost:8000/api/notes/events?scope=notes' -H "authorization: ApiKey $WRITER"
curl -N "localhost:8000/api/notes/$NOTE/changes?since=1" -H "authorization: ApiKey $WRITER"
```

With `websocket` too, a note's socket carries its events and takes renames, as
`{ "title": "…" }`. The handshake passes the gate and `subscribe`;
each message after it is authorized by the `rename` use case, which asks Cedar about
`rename` on the note (`note-renamers`), with the handshake's context:

```sh
websocat -H "authorization: ApiKey $WRITER" ws://localhost:8000/api/notes/$NOTE/socket
{"title": "Renamed"}     # {"renamed": "<NOTE>"}, then the note.updated frame
```

Then poke at it:

```sh
curl localhost:8000/j/health/ready

ID=$(curl -sX POST localhost:8000/api/notes \
  -H 'content-type: application/json' \
  -d '{"title": "Shopping", "body": "milk"}' | jq -r .id)
OTHER=$(curl -sX POST localhost:8000/api/notes \
  -H 'content-type: application/json' -d '{"title": "Recipe"}' | jq -r .id)

curl localhost:8000/api/notes                      # {"items": [...]}
curl -X PATCH localhost:8000/api/notes/$ID -H 'if-match: "1"' \
  -H 'content-type: application/json-patch+json' \
  -d '[{"op": "replace", "path": "/body", "value": "eggs"}]'  # 204, 412 once it moved on
curl -X PUT localhost:8000/api/notes/$ID/attachment -H 'content-type: text/plain' \
  --data-binary 'milk, eggs'                        # 204; GET returns the file
curl -X PUT localhost:8000/api/notes/$ID/links/$OTHER   # 204
curl localhost:8000/api/notes/$ID/links             # {"to": ["<OTHER>"], "from": []}
curl -X POST localhost:8000/api/notes/$ID/archive   # 204
curl -X POST localhost:8000/api/notes/$ID/archive   # 409, already archived
curl -X POST localhost:8000/api/notes -H 'content-type: application/json' \
  -d '{"title": "  "}'                              # 400, title must not be empty
```

With the `grpc` feature the same notes answer gRPC on the same port (`adapter/inbound/grpc.rs`,
ADR-021). With `JENNY__SERVER__ENDPOINTS__GRPC_REFLECTION__ENABLED=true`, `grpcurl`
finds the service by itself:

```sh
grpcurl -plaintext localhost:8000 list
grpcurl -plaintext -d "{\"id\": \"$ID\"}" localhost:8000 notes.v1.Notes/Get
grpcurl -plaintext -d "{\"id\": \"$ID\", \"title\": \"Shopping\", \"expected_version\": 1}" \
  localhost:8000 notes.v1.Notes/Update        # FAILED_PRECONDITION once it moved on
```

With `streams` too, the note's streams above are gRPC methods as well,
`notes.v1.Notes/WatchEvents` and `notes.v1.Notes/Watch`, opened by the same
`subscribe` check (see `adapter/inbound/grpc.rs` for the `grpcurl` lines).

## Test it

```sh
cargo test -p jenny --example kitchen-sink --features server
```

`example_test.rs` boots the real composition root, in memory. `just test-postgres`,
`just test-nats`, `just test-objects` and `just test-age` run it against each backend,
and with `security`, `grpc`, `streams` and `websocket` for the tests behind them.
