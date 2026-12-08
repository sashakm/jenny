# jenny-objects

Blob storage for the jenny framework, on object_store: S3 and compatibles, local files, memory.

`jenny-objects` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is a **driven adapter**: it implements the core's `Blobs` port.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `objects` feature and use it as `jenny::objects`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["objects"] }
```

## What it holds

- `ObjectBlobs`, the `Blobs` port over S3 and compatibles, files or memory
- `ObjectsConfig`, its configuration
- `ObjectsCheck`, a readiness check

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-018](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-018-object-storage.md): object storage

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
