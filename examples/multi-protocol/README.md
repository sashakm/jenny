# The `multi-protocol` example

A bookmarks service whose one set of use cases answers three protocols at once, on one
port (ADR-021):

- HTTP with JSON;
- HTTP with binary protobuf (`application/protobuf`);
- gRPC, as the `bookmarks.v1.Bookmarks` service.

A bookmark written in any of them reads back the same in the other two, and
`example_test.rs` checks that it does.

```text
domain/                     a bookmark: URL and title as value objects, tags, a creation time
application/bookmarks.rs    the use cases: create, fetch, list, update, delete
adapter/inbound/
  contract.rs               the wire types both protocols speak, and their conversions
  rest.rs                   HTTP in, JSON or protobuf
  grpc.rs                   gRPC in, the same use cases
proto/bookmarks.v1.proto    the contract, rendered from contract.rs and grpc.rs
policies/bookmarks.cedar    who may do what, over either protocol
main.rs                     the composition root
```

## Which file to read

- **For every protocol**, `application/bookmarks.rs`. It names no HTTP, protobuf or gRPC
  type: both adapters convert into `BookmarkContents` and call the same methods.
- **For HTTP**, `adapter/inbound/rest.rs`. `Body` reads a request by its `Content-Type`
  and writes the response that the `Accept` header prefers, so the handlers serve JSON
  and protobuf without knowing which.
- **For gRPC**, `adapter/inbound/grpc.rs`. Methods are plain functions declared with
  `GrpcRoutes`, with no generated code. gRPC has no path, no `If-Match` and no query
  string, so a bookmark's id, the version it was read at (`expected_version`) and the
  listing syntax (`filter`, `sort`) are fields.
- **For what goes over the wire**, `adapter/inbound/contract.rs`.

## The DTO is the contract

The wire types are Rust structs with `#[derive(Dto)]`, and every field carries
`#[dto(tag = n)]`, its protobuf field number. JSON comes from serde. Protobuf comes from
the derive, with no `protoc` and no build script. `proto/bookmarks.v1.proto` is rendered
from those types and the gRPC service. It is committed for clients and reviewers, and it
is never edited by hand.

`the_committed_bookmarks_contract_is_current` in `example_test.rs` renders the contract
again and compares it with the committed file:

- a breaking change fails the test and names the change, for example a field that
  changed its number or type, or a field removed without being reserved;
- after a deliberate, compatible change, the test writes the new file:

```sh
UPDATE_PROTO=1 cargo test -p jenny --example multi-protocol \
  --features server,protobuf,grpc,security the_committed
```

`BookmarkResponse` shows how a field is retired. Its field 5 was once a `description`,
and `#[dto(reserved(5, "description"))]` keeps both the number and the name out of use.
That way an old client never reads a new field as the old one. Both must be reserved,
because JSON reads by name.

## When proto-first fits better

This example is Rust-first: the Rust types are the contract. Two cases do not fit that
(ADR-021, *Where proto-first still applies*):

- **Calling someone else's gRPC API.** Their `.proto` is the contract. Generate a client
  from it with `prost-build` and `tonic-build`, in an outbound adapter.
- **Implementing a contract someone else owns.** Serve it with tonic's generated server,
  inside an adapter of its own that still calls the use cases.

## Who may do what

Both protocols use the same authentication (signed API keys) and the same Cedar
policies. To Cedar:

- a REST call is an HTTP method on a route template, such as `Action::"DELETE"` on
  `Route::"/api/bookmarks/{id}"`;
- a gRPC call is a method's path on the service, `Action::"/bookmarks.v1.Bookmarks/Delete"`
  on `GrpcService::"bookmarks.v1.Bookmarks"`.

`main.rs` mounts both under the adapter `bookmarks` and the resource `bookmarks`. So
both resources are in `Resource::"urn:bookmarks:bookmarks"`, and
`policies/bookmarks.cedar` covers both protocols with two policies. Anyone with a key
reads and writes, and only `Role::"admin"` deletes.

## Run it

Bookmarks are in memory, so there is nothing to start first. From the repository's
root:

```sh
F=server,protobuf,grpc,security
cargo run --example multi-protocol --features $F -- \
  --config-path examples/multi-protocol/config.yaml
```

Mint two keys offline with the example's signing key, one for a member and one for an
admin:

```sh
MEMBER=$(cargo run -q --example multi-protocol --features $F -- \
  --config-path examples/multi-protocol/config.yaml keys mint --owner ada --expires 1h \
  --attr 'roles=["member"]')
ADMIN=$(cargo run -q --example multi-protocol --features $F -- \
  --config-path examples/multi-protocol/config.yaml keys mint --owner grace --expires 1h \
  --attr 'roles=["admin"]')
```

