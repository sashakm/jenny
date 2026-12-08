# jenny-core

Domain vocabulary, ports and tasks for the jenny framework.

`jenny-core` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is the innermost ring, **domain + ports**: everything else in jenny depends on it, and it imports no web, database or broker crate.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: it is always part of `jenny` (no feature needed), re-exported as `jenny::domain`, `jenny::port`, `jenny::memory`, `jenny::task`, `jenny::streams` and the other core modules, and its everyday names flat (`use jenny::{Context, Store, StoreExt};`).

```toml
[dependencies]
jenny = "0.1"
```

## What it holds

- `Aggregate`, `DomainEvent`, `DomainError`, `Changes`, `Criteria`, `Principal` and `Validate`, the domain's vocabulary
- `Context`, `Store`/`StoreExt` (every save versioned), `Blobs`, `Events`, `Authenticator`, `Authorizer` and `Lease`, the ports
- `EventFeed` and the `streams` module, what every event stream shares (ADR-022)
- `Memory`, `MemoryBlobs`, `MemoryLease` and `MemoryFeed`, in-memory adapters for tests and small services
- `ScheduledTask` and `TaskScheduler`, the clock as a driving adapter
- `metrics` and `trace`, the hooks every adapter records and propagates through
- with `protobuf`, `proto`: `ProtoMessage` and `ProtoContract` (ADR-021)

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-001](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md): hexagonal layering
- [ADR-003](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-003-inbound-ports.md): inbound ports
- [ADR-004](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-004-outbound-ports.md): outbound ports
- [ADR-012](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-012-aggregates-stores-and-use-cases.md): aggregates, stores and use cases

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
