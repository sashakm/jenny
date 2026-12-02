# Reference types for the protobuf tests

`spike_v1_reference.rs` is what prost-build 0.14.6 generates from `spike.v1.proto`,
compiled with protox 0.10 (pure Rust, no `protoc`). It is committed so that no build
needs a protobuf compiler. The tests decode what jenny encodes with these types, and
the other way round.

To regenerate it, in a scratch crate depending on `prost-build = "0.14"` and
`protox = "0.10"`, with this directory's `spike.v1.proto` under `proto/`:

```rust
let fds = protox::compile(["proto/spike.v1.proto"], ["proto"]).unwrap();
prost_build::Config::new().out_dir("out").compile_fds(fds).unwrap();
```
