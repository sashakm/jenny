# ADR-021: Protobuf Contracts, over gRPC, Binary HTTP and JSON

**Status:** Accepted — partly built: the derive and contract (#16) and REST negotiation (`Body<T>`, #17); gRPC (`jenny-grpc`, `cargo jenny proto`, #18) is not yet
**Date:** 2026-11-20 (accepted 2026-12-02; derive and contract built 2026-12-02; `Body<T>` built 2026-12-02)

## Context

REST with JSON is the only driving adapter, and its DTOs are Rust types: serde gives
their JSON, and `#[derive(Dto)]` their validation and, with the `openapi` feature of
`jenny-macros`, their OpenAPI schema (ADR-005). The core was built for more than one
adapter. `Criteria` is adapter-neutral (ADR-010), and `Context` carries the request id
without knowing about HTTP (ADR-003). `DomainError::Stale` was given a gRPC meaning,
`FAILED_PRECONDITION`, when it was introduced (ADR-014).

The goal is to use protobuf's strict contract to define the DTOs, and let each driving
adapter speak whichever protocol it wants:

- gRPC;
- HTTP with binary protobuf bodies;
- HTTP with JSON that follows the protobuf schema.

jenny is Rust-first, and a service's implementation interface should be the same
whichever of these it enables.

## Decision

### `#[derive(Dto)]` stays, and the features decide what it emits

The derive already changes with a feature: under `openapi` it emits `utoipa` impls,
decided when `jenny-macros` compiles (ADR-005). `protobuf` is one more such feature.

| `jenny-macros` features | `#[derive(Dto)]` emits |
|---|---|
| none | validation |
| `openapi` | validation, the OpenAPI schema |
| `protobuf` | validation, `prost::Message`, a message descriptor |
| both | all of it |

The DTO is the Rust type, and the `.proto` is derived from it. A service's handlers and
use cases do not change when it turns `protobuf` on.

Writing the `.proto` first and generating Rust from it was considered: the usual way,
and the one a multi-language organisation that owns its contracts in `.proto` files
wants. It puts a code generator and `protoc` into every build, and makes the DTOs
generated code instead of the service's own types. A Rust-first framework can do better:
the types exist already, so only the contract has to be derived.

### No protobuf compiler in the build

A `build.rs` runs before the crate it builds is compiled, so it cannot collect what that
crate's derives emit. Nothing needs it to. The derive implements `prost::Message`
directly, through prost's public `::prost::encoding` module, so the Rust side never
needs generated code, and the encoding needs no `protoc`. That ties jenny to a module
prost documents as meant for generated code, which is the price of keeping the DTO the
service's own type (Decisions, 1). Expanding to prost's own derive was the alternative,
and a shadow struct (a generated twin of the DTO with conversions both ways) was
rejected: it doubles every type and puts a copy on every call.

The `.proto` file is an export, assembled from the message descriptors the derives emit
and the service descriptors the builders below register, as the OpenAPI document is
assembled from `utoipa` schemas today. Registration is explicit, as the OpenAPI
document's `components(schemas(…))` are: the service lists its messages and services on
a `ProtoContract`, which names the package (`ProtoContract::new("notes.v1")`). A test,
or `cargo jenny proto`, writes it, and the same descriptors answer gRPC reflection.

### The contract is still a contract

Field numbers are protobuf's compatibility promise, and a derive must not hide them:

- Under `protobuf`, every field needs `#[dto(tag = n)]`, and a missing tag is a compile
  error. Numbering by declaration order would make reordering two fields a silent
  break.
- A removed field's number is kept with `#[dto(reserved(4))]`, so it is never reused.
- The exported `.proto` is committed. A test compares it with what the derives produce,
  and fails on a breaking change (a changed number or type, a reused tag), the way
  `buf breaking` does. A deliberate break updates the committed file in the same commit.

The committed `.proto` is what other languages generate their clients from. It is
derived, but it is reviewed and guarded like a hand-written one.

### JSON is serde's, made to match the schema

The JSON path stays serde. `Body<T>` (below) takes over ADR-014's JSON Patch machinery
from `jenny_rest::Json`: `serde_ignored`, and the `PUT` body as the allowlist. To make
that JSON the schema's JSON:

- The derive writes serde's field names into the `.proto` as `json_name`, so a proto3
  JSON parser in another language reads exactly what serde writes.
- Rust types map onto protobuf types the canonical way: `Option<T>` is proto3
  `optional`, `Vec<T>` `repeated`, maps `map`, a nested `Dto` a message, `Uuid` a
  string, `DateTime<Utc>` a `google.protobuf.Timestamp`. Unit enums become protobuf
  enums with a `…_UNSPECIFIED = 0` first value, which decodes as an error. Enums with
  data become `oneof`s.
- Free-form JSON maps onto protobuf's well-known types: `serde_json::Value` is a
  `google.protobuf.Value`, and `serde_json::Map<String, Value>` (the stored-profile
  attribute maps of ADR-024) a `google.protobuf.Struct`. Their proto3 JSON is plain JSON, so serde's output
  still matches the schema. Numbers become doubles, as `Struct` defines.
- A serde attribute the schema cannot express (`flatten`, untagged enums) is a compile
  error under `protobuf`, not ignored as it is without. A mismatch here would break the
  contract silently.

The derive's validation constraints (`min_len`, `max`) could also be written into the
`.proto` as protovalidate annotations, so clients in other languages check the same
rules. That is optional and later.

### One extractor, every encoding

`jenny-rest` gets a body extractor and responder, `jenny_rest::Body<T>`, that replaces
`jenny_rest::Json<T>` and negotiates by `Content-Type` and `Accept`: JSON always, and
`application/protobuf` when the feature is on. Any other body
is 415, and an `Accept` that matches neither is 406. A handler written against it today
serves protobuf tomorrow without a change. `Dto` then applies to response types too,
not only inbound ones, since a response must encode as well. Validation is not run on the
way out. Protobuf has no top-level arrays or scalars, so list and create responses are
messages (wrapper DTOs), and the gRPC methods reuse them.

### gRPC services through a builder

`jenny-grpc` is a crate in the driving-adapter ring, on `tonic`. It uses tonic's server
side with a prost codec and no generated code. Services are declared with a builder, as
REST resources are with `Routes`:

```rust,ignore
GrpcRoutes::service("notes.v1.Notes")
    .unary("Get", get_note)
    .unary("Update", update_note)
    .server_streaming("Watch", watch_note)
```

A macro over a trait was considered and rejected: generating an adapter is what ADR-001
keeps macros from doing. The builder registers each method's descriptor, so the exported
`.proto` contains the services as well as the messages.

| Concern | gRPC |
|---|---|
| request id | `x-request-id` metadata, minted when absent |
| authentication | `authorization` metadata, or a client certificate, lifted by the same protocol-neutral code as REST's (Decisions, 8), through the same `Authenticator` port |
| authorization | the Cedar gate asks about action `Action::"/notes.v1.Notes/Get"` (the full method path) on resource `GrpcService::"notes.v1.Notes"` in `Resource::"urn:shop:notes"` in `Adapter::"urn:shop"`, as ADR-011 does for routes (Decisions, 9) |
| failures | `DomainError` → `tonic::Status`, decided once as `Problem` is for HTTP, by the table in `jenny_core::domain::error`: `NotFound` → `NOT_FOUND`, `Invalid` → `INVALID_ARGUMENT`, `Unauthenticated` → `UNAUTHENTICATED`, `Forbidden` → `PERMISSION_DENIED`, `Conflict` → `ABORTED`, `Stale` → `FAILED_PRECONDITION`, `Internal` → `INTERNAL` with the detail logged, never sent; `AuthenticationError::Unavailable` → `UNAVAILABLE` |
| health | `grpc.health.v1` answered from the same `HealthCheck`s, the `grpc_health` endpoint group of ADR-020 |
| reflection | from the registered descriptors, the `grpc_reflection` endpoint group of ADR-020, off by default |
| observability | ADR-026's rows: a call duration histogram, the authentication refusal counters, trace context from `traceparent`/`tracestate` metadata (Decisions, 12) |

An expected version travels as a field (`expected_version`), not as metadata. gRPC has
no conditional-request semantics of its own, and a field shows up in the contract.
Listings take REST's filter syntax (ADR-010) in a string field, parsed by the same code
into the same `Criteria`.

REST and gRPC share the API listener by default, routed by
`content-type: application/grpc*` (`application/grpc`, `application/grpc+proto`). That
takes HTTP/2: h2c on a plain listener, which `jenny-server` already accepts beside
HTTP/1.1 since it builds axum with `http2`, or ALPN `h2` on a `server.tls` listener, which
offers `h2` and `http/1.1` (ADR-023). `server.grpc.address` gives gRPC a listener of its
own, for load balancers and ingresses that need one, with its own `server.grpc.tls`, as
`server.management.tls` works for the management listener.

### Where proto-first still applies

- **Calling someone else's gRPC API** is an outbound adapter, generated from their
  `.proto` with `prost-build` and `tonic-build`, as anywhere else.
- **Implementing a contract someone else owns** in a `.proto` does not fit Rust-first.
  Such a service uses tonic's generated server directly, inside an adapter of its own,
  and still calls its use cases.

## Decisions

The questions this ADR left open, and what the series (#16 to #18) builds, as answered on
acceptance:

1. **Encoding.** The derive implements `prost::Message` directly, through
   `::prost::encoding`. #16 opens with a spike that confirms this. If the spike fails,
   #16 stops and this decision is reopened. A shadow struct is rejected.
2. **Package.** One package per service, set in code (`ProtoContract::new("notes.v1")`),
   never in configuration. The committed `.proto` must not depend on deployment
   configuration, or the contract check would compare against a file that changes per
   environment. One package per resource was rejected as more versions to keep in step
   for no gain a service can use.
3. **Registration.** Explicit, the way OpenAPI schemas are registered. No `inventory`
   and no linker tricks: they are platform-dependent, and an explicit list is what the
   OpenAPI document already asks of a service.
4. **Event payloads** (ADR-006) stay JSON for now. Protobuf payloads from the same
   derive come later (*Not built yet*).
5. **Free-form JSON.** `serde_json::Value` maps to `google.protobuf.Value`, and
   `serde_json::Map<String, Value>` to `google.protobuf.Struct`. Their proto3 JSON is
   plain JSON, so serde's output still matches the schema. Numbers become doubles, as
   `Struct` defines.
6. **One body type.** `jenny_rest::Body<T>` replaces `jenny_rest::Json<T>`. Protobuf has
   no top-level arrays or scalars, so list and create responses are messages (wrapper
   DTOs), which the gRPC methods reuse.
7. **Transport.** gRPC is h2c on a plain listener, and HTTP/2 through ALPN `h2` on a
   `server.tls` listener (ADR-023). REST and gRPC share the API listener, routed by
   `content-type: application/grpc*`. `server.grpc.address` gives gRPC a listener of its
   own, with its own `server.grpc.tls`, as `server.management.tls` works.
8. **Credentials.** The lifting of credentials from a request (today
   `jenny_rest::security::credentials_from_request`) moves to `jenny-core` as
   protocol-neutral code with no `http` types (ADR-001): the `Authorization` schemes,
   forwarded client certificates from `trusted_proxies`, the connection's certificate,
   their precedence, and the refusal reasons ADR-026 counts (`missing`, `malformed`,
   `untrusted_proxy`). It takes the header values as strings, the peer address and the
   connection's `ClientCertificate`, so the forwarded-header parsing (and its small
   dependencies: `base64`, `ipnet`, `percent-encoding`) moves into `jenny-core` with it.
   REST and gRPC both call it, so the two cannot drift apart. A gRPC listener of its own
   (`server.grpc.address`) applies the same `server.forwarded_client_cert` settings as
   the API listener, since an ingress forwards a certificate the same way whatever the
   protocol. Copying it into `jenny-grpc` was rejected for exactly that drift; `jenny-grpc`
   depending on `jenny-rest` is ruled out by ADR-002.
9. **Authorization.** A gRPC call asks Cedar about action `Action::"/notes.v1.Notes/Get"`
   (the full method path) on resource `GrpcService::"notes.v1.Notes"`, within the
   `Resource` and `Adapter` URNs, as ADR-011 does for routes: the schema gains
   `entity GrpcService in [Resource]` beside `Route`. `Service` was rejected as the type,
   because ADR-023 already uses `Service::"<service_name>"`, with no parents, for the
   whole service in `mint-key` and `revoke-key`; sharing it would widen any policy on
   `resource is Service` to every gRPC method. A `GrpcRoutes` service mounted under
   the same resource name as a REST `Routes` group shares its `Resource` entity, so
   `resource in Resource::"urn:…"` policies and ADR-025 scopes cover both protocols. A
   signed key's `actions` (ADR-023) can name single methods.
10. **Failures.** `DomainError` → `tonic::Status` follows the table in
    `jenny_core::domain::error` (`Conflict` → `ABORTED`, `Unauthenticated` →
    `UNAUTHENTICATED`, `Forbidden` → `PERMISSION_DENIED`).
    `AuthenticationError::Unavailable` (ADR-024) → `UNAVAILABLE`.
11. **Endpoint groups.** `grpc_health` (`grpc.health.v1`) and `grpc_reflection` are
    ADR-020 groups that choose a listener but not a path: gRPC fixes a method's path.
    Reflection is off by default, since it hands out the whole contract.
12. **Observability.** gRPC calls get the ADR-026 rows: a call duration histogram,
    `rpc.server.call.duration` (the current OpenTelemetry semantic-conventions name,
    not ADR-026's earlier `rpc.server.duration`), whose labels come from the registered
    services and methods and the status code, the authentication refusal counters, and
    W3C trace context from `traceparent`/`tracestate` metadata through
    `jenny_core::trace`.

## As built (#16)

### The spike

A hand-written `prost::Message` for plain Rust types, calling `::prost::encoding` the
way prost-derive's expansion does, round-trips with what prost-build 0.14 generates from
the equivalent `.proto`, in both directions: a nested message, `optional`, packed and
message `repeated`, `map`, `google.protobuf.Timestamp` and an enum without a zero value
(`crates/jenny/tests/protobuf_spike_test.rs`). Decision 1 holds.

The spike also showed what the decision costs. prost 0.14 marks the `encoding` module
`#[doc(hidden)]` ("only for prost internal use"), and so are `Message::encode_raw` and
`merge_field`, so no hand-written `Message` avoids hidden items. `DecodeError::new`, the
only way to report an error of one's own, is deprecated since 0.14.2 and announced for
removal in prost's next breaking release. Proceeding was decided with that known, under
two guards: every call into those items is in one module, `jenny_core::proto::codec`
(re-exported hidden as `jenny_core::proto::__private`), so an upgrade is fixed in one
place; and the reference types prost-build generated (protox, no `protoc`, committed
under `crates/jenny/tests/protobuf/`) are decoded from and encoded into by the tests, so
an upgrade that changes the wire says so. prost 0.15 needs a look at `DecodeError::new`.

### Where things live

- `jenny_core::proto`, behind `jenny-core`'s `protobuf` feature: the descriptors
  (`MessageDescriptor`, `FieldDescriptor`, `EnumDescriptor`, plain `'static` data,
  nested types reached through function pointers), `ProtoMessage`, `ProtoEnum`, and
  `ProtoContract`. It sits outside `domain` and `port`; prost is a dependency of the
  core only with the feature. A support crate of the macros was the alternative, and
  lost: the emitted code needs a path every service already has, and `jenny_core` is
  reached through `#[dto(krate = …)]` like `Validate`.
- The derive emits only `#krate::proto::…` paths, and `jenny::proto` re-exports prost's
  `Message`. A service needs no direct `prost` or `prost-types` dependency, so it cannot
  pick a second major (the `utoipa` rule does not repeat here).
- The facade's `protobuf` feature turns on `jenny-macros/protobuf` and
  `jenny-core/protobuf` together; `full` includes it.
- Well-known types are encoded by hand (`Value`, `Struct`, `ListValue`, `Timestamp`)
  and decoded through `prost-types`, whose generated code applies prost's recursion
  limit to a deeply nested `Value`.

### Mapping rules decided while building

- **Field types** follow the field's syntax: `Option<T>`, `Vec<T>` (but `Vec<u8>` is
  `bytes`) and `HashMap`/`BTreeMap` give the label; the element's protobuf type comes
  from a hidden trait, `ProtoValue`, so an unsupported type is a compile error at the
  field that names it and lists what is supported.
- **Presence.** Decoding starts from `Default`, as prost's does, so a message needs one.
  A field that is not an `Option`, has no serde default and holds a type whose proto3
  default Rust cannot represent (an enum's 0, an empty string as a UUID) or that serde
  would refuse to find missing (a message, a `Timestamp`, a `Struct`) must arrive;
  otherwise decoding fails naming the field. A missing `Value` is `null`, as serde
  reads it. A oneof with no member set is an error. Since zeros stay off the wire,
  `Default` must give proto3's zero values, and `#[serde(default = "path")]` is refused.
  The required-field check runs per occurrence of a nested message, so one split across
  two occurrences (legal, and never written by prost) is refused when its required
  fields arrive in the second; and an unset `Struct`, which proto3 clients sometimes
  leave out when empty, is refused unless the field has a serde default, as serde would.
- **Enum values are named as serde names the variants**, since proto3 JSON writes enums
  by name: serde's JSON then is the contract's JSON. The cost is C++-style scoping:
  value names must be valid identifiers and unique across the package's enums, which
  `ProtoContract` checks. `<ENUM>_UNSPECIFIED = 0` is added first.
- **An enum with data** is a message of its own whose fields are all in one oneof,
  named after the enum in snake case, each variant a member named after it. serde's
  externally tagged JSON (`{"Circle": {…}}`) is that message's proto3 JSON. Unit and
  data variants mixed, and serde's other representations, are refused.
- **Serde options** are allowlisted (`serde_attrs.rs`); everything else is a compile
  error under `protobuf`, and `rename`/`rename_all` must name both directions alike.
- Generic DTOs are refused: a message has one name.
- **Bytes and 64-bit integers** are where serde's JSON and proto3's differ: serde writes
  bytes as an array of numbers (proto3: base64) and reads 64-bit integers only as
  numbers (proto3 may write strings). Such a field, alone or in an `Option`, a `Vec` or
  a map's values, must carry `#[serde(with = "jenny::proto::json::bytes")]` or
  `"…::int64"`, the only `with` allowed; an `Option` one needs serde's `default` too.
  `bytes` writes base64 and reads base64 in either alphabet, padded or not, or the old
  array; `int64` writes numbers, which proto3 readers accept, and reads numbers or
  strings. Writing 64-bit integers as strings, exactly as proto3 does, was the
  alternative; it would change every existing REST response for JavaScript clients that
  read numbers, for no reader's gain. `serde` is a helper attribute of `Dto`, as schemars
  makes it of its derive, so a type without serde derives can carry them. Making serde
  write proto3 JSON by wrapping types was rejected: the DTO would stop being plain Rust.
- `Value` numbers are doubles; an integral double within 2^53 decodes as an integer.

### The contract

`ProtoContract::new("notes.v1").message::<T>()` collects transitively and panics on
two types with one name. `render()` writes the file: definitions sorted by name, fields
by number, every field's `json_name`, doc comments as comments, `reserved` lines.
`check_compatible(committed)` reads only what `render` writes and lists breaking
changes; a removed field or enum value needs both its number and its name reserved, as
`buf breaking` asks, since JSON reads by name; `assert_committed(path)` is the test, with `UPDATE_PROTO=1` to rewrite the
file. `examples/basic/proto/notes.v1.proto` (and `profiles.v1.proto` with `security`)
are committed and checked that way.

## As built (#17)

### Negotiation

- **Request side**, by `Content-Type`: `application/json` and `application/…+json` go to
  `axum::Json` exactly as `jenny_rest::Json` did (malformed 400, too large 413, a derived
  `PATCH`'s body through `serde_ignored`); `application/protobuf` and
  `application/x-protobuf`, with the feature, to `Message::decode` over the bytes
  `DefaultBodyLimit` allows (undecodable 400, too large 413); anything else 415. A
  request with no `Content-Type` and no body stays the 400 it was; one with a body is 415.
- **Response side**, by `Accept`: the encoding the most specific matching range rates
  highest, JSON on a tie, without `Accept`, and for `*/*` or `application/*`. Nothing
  acceptable is a 406 `Problem` in JSON for safe methods (`GET`, `HEAD`); `Body` marks
  its response and the middleware replaces it whole, so a `(StatusCode::CREATED, Body(…))`
  tuple cannot turn the refusal into a 201. An unsafe method answers JSON instead
  (RFC 9110 lets a server disregard `Accept`): its write has happened by the time the
  body is encoded, and a 406 would invite the client to repeat it. Refusing before the
  handler ran was the alternative, but would also refuse writes that send no `Body` at
  all (a `204`, an upload). Negotiated responses carry `Vary: Accept`. A
  `Problem` is `application/problem+json` whatever `Accept` says. `Versioned` wraps the
  body unchanged, so one version is one `ETag` in both encodings; `If-Match` compares
  versions, not bytes.
- **How the responder sees `Accept`**: every route of a `Routes` group passes a small
  middleware that puts the request's `Accept` values in a tokio task-local, which
  `Body::into_response` reads, as `Problem` already reads the request id. A handler's
  response is built inside its future, so it sees the value; and a derived `PATCH`
  calls the `GET` and `PUT` `MethodRouter`s inside its own future, so they see it too,
  with no copy of the layer of their own. The `PATCH` runs its `GET` in a scope that
  accepts only JSON, since a patch applies to JSON. Re-encoding a JSON response in a
  layer (an encoder closure in a response extension) was the alternative: it serialises
  every body twice and needs a layer anyway. A `Body` returned outside a `Routes` group
  sees no task-local and answers JSON.

### The bound

`jenny_rest::Wire`, implemented for every type that qualifies: without `jenny-rest`'s
`protobuf` feature, every type; with it, `prost::Message + Default`. `Body<T>` reads
`T: DeserializeOwned + Wire` and writes `T: Serialize + Wire`. It lives in `jenny-rest`,
not `jenny-core`, because what it switches on is `jenny-rest`'s feature: in the core it
would tighten every handler's bound whenever anything turned `jenny-core/protobuf` on,
gRPC alone included. The facade's `protobuf` turns on `jenny-rest/protobuf` when `rest`
is on. A non-message body fails on its root cause, ``the trait `prost::Message` is not
implemented for `Uuid` ``. A `#[diagnostic::on_unimplemented]` on `Wire` was tried and
dropped: with a blanket impl the compiler reports the impl's unmet bound, never the
trait's message. A readable message would need a trait the derive implements itself.

Without `protobuf`, non-message bodies (`Body<Vec<T>>`, `Body<Uuid>`) stay allowed: a
JSON-only service gains nothing from wrappers. The example and the scaffold use wrappers
anyway (`NoteList { items }`, `Created { id }`), so they compile both ways.

### OpenAPI

jenny writes no paths; services annotate handlers with `utoipa::path`, whose
`request_body = T` means JSON only. With `protobuf`, a service lists both media types
(`content((T = "application/json"), (T = "application/protobuf"))`), as `Body`'s rustdoc
shows. Nothing in jenny changed for it.

## Consequences

- One derive, one set of types, one handler signature, whichever protocols are on.
- The DTOs stay plain Rust, so a Rust client, or a Dioxus frontend (ADR-028), uses the
  same types through `jenny-client` without generated code.
- Builds need no protobuf compiler.
- Field numbers become explicit wherever `protobuf` is on, and the committed `.proto`
  adds a contract check to the test suite.
- `#[derive(Dto)]` grows from validation and OpenAPI into the definition of a wire
  contract, so its mapping rules need the same care the Cedar gate gets.
- Every REST handler that takes or returns `jenny_rest::Json<T>` moves to `Body<T>`, and
  a list or create endpoint that answered a bare array answers a wrapper message: a
  breaking change for services, and for clients of those endpoints.
- Credential lifting becomes core code that both driving adapters share, so a new
  credential source or refusal reason is added once.
- One Cedar policy can cover a resource over REST and gRPC, since both share its
  `Resource` entity; a policy that names a REST action (`Action::"GET"`) does not cover
  the gRPC methods, which are actions of their own.

## Not built yet

- `jenny-grpc`, service descriptors in `ProtoContract`, reflection and `cargo jenny
  proto` (#18).
- Client and bidirectional streaming; the series builds unary and server-streaming methods.
- gRPC-Web (ADR-028).
- Protobuf event payloads (ADR-006; Decisions, 4).
- protovalidate annotations from the derive's validation constraints.
- Proto-first outbound clients (*Where proto-first still applies*).
- Protobuf in `jenny-client` (ADR-028).
- `Problem` bodies in protobuf: failures stay `application/problem+json`.
- Ending server streams when a credential expires (ADR-022, #51).
