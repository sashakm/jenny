# jenny-persistence

Postgres for the jenny framework, on sqlx: stores, the outbox, leases and Apache AGE graphs.

`jenny-persistence` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is a **driven adapter**: it implements the core's `Store` and `Lease` ports.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `persistence` feature (and `graph` for Apache AGE) and use it as `jenny::persistence`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["persistence"] }
```

## What it holds

- `Postgres` (the pool) and `PostgresConfig`
- `PgDocuments` and `PgTable`, versioned stores of aggregates
- the outbox and `OutboxRelay`, so events commit with the write
- `SqlCriteria` with its `Columns` allowlist, `PgLease`, `DatabaseCheck`
- with `graph`, `Graph` and `Cypher` over Apache AGE

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-015](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-015-postgres-document-store.md): the Postgres document store
- [ADR-016](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-016-raising-events-and-the-outbox.md): raising events and the outbox
- [ADR-019](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-019-graphs-with-apache-age.md): graphs with Apache AGE

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
