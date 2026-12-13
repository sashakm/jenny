+++
title = "Storage backends"
description = "Memory, Postgres documents and tables, NATS key-value, object storage and Apache AGE graphs, behind ports the domain owns."
weight = 60
+++

Which store a use case gets is one line in `main`, so a service starts in memory and
moves to a database without touching its domain. Every store keeps the same contract:
versioned compare-and-swap saves and listings over an allowlist.

| Backend | Feature | What it is for |
|---|---|---|
| `Memory` | always | tests, prototypes, and the contract every other store matches |
| `PgDocuments` | `persistence` | one `jsonb` row per aggregate; the outbox commits events with it |
| `PgTable` | `persistence` | a table of your own, a column per field, for data others query relationally |
| `NatsKv` | `messaging` | a JetStream key-value bucket, for services that already run NATS |
| `ObjectBlobs` | `objects` | files through the `Blobs` port: S3 and compatibles, local files, memory |
| Apache AGE | `graph` | a graph in the same Postgres, behind a port of the domain's own |

```rust
let notes: Arc<dyn Store<Note>> = match server.postgres()? {
    Some(postgres) => Arc::new(postgres.documents::<Note>().queryable(QUERYABLE)),
    None => Arc::new(Memory::<Note>::new().queryable(QUERYABLE)),
};
```

The runtime does the rest before it serves: it runs migrations, creates the Postgres
tables (under an advisory lock, so replicas can start together), the graphs with the
labels they declare, and the NATS buckets, and adds each backend to readiness. Blobs
support conditional writes and signed URLs; graph queries are static Cypher with bound
values and allowlisted labels.

## Go deeper

- API docs: [`Memory`](https://docs.rs/jenny/latest/jenny/memory/struct.Memory.html),
  [`jenny-persistence`](https://docs.rs/jenny-persistence/latest/jenny_persistence/),
  [`NatsKv`](https://docs.rs/jenny-messaging/latest/jenny_messaging/kv/struct.NatsKv.html),
  [`Blobs`](https://docs.rs/jenny/latest/jenny/port/trait.Blobs.html),
  [`jenny-objects`](https://docs.rs/jenny-objects/latest/jenny_objects/),
  [`Graph`](https://docs.rs/jenny-persistence/latest/jenny_persistence/graph/struct.Graph.html)
- Decisions: [ADR-013 storage backends](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-013-storage-backends.md),
  [ADR-015 the Postgres document store](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-015-postgres-document-store.md),
  [ADR-017 the NATS key-value store](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-017-nats-key-value-store.md),
  [ADR-018 object storage](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-018-object-storage.md),
  [ADR-019 graphs with Apache AGE](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-019-graphs-with-apache-age.md),
  [ADR-031 authenticating to NATS](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-031-authenticating-to-nats.md)
- Examples: [`postgres`](https://github.com/sashakm/jenny/tree/main/examples/postgres),
  [`feature-flags`](https://github.com/sashakm/jenny/tree/main/examples/feature-flags) (NATS),
  [`file-drop`](https://github.com/sashakm/jenny/tree/main/examples/file-drop) (S3),
  [`follows`](https://github.com/sashakm/jenny/tree/main/examples/follows) (AGE)