**HTTP with JSON.** Create a bookmark, then read it. The response's `ETag` is its version:

```sh
ID=$(curl -s localhost:8000/api/bookmarks -H "authorization: ApiKey $MEMBER" \
  -H 'content-type: application/json' \
  -d '{"url": "https://www.rust-lang.org", "title": "Rust", "tags": ["lang"]}' | jq -r .id)
curl -i localhost:8000/api/bookmarks/$ID -H "authorization: ApiKey $MEMBER"
curl -s 'localhost:8000/api/bookmarks?filter=title:contains:rust&sort=-created' \
  -H "authorization: ApiKey $MEMBER"
curl -X PUT localhost:8000/api/bookmarks/$ID -H "authorization: ApiKey $MEMBER" \
  -H 'if-match: "1"' -H 'content-type: application/json' \
  -d '{"url": "https://www.rust-lang.org", "title": "Rust home"}'
```

**HTTP with protobuf.** The same routes. `protoc` encodes and decodes with the committed
`.proto`, as a client in any language would:

```sh
P="-I examples/multi-protocol/proto bookmarks.v1.proto"
echo 'url: "https://grpc.io" title: "gRPC"' | protoc $P --encode=bookmarks.v1.BookmarkRequest |
  curl -s --data-binary @- localhost:8000/api/bookmarks -H "authorization: ApiKey $MEMBER" \
    -H 'content-type: application/protobuf' -H 'accept: application/protobuf' |
  protoc $P --decode=bookmarks.v1.BookmarkResponse
```

**gRPC**, on the same port. Reflection is on in `config.yaml`, so `grpcurl` needs no
`.proto`. Without reflection, pass it the file with `-import-path
examples/multi-protocol/proto -proto bookmarks.v1.proto`.

```sh
grpcurl -plaintext localhost:8000 list
# Reflection lists the health service but cannot describe it yet: pass grpc's own
# health.proto (github.com/grpc/grpc-proto, grpc/health/v1/health.proto).
grpcurl -plaintext -import-path <grpc-proto checkout> -proto grpc/health/v1/health.proto \
  localhost:8000 grpc.health.v1.Health/Check
grpcurl -plaintext -H "authorization: ApiKey $MEMBER" -d "{\"id\": \"$ID\"}" \
  localhost:8000 bookmarks.v1.Bookmarks/Get
grpcurl -plaintext -H "authorization: ApiKey $MEMBER" \
  -d '{"filter": ["title:contains:rust"], "sort": ["-created"]}' \
  localhost:8000 bookmarks.v1.Bookmarks/List
grpcurl -plaintext -H "authorization: ApiKey $MEMBER" \
  -d "{\"id\": \"$ID\", \"bookmark\": {\"url\": \"https://www.rust-lang.org\", \"title\": \"Rust\"}, \"expected_version\": 2}" \
  localhost:8000 bookmarks.v1.Bookmarks/Update
# PERMISSION_DENIED for a member; the same call with $ADMIN deletes it
grpcurl -plaintext -H "authorization: ApiKey $MEMBER" -d "{\"id\": \"$ID\"}" \
  localhost:8000 bookmarks.v1.Bookmarks/Delete
```

A client in another language generates its stubs from the same file, for example with
`buf generate` (a `buf.gen.yaml` naming its language's plugins) or
`protoc --go_out=. --go-grpc_out=.`.

To give gRPC a port of its own, uncomment `server.grpc.address` in `config.yaml`. The
API port then answers gRPC calls `UNIMPLEMENTED`.

## Test it

```sh
cargo test -p jenny --example multi-protocol --features server,protobuf,grpc,security
```

There is no backend to start. `example_test.rs` boots `build()`, the composition root
`main` serves, on a free port. It then checks the following:

- a bookmark created over gRPC reads the same over HTTP as JSON and as protobuf, and its
  version is the `ETag`;
- a bookmark created with a protobuf body is found by a gRPC `List` with a filter;
- an unsupported `Content-Type` is 415, and an `Accept` that matches neither encoding is
  406;
- each `DomainError` maps to each protocol's answer: an unknown id is `NOT_FOUND` and
  404, and an invalid URL is `INVALID_ARGUMENT` and 400;
- a stale write is `FAILED_PRECONDITION` and 412;
- a member's delete is `PERMISSION_DENIED` and 403, and an admin's goes through over
  both protocols;
- the health check is `SERVING`, reflection lists `bookmarks.v1.Bookmarks`, and a call
  without a key is refused over both protocols;
- the committed `.proto` is current.
