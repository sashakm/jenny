# The `basic` example

The smallest complete jenny service, and exactly what `cargo jenny new` generates with
default features: one resource, its value-object rule, a `Memory` store, REST CRUD and a listing.

`domain/`, `application/` and `adapter/` are the generated files, unchanged (a test in
`cargo-jenny` keeps them so); `main.rs` is the generated `lib.rs` and `main.rs` in one.
`examples/kitchen-sink` exercises every backend and most of the framework, and the
examples that follow show one backend each.

```sh
cargo run --example basic --features server -- --config-path examples/basic/config.yaml
```

## Test it

```sh
cargo test -p jenny --example basic --features server
cargo test -p cargo-jenny --test basic_example   # still what `cargo jenny new` generates
```

`example_test.rs` boots the real composition root on port 0 and drives it over HTTP.
