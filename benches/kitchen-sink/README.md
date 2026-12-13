# jenny-bench

Load benchmarks of the `kitchen-sink` example (`examples/kitchen-sink`), the composition
root that exercises every backend, driven over the wire. Not published, and not a CI
gate: shared runners are too noisy for numbers to mean anything there. Run it on demand
to compare two commits on one machine.

The same reads and writes run over REST and over gRPC (`notes.v1.Notes`, on the same
port), so the two adapters' costs can be compared on one binary. The streams scenarios
measure the event streams' fan-out: how quickly a write's event reaches 1, 100 or 1000
subscribers over SSE and WebSocket, and what the subscribers cost the writers. The
contention scenarios measure single-key contention per store: 1 to 8 writers replacing
one note. The objects scenarios measure attachment upload and download at 1 KiB, 64 KiB
and 1 MiB on memory, a directory and S3, and the graph scenarios links between notes in
memory and in Apache AGE.

The harness is a binary of its own and depends on no jenny crate. It builds the example
in release mode once per feature set, then runs each scenario against a fresh child
process of it, on a free loopback port, with fresh backend state. Client and server
never share a runtime.

## Run

```sh
just bench                                   # every scenario, 20s each after a 5s warm-up
just bench postgres-open nats                # scenarios whose name contains either filter
just bench grpc                              # every REST run beside its gRPC twin
just bench --duration 5s --warmup 1s --seed-size 100 -get
just bench streams --duration 2s --warmup 1s --subscribers 1,10   # a quick streams check
just bench contend --duration 5s --warmup 1s --seed-size 10       # one note, 1 to 8 writers
just bench objects --duration 2s --warmup 1s                      # attachments, every blob store
just bench graph --duration 2s --warmup 1s --seed-size 50         # links, memory and AGE
```

