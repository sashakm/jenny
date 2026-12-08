# jenny-rest

The REST driving adapter of the jenny framework, on axum and tower.

`jenny-rest` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is a **driving adapter**: it turns HTTP requests into calls of a service's use cases.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `rest` feature (or `server`, which implies it) and use it as `jenny::rest`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["rest"] }
```

## What it holds

- `RestAdapter` (plain or JSON Patch mode) and `Routes`, a resource's routes
- `Body` (JSON, and with `protobuf` binary protobuf), `Problem` (RFC 9457 errors), `Query` and `Path` (rejecting as problems), `Listing` and `Versioned`/`IfMatch`
- the authentication, authorization and CORS layers, with Cedar asked about the matched route template
- with `streams`, `Routes::events` and `Routes::changes` (Server-Sent Events); with `websocket`, `Routes::socket`

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-005](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-005-http-adapter.md): the HTTP adapter
- [ADR-014](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-014-json-patch-and-conditional-requests.md): JSON Patch and conditional requests
- [ADR-022](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-022-streaming-sse-and-websocket.md): SSE and WebSocket streams

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
