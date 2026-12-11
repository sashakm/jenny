# jenny-bench

Load benchmarks of the `kitchen-sink` example (`examples/kitchen-sink`), the composition
root that exercises every backend, driven over the wire. Not published, and not a CI
gate: shared runners are too noisy for numbers to mean anything there. Run it on demand
to compare two commits on one machine.

The harness is a binary of its own and depends on no jenny crate. It builds the example
in release mode once per feature set, then runs each scenario against a fresh child
process of it, on a free loopback port, with fresh backend state. Client and server
never share a runtime.

## Run

```sh
just bench                                   # every scenario, 20s each after a 5s warm-up
just bench postgres-open nats                # scenarios whose name contains either filter
just bench --duration 5s --warmup 1s --seed-size 100 -get
```

`just bench` starts the backends the selected scenarios need, once (Postgres 18, and
NATS with JetStream, in docker on `127.0.0.1`), stops them on exit, and runs
`jenny-bench run` with the same arguments. Memory-only scenarios need no docker. Without
`just`, set `JENNY_BENCH_POSTGRES_URL` and `JENNY_BENCH_NATS_URL` yourself and run
`cargo run --release -p jenny-bench -- run …`.

| Option | Default | |
|---|---|---|
| `--concurrency` | 32 | clients, each on an HTTP/1.1 keep-alive connection of its own |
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
p50/p90/p99/p99.9/max in µs, and errors by status. The report is stamped with the
commit (and whether the tree was dirty), the CPU count, `rustc -V`, the OS, the backend
images and the parameters. Each service's own output is in `logs/<scenario>.log` beside
it.

```sh
cargo run -q --release -p jenny-bench -- compare target/bench/<a>/report.json target/bench/<b>/report.json
```

prints, per scenario in both, req/s, p50 and p99 of each and the change from `a` to `b`,
then the scenarios only one of them has.

## Scenarios

`<store>-<open|secured>-<workload>`, every combination:

| Store | Features | |
|---|---|---|
| `memory` | `server` | the notes in the process |
| `postgres` | `server,persistence` | one `jsonb` row per note, in a database created for the scenario |
| `postgres-outbox` | `server,persistence,messaging` | the same, with `JENNY__PERSISTENCE__POSTGRES__OUTBOX=true`: each write commits its event, and the relay forwards it to the in-process bus |
| `nats` | `server,messaging` | a NATS key-value bucket, in a namespace (`JENNY__MESSAGING__NAMESPACE`) of the scenario's own |

`open` runs `config/open.yaml`. `secured` adds the `security` feature and runs
`config/secured.yaml`: signed API keys (the throwaway `docs/data/test-keys/ed25519.pem`),
the example's Cedar policies (`examples/kitchen-sink/policies/`) and stored scopes
beside the notes. The harness mints a `Writer` key restricted to the `notes` scope and
an `Admin` key with the built binary's own `keys mint`, makes the writer a member of a
stored scope `notes`, and every request carries `authorization: ApiKey …`, so
authentication, the credential's scope check, the membership lookup and Cedar are all
in the measurement.

| Workload | Each request |
|---|---|
| `create` | `POST /api/notes` |
| `get` | `GET /api/notes/{id}`, a random seeded note |
| `list` | `GET /api/notes`, the default page (50 notes) |
| `update` | `PATCH /api/notes/{id}` (JSON Patch) with `if-match` on the note's current ETag; each client updates notes of its own, so 412s are not the measurement |
| `mixed` | 80% `get`, 10% `list`, 10% `create` |

Every workload runs on the seeded notes, and `create` and `mixed` add to them as they
go. A request that starts in the measured window counts; a non-2xx answer or a
transport error (including no answer within 30s) is an error, counted by status and
never stopping the run. `requests` counts them all, req/s only the successful ones.
Latencies cover every answered request, errors included; a transport error has none.

## Caveats

- One host: the clients, the service and docker share its CPUs, and the backends are
  reached over loopback. Numbers compare commits on one machine, never machines.
- The service runs with the example's defaults (Postgres pool of 10, logs at `warn`).
- Short runs (`--duration 2s`) check that everything works, not how fast it is.
