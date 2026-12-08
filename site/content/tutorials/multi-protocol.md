+++
title = "One service, three protocols"
description = "A bookmarks service whose one set of use cases answers HTTP with JSON, HTTP with protobuf and gRPC on one port: the DTO as the contract, a committed .proto, two thin adapters, and a test across them."
weight = 30
+++

Each protocol a service supports usually brings its own handlers, wire types and
copy of the rules. jenny treats protocols as adapters, so this page walks through
[`examples/multi-protocol`](https://github.com/sashakm/jenny/tree/main/examples/multi-protocol),
a bookmarks service that answers three of them from one set of use cases:

- HTTP with JSON;
- HTTP with binary protobuf;
- gRPC, as `bookmarks.v1.Bookmarks`.

All three share one port. A bookmark written in one reads back the same in the other
two, and the example's test checks that.

It builds on [Your first service](@/tutorials/first-service.md): the same rings, a
`Memory` store, and nothing to start but the service.

## One set of use cases

What a protocol delivers ends up in one type, whatever it arrived as. Its fields are
already domain types, so the rules ran on the way in:

{{ <code path="examples/multi-protocol/application/bookmarks.rs" anchor="contents" /> }}

The use cases take it, and they name no HTTP, protobuf or gRPC type. An update takes
the version the caller read, which it may leave out. That one parameter carries both
HTTP's `If-Match` and gRPC's `expected_version`:

{{ <code path="examples/multi-protocol/application/bookmarks.rs" anchor="use_cases" /> }}

## The DTO is the contract

The wire types are plain Rust, in `adapter/inbound/contract.rs`. `#[derive(Dto)]`
makes each one validate, and with the `protobuf` feature it also makes a protobuf
message whose field numbers are the `tag`s. JSON comes from serde, as always:

{{ <code path="examples/multi-protocol/adapter/inbound/contract.rs" anchor="request" /> }}

The response shows how a field is retired. Field 5 was once a `description`, and both
its number and its name stay reserved, so an old client never reads something new as
the old field:

{{ <code path="examples/multi-protocol/adapter/inbound/contract.rs" anchor="response" /> }}

The conversions are the one place where strings become value objects, for both
protocols. An invalid URL fails here, as `400` over HTTP and `INVALID_ARGUMENT` over
gRPC:

{{ <code path="examples/multi-protocol/adapter/inbound/contract.rs" anchor="conversions" /> }}

## The committed `.proto`

`proto/bookmarks.v1.proto` is rendered from those types and the gRPC service, not
written by hand. It is committed for the clients that need it: `grpcurl`, `buf
generate`, a team writing Go. A test renders the contract again and compares it with
the committed file. A breaking change fails it and is named: a field that moved from
3 to 7, a type that changed, a field removed without being reserved. After a
deliberate, compatible change, `UPDATE_PROTO=1` rewrites the file:

{{ <code path="examples/multi-protocol/example_test.rs" anchor="contract_test" /> }}

The Rust types are the source, and the `.proto` is derived from them. That is the
right way round when the service owns its API. When someone else owns the contract
(you call their gRPC API, or implement a `.proto` they publish), go proto-first and
generate code from their file inside an adapter, as
[ADR-021](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md)
describes in *Where proto-first still applies*.

## Two adapters, side by side

The REST routes are a resource named `bookmarks`, the name the gRPC service is mounted
under too (more on that below):

{{ <code path="examples/multi-protocol/adapter/inbound/rest.rs" anchor="routes" /> }}

The REST handlers translate, call a use case and wrap the answer. `Body` reads a JSON
or protobuf request by its `Content-Type` (anything else is `415`), and writes the
encoding that the `Accept` header prefers (a read that accepts neither is `406`). The
handlers never see which one was used. `Versioned` makes the version the `ETag`, and
`IfMatch` reads it back:

{{ <code path="examples/multi-protocol/adapter/inbound/rest.rs" anchor="handlers" /> }}

The gRPC methods have the same shape: a message in, the same use case, a message out.
gRPC has no path, no `If-Match` and no query string, so the id, the version read and the
listing's `filter` and `sort` become fields. The listing fields use REST's syntax and
the same parser:

{{ <code path="examples/multi-protocol/adapter/inbound/grpc.rs" anchor="update_message" /> }}

{{ <code path="examples/multi-protocol/adapter/inbound/grpc.rs" anchor="methods" /> }}

There is no generated code. The service is a list of methods, and its `.proto` comes
from the same declaration:

{{ <code path="examples/multi-protocol/adapter/inbound/grpc.rs" anchor="service" /> }}

## Wiring: one port, one policy

`main.rs` mounts both adapters over the same use cases and gates them with the same
keys and Cedar policies. gRPC shares the API's port, and a request whose `content-type`
is `application/grpc` is routed to it ahead of REST:

{{ <code path="examples/multi-protocol/main.rs" anchor="build" /> }}

The adapter name and the resource name are the same for both, `bookmarks`. To Cedar, a
REST route and a gRPC method are therefore both in
`Resource::"urn:bookmarks:bookmarks"`. A REST delete is `Action::"DELETE"` on
`Route::"/api/bookmarks/{id}"`, and a gRPC delete is
`Action::"/bookmarks.v1.Bookmarks/Delete"` on `GrpcService::"bookmarks.v1.Bookmarks"`.
Two policies cover both protocols:

{{ <code path="examples/multi-protocol/policies/bookmarks.cedar" anchor="policies" /> }}

gRPC's health service is on by default. Reflection hands out the whole contract, so it
is off until the configuration turns it on, as here for `grpcurl`. To give gRPC a port
of its own, uncomment `server.grpc.address`:

{{ <code path="examples/multi-protocol/config.yaml" anchor="server" /> }}

## Try it

```sh
F=server,protobuf,grpc,security
cargo run --example multi-protocol --features $F -- \
  --config-path examples/multi-protocol/config.yaml
KEY=$(cargo run -q --example multi-protocol --features $F -- \
  --config-path examples/multi-protocol/config.yaml keys mint --owner ada --expires 1h \
  --attr 'roles=["member"]')

ID=$(curl -s localhost:8000/api/bookmarks -H "authorization: ApiKey $KEY" \
  -H 'content-type: application/json' \
  -d '{"url": "https://www.rust-lang.org", "title": "Rust"}' | jq -r .id)
grpcurl -plaintext -H "authorization: ApiKey $KEY" -d "{\"id\": \"$ID\"}" \
  localhost:8000 bookmarks.v1.Bookmarks/Get
```

The example's
[README](https://github.com/sashakm/jenny/tree/main/examples/multi-protocol) has the
rest: updates with `If-Match` and with `expected_version`, a protobuf body through
`protoc`, listings over both protocols, and an admin's delete.

## The test across protocols

`example_test.rs` boots `build()`, the composition root that `main` serves, on a free
port. It drives the service with `reqwest` and with tonic's client, using tonic's prost
codec over the example's own DTOs. As on the server, no `.proto` is compiled. The
central check writes over gRPC and reads over HTTP in both encodings:

{{ <code path="examples/multi-protocol/example_test.rs" anchor="across_protocols" /> }}

It also covers the following:

- a protobuf body listed over gRPC with a filter;
- `415` and `406`;
- each `DomainError` in both protocols' terms (`NOT_FOUND` and `404`,
  `INVALID_ARGUMENT` and `400`);
- a stale write refused as `FAILED_PRECONDITION` and `412`;
- a member's delete refused as `PERMISSION_DENIED` and `403`, where an admin's goes
  through;
- health and reflection.

```sh
cargo test -p jenny --example multi-protocol --features server,protobuf,grpc,security
```

## Go deeper

- [Protobuf and gRPC](@/features/grpc.md), [REST](@/features/rest.md),
  [Authorization](@/features/authorization.md)
- Decisions:
  [ADR-021 protobuf contracts](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md),
  [ADR-011 Cedar authorization](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-011-cedar-authorization.md),
  [ADR-010 listing criteria](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-010-listing-criteria.md)