`just bench` starts the backends the selected scenarios need, once (Postgres 18; NATS
with JetStream and a token of the run's own; RustFS with a bucket `jenny-bench`, as
`just test-objects` starts it; Postgres 18 with Apache AGE, the image `just test-age`
runs; in docker on `127.0.0.1`), stops them on exit, and runs `jenny-bench run` with the
same arguments. Memory-only scenarios, and `objects-file`, need no docker. Without
`just`, set `JENNY_BENCH_POSTGRES_URL`, `JENNY_BENCH_NATS_URL` and (for the NATS stream
source, which needs an authenticated NATS) `JENNY_BENCH_NATS_TOKEN`,
`JENNY_BENCH_S3_URL` (the endpoint, `http://127.0.0.1:<port>`, of a server with a bucket
`jenny-bench`, and its credentials in `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and
`AWS_REGION`) and `JENNY_BENCH_AGE_URL` yourself and run
`cargo run --release -p jenny-bench -- run …`.

| Option | Default | |
|---|---|---|
| `--concurrency` | 32 | clients, each on a connection of its own: HTTP/1.1 keep-alive for REST, HTTP/2 (h2c) for gRPC |
| `--duration` | 20s | the measured window per scenario (`500ms`, `20s`, `1m`) |
| `--warmup` | 5s | how long the clients run before measuring starts; those samples are discarded |
| `--seed-size` | 1000 | notes created before each scenario (the graph scenarios link each to 5 others) |
| `--writers` | 8 | writers of the streams scenarios, each on a connection of its own |
| `--subscribers` | `1,100,1000` | subscriber counts of the streams scenarios, a scenario each |
| `--contenders` | `1,2,4,8` | writer counts of the contention scenarios, a scenario each; they replace `--concurrency` there |

`jenny-bench list` prints every scenario. Ctrl-C during a scenario stops its service
(SIGTERM, then a kill after 20s; from a terminal the service gets the SIGINT too, and
starts its own shutdown) and writes the report of the scenarios done so far. A service
that exits during a scenario fails it.

## Reports

Each run writes `target/bench/<UTC timestamp>/report.json` and `report.md`, and prints
the Markdown: one table per store, a row per scenario, with requests, req/s, latency
p50/p90/p99/p99.9/max in µs, and errors by status. A store whose scenarios run over both
protocols gets a second table beneath: each REST run beside its gRPC twin, with req/s,
p50, p99 and errors of both and the change from REST to gRPC. The streams stores get a
table of their own (see [Streams](#streams)), and the objects stores a size and MiB/s
column, then a table of MiB/s by store (see [Objects](#objects)). The report is stamped
with the commit (and whether the tree was dirty), the CPU count, `rustc -V`, the OS, the
backend images and the parameters. Each service's own output is in `logs/<scenario>.log` beside
it.

```sh
cargo run -q --release -p jenny-bench -- compare target/bench/<a>/report.json target/bench/<b>/report.json
```

prints, per scenario in both, req/s, p50 and p99 of each and the change from `a` to `b`
(for a streams scenario, the writers'), then the streams scenarios' delivery p50 and
p99 and share delivered, then the scenarios only one of them has.

## Scenarios

`<store>-<open|secured>-<workload>`, every combination, and on the `-grpc` stores
`<store>-<open|secured>-<rest|grpc>-<workload>`: each workload over REST, then over
gRPC, against the same binary built with `grpc`. So `just bench grpc` runs the twins,
`just bench grpc-get` only the gRPC side of `get`, and `just bench -rest-` only the REST
side.

| Store | Features | |
|---|---|---|
| `memory` | `server` | the notes in the process |
| `postgres` | `server,persistence` | one `jsonb` row per note, in a database created for the scenario |
| `postgres-outbox` | `server,persistence,messaging` | the same, with `JENNY__PERSISTENCE__POSTGRES__OUTBOX=true`: each write commits its event, and the relay forwards it to the in-process bus |
| `nats` | `server,messaging` | a NATS key-value bucket, in a namespace (`JENNY__MESSAGING__NAMESPACE`) of the scenario's own |
| `memory-grpc` | `server,grpc` | as `memory`, REST and gRPC |
| `postgres-grpc` | `server,persistence,grpc` | as `postgres`, REST and gRPC |

`open` runs `config/open.yaml`. `secured` adds the `security` feature and runs
`config/secured.yaml`: signed API keys (the throwaway `docs/data/test-keys/ed25519.pem`),
the example's Cedar policies (`examples/kitchen-sink/policies/`) and stored scopes
beside the notes. The harness mints a `Writer` key restricted to the `notes` scope and
an `Admin` key with the built binary's own `keys mint`, makes the writer a member of a
stored scope `notes`, and every request carries `authorization: ApiKey …` (a header
over REST, metadata over gRPC), so authentication, the credential's scope check, the
membership lookup and Cedar are all in the measurement. The policies' `writers` grant
covers both protocols.

| Workload | Each REST request | Each gRPC call |
|---|---|---|
| `create` | `POST /api/notes` | `Create` |
| `get` | `GET /api/notes/{id}`, a random seeded note | `Get`, the same |
| `list` | `GET /api/notes`, the default page (50 notes) | `List`, the default page |
| `update` | `PATCH /api/notes/{id}` (JSON Patch of the body) with `if-match` on the note's current ETag; on the `-grpc` stores `PUT /api/notes/{id}` of the whole note instead | `Update` (the whole note) with `expected_version` at the version it last saw |
| `mixed` | 80% `get`, 10% `list`, 10% `create` | the same mix |

For `update`, each client updates notes of its own, so 412s and `FAILED_PRECONDITION`s
are not the measurement. Every workload runs on the seeded notes (always created over
REST), and `create` and `mixed` add to them as they go. The gRPC client is tonic over
one h2c connection per client with messages written out by hand from the example's
`proto/notes.v1.proto`, no generated code. A request that starts in the measured window
counts; a non-2xx answer, a gRPC status other than `OK`, or a transport error (including
no answer within 30s) is an error, counted by HTTP status, by gRPC status name
(`FAILED_PRECONDITION`) or as `transport`, and never stopping the run. `requests`
counts them all, req/s only the successful ones.
Latencies cover every answered request, errors included; a transport error has none.

## Contention

`<store>-open-contend-w<writers>`, on `memory`, `postgres`, `postgres-outbox` and `nats`:
every writer, each on a connection of its own, replaces the same seeded note with
`PUT /api/notes/{id}` and no `if-match`, a body of its own each time. That is an
unconditional change (`StoreExt::change` with no expected version): a save that loses
the race against another writer answers 409, which the writer counts as an error and
does not retry. So req/s is the note's successful writes per second, and the 409s
against `requests` are the share of attempts refused. The rows of a store, from one
writer up, say what contention on a single key costs it (#237).

## Objects

`objects-<memory|file|s3>-open-<attach|download>-<1k|64k|1m>`: the example built with
`objects`, open, its notes in memory and `server.body_limit` raised to 2 MiB (the
default, 256 KiB, refuses a 1 MiB attachment).

| Store | Attachments in |
|---|---|
| `objects-memory` | memory: no `objects.url` |
| `objects-file` | `file://`, a fresh directory under the system's temporary directory, removed after the scenario |
| `objects-s3` | `s3://jenny-bench/<scenario's own prefix>` on `just bench`'s RustFS; the prefixes stay until the container goes |

| Workload | Each request |
|---|---|
| `attach` | `PUT /api/notes/{id}/attachment` of 1 KiB, 64 KiB or 1 MiB, on a random one of the first 100 seeded notes |
| `download` | `GET /api/notes/{id}/attachment` of one of them, each attached (at the scenario's size) before the clients start |

Each attachment is a fixed byte pattern sent as `Content-Type: application/octet-stream`,
which the example stores as the blob's content type: S3 and memory keep it, and
`objects-file` stores the bytes without it, as `file://` keeps no content type. At most
100 notes have an attachment, so a run keeps at most 100 MiB in memory or on disk
whatever `--seed-size` says. MiB/s is req/s times the size: the payload alone, not headers.

## Graph

`graph-<memory|age>-open-<link|unlink|links>`: the example built with `graph`, open. On
`graph-memory` notes and links are in memory; on `graph-age` both are in Postgres with
Apache AGE, a database per scenario (the links in the graph `notes`, which the service
creates at startup). Before the clients start, every seeded note is linked to 5 other
seeded notes at random (fewer when `--seed-size` leaves fewer), over REST: each note's
first link one at a time, then the rest in parallel. AGE has no uniqueness constraint, so
concurrent `MERGE`s of one vertex could both create it (and on an empty graph race to
create its label); after the serial pass every note has exactly one vertex. AGE runs
without `shared_preload_libraries` (one of `just test-age`'s two modes), so each
transaction runs `LOAD 'age'` first.

| Workload | Each request |
|---|---|
| `link` | `PUT /api/notes/{id}/links/{target}` between two random seeded notes (a `MERGE`; the service reads both notes first) |
| `unlink` | `DELETE /api/notes/{id}/links/{target}` of a random seeded link |
| `links` | `GET /api/notes/{id}/links` of a random seeded note: what it links to, and what links to it |

Links that `unlink` has removed stay removed, so as a run goes on more of its deletes
find nothing to delete (still a 204, and on AGE still the `MATCH`); `link` adds edges to
the graph it measures. Read them as the cost of the request on a graph of about
`--seed-size` × 5 links, not of a steady state.

## Streams

`streams-<bus|nats>-<sse|sse-note|ws>-s<subscribers>`: the example built with `security`,
`streams` and `websocket` (opening a stream asks Cedar's `subscribe`), on
`config/streams-bus.yaml` or `config/streams-nats.yaml`. The harness mints one `Writer`
key, which the example's `stream-followers` policy lets subscribe to `Scope::"notes"`
and its notes, and every subscriber and writer uses it: the configs lift
`server.streams.max_per_instance` and `max_per_principal` far above any subscriber
count, and `queue` to 4096 events, so the limits are not what is measured. They also
send a heartbeat every second.

| Source | Store | `server.streams.source` |
|---|---|---|
| `bus` | memory | `bus`: the in-process bus |
| `nats` | a NATS key-value bucket | `{ nats: { stream: BENCH } }`: the example forwards every event through its gateway to `BENCH.<namespace>.<event>`, and its streams follow those subjects. The harness makes the JetStream stream `BENCH` (in memory) before the scenario and deletes it after; the NATS requires `just bench`'s token |

| Subscriber | Each subscriber opens | Each write |
|---|---|---|
| `sse` | `GET /api/notes/events?scope=notes`, Server-Sent Events | `POST /api/notes`: a `note.created` on the scope |
| `sse-note` | `GET /api/notes/{id}/events`, Server-Sent Events on one note, created first | `PUT /api/notes/{id}` of that note with a new title: a `note.updated` on it |
| `ws` | `GET /api/notes/{id}/socket` (subprotocol `jenny.json`), one note created first | `PUT /api/notes/{id}` of that note with a new title: a `note.updated` on it |

`sse-note` and `ws` carry the same events through the same filter to the same writers,
so they compare the transports alone; `sse` and `ws` differ in the event, the filter and
the write as well (`POST` vs `PUT`), so do not read that pair as SSE vs WebSocket.

First every subscriber opens its stream (64 at a time) and receives its first heartbeat
(an SSE comment, a WebSocket ping) or event, so all of them are receiving before the
clock starts; then the writers run the closed loop for the warm-up and the window. Each
write's title is a nonce, `bench-stream w<writer> n<seq> t<nanoseconds>`, the time it
was sent on the harness's one clock, so each event a subscriber receives is matched to
the write that caused it (by the `note.created`'s title, or the `/title` the
`note.updated`'s patch replaces on the subscribed note), and its delivery latency is
its receive time minus that send time. After the window the harness waits for events
still on their way (until all are in, 2s without a new one, or 10s), then closes the
streams.

Per scenario: writes/s, the writes' p50 and p99, and the change of writes/s from the
same subscriber kind's first (fewest-subscriber) row, which is what the subscribers
cost the writers; delivery p50/p90/p99/max; events expected (each successful write
sent in the window, once per subscriber) and delivered; and the streams that ended
before the harness closed them: `lagged` (a WebSocket closed with 1013, its feed fallen
behind), `dropped` (an SSE stream the server ended, which says no reason, so a lag
there counts here; another WebSocket close) and `disconnects` (a broken connection). A
stream that ends is not reopened, so its missing events show in `delivered`. Every
`sse-note` and `ws` writer renames the same note, so some saves lose the race with
another writer: those 409s are counted as `conflicts` and retried, not errors, and
cause no event. A write that commits but whose answer is lost (a transport error, a
5xx) is a write error and not expected, yet its event still arrives, so `delivered`
can then exceed `expected`.

## Caveats

- One host: the clients, the service and docker share its CPUs, and the backends are
  reached over loopback. Numbers compare commits on one machine, never machines.
- The service runs with the example's defaults (Postgres pool of 10, logs at `warn`).
- Short runs (`--duration 2s`) check that everything works, not how fast it is.
- On the `-grpc` stores, REST's `update` is a `PUT` of the whole note with `if-match`,
  the same work as gRPC's `Update`, so the pair compares the protocols alone. A JSON
  Patch would add the service's own read and patch to the REST side; the REST-only
  stores keep bench 1/4's patch, so their numbers stay comparable with older reports,
  and `memory-open-update` is not `memory-grpc-open-rest-update`.
- Filters are substrings: `memory` and `postgres` also select the `-grpc` stores'
  scenarios, `nats` the `streams-nats` ones, `-s1` also `-s100` and `-s1000`, `-sse`
  also `-sse-note` (`-sse-s` selects `sse` alone), `-link` also `-links`, `memory`
  also `objects-memory` and `graph-memory`, and a bare `just bench` runs all 138
  (about an hour at the defaults).
- `just bench`'s NATS requires a token since the streams scenarios, so the `nats-*`
  load scenarios authenticate too: a small difference from reports written before them.
- Streams: the subscribers, the writers and the service share one host's CPUs. At large
  subscriber counts the harness's own receive loop, a thousand streams parsed in one
  process, is part of every delivery latency and of the writers' slowdown: the numbers
  show where fan-out gets expensive on this machine, not what a thousand separate
  clients would see. To tell the two apart, pin them to separate CPUs: run the bench
  under `taskset -c 0-6` and move each service process to the others
  (`taskset -a -p -c 7-13 <pid>`), then compare the processes' CPU time
  (`/proc/<pid>/stat`). On a 14-CPU machine at 1000 subscribers the harness used about
  two of its seven CPUs while the service was the busy side (#238).
