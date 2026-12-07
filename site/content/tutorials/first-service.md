+++
title = "Your first service"
description = "About fifteen minutes: generate a service, find your way around it, run it, call it, then change a rule and add a field."
weight = 10
+++

You will generate a jenny service with `cargo jenny new`, read the four places its code
lives, run it and call it with `curl`, then change one of its rules and add a field, and
let its tests tell you when you are done. You need Rust (stable) and
[`just`](https://github.com/casey/just), which runs the project's recipes (each step also
shows the cargo command it runs). The generated service keeps its data in memory, so
there is nothing else to start.

## 1. Install `cargo-jenny`

```sh
cargo install cargo-jenny
```

> [!NOTE]
> Until jenny's first release is on crates.io, build the CLI from a checkout, and point
> the project at that checkout with `--jenny-path`:
>
> ```sh
> git clone https://github.com/sashakm/jenny
> cargo install --path jenny/crates/cargo-jenny
> # and in step 2: cargo jenny new basic --jenny-path "$PWD/jenny"
> ```

## 2. Generate a service

```sh
cargo jenny new basic
cd basic
```

This tutorial calls the service `basic` because that is what
[`examples/basic`](https://github.com/sashakm/jenny/tree/main/examples/basic) in jenny's
repository is: a test in `cargo-jenny` generates a project with that name and compares
its `domain/`, `application/`, `adapter/` and `config.yaml` with the example's, byte for
byte. The example's `main.rs` stands in for the generated `src/lib.rs` and `src/main.rs`
(an example is one binary); it holds the same `build`, there private rather than `pub`.
Every snippet below is quoted from that example. Any other name works the same; it
appears in `Cargo.toml`, `config.yaml` and `src/lib.rs`.

`cargo jenny new` prints what it wrote: the service under `src/`, an end-to-end test
under `tests/`, `config.yaml`, a `justfile`, a `compose.yaml` for its development
dependencies, a `Containerfile` and a Helm chart. The flags it takes (`--features
persistence,messaging,…`, `--resource order`, `--idp keycloak`) are for later; the
defaults are one resource, `item`, kept in memory and served over REST.

## 3. Find your way around

```text
src/
  domain/          the rules: the Item aggregate, its value objects, its event, its port
  application/     the use cases: what you can do with an Item
  adapter/         the edges: HTTP in (inbound/rest), event publishing out (outbound)
  lib.rs           the composition root, `build`: the one place that knows every layer
  main.rs          the binary: `build`, then run
```

There is one rule, and jenny is built around it: **dependencies point inward**. The
domain imports no web, database or broker crate; the use cases know the domain and the
ports it declares; adapters know the use cases. Only `lib.rs` sees all of it.

### The domain

An `Item` is a plain struct. It derives serde, which is what lets any store persist it
without mapping code, and `Aggregate`, which makes `id` its identity:

{{ <code path="examples/basic/domain/model/item.rs" from="#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]" /> }}

Its fields are private, so it changes only through its methods, and each keeps its rules.
Archiving twice is not a silent no-op, it is a conflict:

{{ <code path="examples/basic/domain/model/item.rs" from="    pub fn archive(&mut self)" to="    }" /> }}

The name is a *value object*: the only way to get an `ItemName` is through `new`, which
refuses a blank or overlong one. Because it deserialises through that same constructor
(`try_from = "String"`), a stored blank name fails to load rather than becoming an item
the domain would never have built:

{{ <code path="examples/basic/domain/model/item.rs" from='#[serde(try_from = "String", into = "String")]' /> }}

Beside the model sit the event an item raises when it is created
(`domain/event/item.rs`) and the port it is stored through (`domain/port/item_store.rs`),
which is jenny's `Store<Item>`: load, save with a version check, remove, list.

### The use cases

`Items` holds its ports and nothing else. Creating one adds it to the store and raises
its event *with* the write, so a store that keeps an outbox commits both in one
transaction (in memory, the event is published right after):

{{ <code path="examples/basic/application/item.rs" from="    pub async fn create" to="    }" /> }}

`#[use_cases]` on the `impl` gives each method a span, `items.create`, and a duration
metric labelled with its outcome. It wraps the bodies and generates nothing else.

### The adapter

HTTP lives in `adapter/inbound/rest/item.rs` and nowhere else. A request is a DTO of its
own, never a domain type. `#[derive(Dto)]` turns its attributes into validation:

{{ <code path="examples/basic/adapter/inbound/rest/item.rs" from="#[derive(Debug, Default, Deserialize, Dto)]" /> }}

and converting it into the use case's command is where untrusted strings become domain
types. It fails with a `DomainError`, which the REST layer already maps to a status:

{{ <code path="examples/basic/adapter/inbound/rest/item.rs" from="impl TryFrom<ItemRequest> for CreateItem" /> }}

The routes are one value, with the use cases as their state:

{{ <code path="examples/basic/adapter/inbound/rest/item.rs" from="pub fn routes" /> }}

### The composition root

`build` in `src/lib.rs` (the example's `main.rs`) wires it: driven adapters first, then the use cases over them,
then the driving adapter over those. Read it top to bottom and you have the whole
dependency graph; there is no container, and what is not wired here does not exist:

{{ <code path="examples/basic/main.rs" from="    // --- driven adapters" to="    server.register(rest)" /> }}

The store is built with an allowlist, which is everything a listing may sort and filter
on. A query that names anything else is refused before it reaches the data:

{{ <code path="examples/basic/main.rs" from="const ITEM_QUERYABLE" to='    [("name", ValueKind::Text), ("archived", ValueKind::Bool)];' /> }}

## 4. Run it

```sh
just run          # cargo run -- --config-path config.yaml
```

It listens on `[::]:8000`, as `config.yaml` says. The service's own section of that
file is yours, untouched by the runtime; `build` reads it and logs the greeting:

{{ <code path="examples/basic/config.yaml" from="applications:" to='    greeting: "hello from config.yaml"' /> }}

Any key can be overridden by an environment variable (`JENNY__SERVER__ADDRESS=[::]:9000`)
or a flag (`--address`).

## 5. Call it

In another terminal, create an item. The answer is its id:

```sh
curl -i -X POST localhost:8000/api/items \
  -H 'content-type: application/json' -d '{"name": "first"}'
```

```text
HTTP/1.1 201 Created

{"id":"702f0355-151d-4713-af58-65852e3fd940"}
```

Read it back (`200`, with `"name":"first"`). Its `etag` header is its version, which
`PUT` and `PATCH` take as `If-Match`:

```sh
curl -i localhost:8000/api/items/702f0355-151d-4713-af58-65852e3fd940
```

List, sorted and filtered through the allowlist, and see what happens outside it, a
`400`:

```sh
curl 'localhost:8000/api/items?sort=name'
curl 'localhost:8000/api/items?filter=name:begins:f'
curl 'localhost:8000/api/items?sort=secret'
```

The domain's rules come back as statuses, with RFC 9457 problem documents as bodies. A
blank name is `400`, with the problem type `urn:jenny:problem:invalid`; archiving twice
is the aggregate's conflict, `409`:

```sh
curl -X POST localhost:8000/api/items/702f0355-151d-4713-af58-65852e3fd940/archive   # 204
curl -X POST localhost:8000/api/items/702f0355-151d-4713-af58-65852e3fd940/archive   # 409
```

The framework's own endpoints sit under `/j`, away from your API:
`curl localhost:8000/j/health/live` answers `{"status":"up"}`, and `/j/health/ready`
and `/j/health/status` say more. The service's log shows each use case's span and,
from the outbound adapter, every `item.created` it raised.

## 6. Change a rule

Names may now be at most 60 characters. The rule lives in one type, so that is where it
changes: in `src/domain/model/item.rs`, set `ItemName::MAX_LEN` to `60`.

The DTO states the same bound for clients and for the OpenAPI schema, so in
`src/adapter/inbound/rest/item.rs` change `max_len = 120` on `ItemRequest`'s `name` to
`max_len = 60`. Had you left it, a 61-character name would still be refused, by the
domain's constructor instead of the DTO's check: the domain is the line that holds.

The domain's tests check the bound through `MAX_LEN` itself
(`a_name_is_trimmed_and_bounded`), so they follow the change.

## 7. Add a field

Give items a free-text `description`, optional for clients:

1. **The aggregate** (`src/domain/model/item.rs`): add `description: String` to `Item`,
   with `#[serde(default)]` so an item stored before the change still loads; give
   `Item::create` a `description: String` parameter and set the field from it; add a
   `pub fn description(&self) -> &str` accessor beside `name`.
2. **The use case** (`src/application/item.rs`): add `pub description: String` to
   `CreateItem`, and pass `cmd.description` to `Item::create`.
3. **The adapter** (`src/adapter/inbound/rest/item.rs`): add
   `#[dto(tag = 2, max_len = 2000)]` and `#[serde(default)] description: String` to
   `ItemRequest`, and `#[dto(tag = 4)] description: String` to `ItemResponse`, set from
   `entity.description().to_string()` in its `From<&Item>`. Set
   `description: dto.description` in the `TryFrom` for `CreateItem`.
4. **Renaming sets it too**, or a `PUT` (and a `PATCH` of `/description`) would answer
   `204` and change nothing. Give `Item::rename` a `description: String` parameter and
   set the field; add `pub description: String` to `RenameItem` and pass
   `cmd.description` on in the use case; and in the `TryFrom` for `RenameItem`, write
   `let CreateItem { name, description } = dto.try_into()?;` and
   `Ok(RenameItem { name, description })`.

The tags are the fields' numbers in the service's protobuf contract, should you turn
that on: a new field takes a new tag, and a tag is never reused.

## 8. Run the tests

```sh
just test         # cargo test
```

The compiler finds every place step 7 missed: the domain's and the use cases' unit
tests call `Item::create` and `rename` and build `CreateItem`s and `RenameItem`s, and fail
to compile until they pass a description (`String::new()` will do). Then the unit tests run, and `tests/api_test.rs`
boots the real composition root on a free port and drives it over HTTP, the way step 5
did. `just check` adds clippy and `cargo fmt --check` (`just fmt` lays the new lines
out).

Run the service again and send a description: it comes back on a `GET`, and a rename
replaces it. A 61-character name is now a `400`, refused by the DTO before the domain is
asked.

## Next steps

- **Another resource**: `cargo jenny add resource order` writes its aggregate, store port,
  use cases, routes and tests, and prints the lines to add to `build`.
- **Real backends**: generate with `--features persistence,messaging` and run `cargo
  jenny dev`, which starts Postgres, NATS and the service in containers. The use cases
  do not change: the store and the event publisher are wired in `build`.
- **Everything at once**: [A multi-tenant helpdesk](@/tutorials/helpdesk/_index.md)
  walks through a service with tenants, policies, an outbox, a JetStream consumer,
  attachments and signed keys.
- The features: [layering](@/features/layering.md),
  [aggregates, stores and use cases](@/features/aggregates.md),
  [REST](@/features/rest.md), [listings](@/features/listings.md) and
  [tooling](@/features/tooling.md); and the decision behind the rings,
  [ADR-001](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md).
