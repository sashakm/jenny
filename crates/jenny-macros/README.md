# jenny-macros

The derives and attribute macros of the jenny framework.

`jenny-macros` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is outside the rings: **macros wrap or derive**, and never generate ports, adapters or wiring.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: it is always part of `jenny` (no feature needed): use `jenny::Dto`, `jenny::Aggregate`, `jenny::DomainEvent` and `jenny::use_cases`.

```toml
[dependencies]
jenny = "0.1"
```

## What it holds

- `#[derive(Dto)]`: validation, with `openapi` an OpenAPI schema, and with `protobuf` a protobuf message
- `#[derive(Aggregate)]` and `#[derive(DomainEvent)]`
- `#[derive(QueryFormat)]`
- `#[use_cases]`: a span and a measurement for every use case

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-001](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md): hexagonal layering
- [ADR-012](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-012-aggregates-stores-and-use-cases.md): aggregates, stores and use cases
- [ADR-021](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md): protobuf contracts

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
