# jenny-messaging

Events for the jenny framework: an in-process bus, NATS and JetStream, and the stream hub.

`jenny-messaging` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is **both sides**: a driven adapter that publishes events, and a driving one that hands incoming events to use cases.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `messaging` feature and use it as `jenny::messaging`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["messaging"] }
```

## What it holds

- `EventBus`, the in-process bus on topmesys
- `Nats` (one connection, with TLS and credentials), its `NatsKv` key-value store, `NatsLease` and `NatsGateway`
- `MessagingAdapter` and the `inbound` handlers; `consumer::JetStreamConsumer` with dead letters
- `StreamHub`, the `EventFeed` streams follow, on the bus or across replicas on NATS

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-006](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-006-messaging-and-events.md): messaging and events
- [ADR-017](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-017-nats-key-value-store.md): the NATS key-value store
- [ADR-031](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-031-authenticating-to-nats.md): authenticating to NATS
- [ADR-022](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-022-streaming-sse-and-websocket.md): the stream hub

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
