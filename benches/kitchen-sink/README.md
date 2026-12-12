# jenny-bench

Load benchmarks of the `kitchen-sink` example (`examples/kitchen-sink`), the composition
root that exercises every backend, driven over the wire. Not published, and not a CI
gate: shared runners are too noisy for numbers to mean anything there. Run it on demand
to compare two commits on one machine.

The same reads and writes run over REST and over gRPC (`notes.v1.Notes`, on the same
port), so the two adapters' costs can be compared on one binary.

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
```

`just bench` starts the backends the selected scenarios need, once (Postgres 18, and
NATS with JetStream, in docker on `127.0.0.1`), stops them on exit, and runs
`jenny-bench run` with the same arguments. Memory-only scenarios need no docker. Without
`just`, set `JENNY_BENCH_POSTGRES_URL` and `JENNY_BENCH_NATS_URL` yourself and run
`cargo run --release -p jenny-bench -- run …`.

| Option | Default | |
|---|---|---|
| `--concurrency` | 32 | clients, each on a connection of its own: HTTP/1.1 keep-alive for REST, HTTP/2 (h2c) for gRPC |
| `--duration` | 20s | the measured window per scenario (`500ms`, `20s`, `1m`) |
| `--warmup` | 5s | how long the clients run before measuring starts; those samples are discarded |
| `--seed-size` | 1000 | notes created before each scenario |

`jenny-bench list` prints every scenario. Ctrl-C during a scenario stops its service
(SIGTERM, then a kill after 20s; from a terminal the service gets the SIGINT too, and
starts its own shutdown) and writes the report of the scenarios done so far. A service
that exits during a scenario fails it.

## Reports

Each run writes `target/bench/<UTC timestamp>/report.json` and `report.md`, and prints
the Markdown: one table per store, a row per scenario, with requests, req/s, latency
p50/p90/p99/p99.9/max in µs, and errors by status. A store whose scenarios run over both
protocols gets a second table beneath: each REST run beside its gRPC twin, with req/s,
p50, p99 and errors of both and the change from REST to gRPC. The report is stamped with the
commit (and whether the tree was dirty), the CPU count, `rustc -V`, the OS, the backend
images and the parameters. Each service's own output is in `logs/<scenario>.log` beside
it.

```sh
cargo run -q --release -p jenny-bench -- compare target/bench/<a>/report.json target/bench/<b>/report.json
```

prints, per scenario in both, req/s, p50 and p99 of each and the change from `a` to `b`,
then the scenarios only one of them has.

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
  scenarios, and a bare `just bench` runs all 80 (about half an hour at the defaults).
