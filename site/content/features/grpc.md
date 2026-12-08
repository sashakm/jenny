+++
title = "Protobuf and gRPC"
description = "One DTO for JSON, binary protobuf and gRPC, its .proto derived and checked, no generated code."
weight = 35
+++

Most frameworks make you choose: write `.proto` files and generate Rust, or write Rust
and give up protobuf. jenny is Rust-first. With the `protobuf` feature, the same
`#[derive(Dto)]` that validates a REST body is also a protobuf message; a contract test
renders the package's `.proto` and fails on a change that would break a client, against
a committed copy that `cargo jenny proto` rewrites.

`Body<T>` speaks JSON or `application/protobuf` by `Content-Type` and `Accept`, so a
handler does not change. With `grpc`, the same use cases answer gRPC:

```rust
let grpc = GrpcAdapter::new("my-notes")?          // the REST adapter's name
    .contract(notes_contract())                    // ProtoContract::new("notes.v1")…
    .mount("notes", GrpcRoutes::service("notes.v1.Notes")
        .unary("Get", get)                         // async fn(State<Notes>, Context, NoteRef)
        .with_state(notes))?                       // the REST resource: one Cedar Resource
    .authenticate(Authentication::required(authenticator))
    .authorize(Authorization::new(authorizer));
let server = server.register_grpc(grpc)?;
```

gRPC shares the API port (routed by `content-type`) or gets its own. Calls get the same
credentials, Cedar policies, request ids, traces and error mapping as requests, plus
the standard health and reflection services.

## Go deeper

- API docs: [`jenny-grpc`](https://docs.rs/jenny-grpc/latest/jenny_grpc/),
  [`GrpcAdapter`](https://docs.rs/jenny-grpc/latest/jenny_grpc/struct.GrpcAdapter.html),
  [`GrpcRoutes`](https://docs.rs/jenny-grpc/latest/jenny_grpc/struct.GrpcRoutes.html),
  [`jenny::proto`](https://docs.rs/jenny/latest/jenny/proto/index.html),
  [`Body`](https://docs.rs/jenny-rest/latest/jenny_rest/struct.Body.html)
- Decision: [ADR-021 protobuf contracts](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md)
- Tutorial: [One service, three protocols](@/tutorials/multi-protocol.md)
- Examples: [`multi-protocol`](https://github.com/sashakm/jenny/tree/main/examples/multi-protocol),
  one set of use cases as JSON, protobuf and gRPC with a test across them;
  [`kitchen-sink`](https://github.com/sashakm/jenny/tree/main/examples/kitchen-sink)
  (`adapter/inbound/grpc.rs`); `cargo jenny new --features grpc` generates the same
