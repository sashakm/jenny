# jenny-server

The runtime of the jenny framework: configuration, telemetry, listeners and graceful shutdown.

`jenny-server` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is the **composition root**: the one crate that wires the adapters together.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `server` feature (it implies `rest`) and use it as `jenny::server`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["server"] }
```

## What it holds

- `JennyServer`: the service's configuration, telemetry, backends (with the matching features), framework endpoints, TLS, tasks, and graceful shutdown
- `telemetry`: logs, traces and metrics over OTLP or Prometheus
- `tls`: HTTPS and client certificates, reloaded from files
- with `security`, `keys` (the `keys mint` and `keys revoke` subcommands and endpoints), stored profiles and scopes

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-007](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-007-server-runtime.md): the server runtime
- [ADR-008](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-008-observability.md): observability
- [ADR-020](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-020-management-interface.md): the management interface
- [ADR-026](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-026-observability-day-two.md): observability for day 2

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
