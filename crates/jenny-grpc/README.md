# jenny-grpc

The gRPC driving adapter of the jenny framework, on tonic, with no generated code.

`jenny-grpc` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is a **driving adapter**: gRPC services over the same DTOs and use cases as REST.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `grpc` feature (it implies `protobuf` and `server`) and use it as `jenny::grpc`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["grpc"] }
```

## What it holds

- `GrpcRoutes` (unary and server-streaming methods) and `GrpcAdapter` (services mounted under a resource, checked against the package's `ProtoContract`)
- `GrpcRouter`, the per-listener router with request ids, metrics, credentials and Cedar on `/<service>/<method>`
- `GrpcError`/`GrpcResult`, a `DomainError` as a gRPC `Status`
- `GrpcHealth` and `GrpcReflection`
- with `streams`, `GrpcRoutes::events` and `GrpcRoutes::live`

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-021](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md): protobuf contracts
- [ADR-022](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-022-streaming-sse-and-websocket.md): streams

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
