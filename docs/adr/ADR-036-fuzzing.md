# ADR-036: Fuzzing the Parsers an Attacker Feeds

**Status:** Accepted — the harness and the request-path targets are implemented (#148); authentication and authorization (#149) and coverage-guided fuzzing at night (#150) are not
**Date:** 2026-12-13

## Context

jenny's security rests on a handful of parsers that read bytes a client controls before
anything has decided whether the client may: listing criteria (ADR-010) and their
translation into SQL (ADR-015), JSON Patch (ADR-014), request bodies in JSON and protobuf
(ADR-021), the gRPC length prefix, and the versions a stream resumes from (ADR-022).
Their tests are examples: each checks the inputs someone thought of. Nothing checked
the inputs nobody thought of, and the rules these parsers enforce ("identifiers come
from the allowlist, values are always bound parameters", "a patch never changes a field
the `PUT` ignores") are exactly the kind an unusual input breaks.

Two techniques fit, with different costs:

- **Property-based testing** (`proptest`) generates inputs from strategies, checks an
  invariant on each, and shrinks a failure to a minimal case. It runs on stable, inside
  `cargo test`, so it can guard every pull request. It explores only what its
  strategies describe.
- **Coverage-guided fuzzing** (libFuzzer through `cargo-fuzz`) mutates inputs towards
  new code paths and finds what no strategy described. It needs nightly and hours, so
  it cannot run on a pull request.

## Decision

### Both, over the same targets

Every target is a property test that runs in `cargo test` (so in `just test-all`, `just
test` and CI) on every pull request, and the same target runs under libFuzzer at night
(#150). A target is written once.

### A target is a function in a hidden `fuzzing` module

Each crate with targets has one module:

```rust
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
```

It holds one function per target. The function takes the raw input (`&str`, `&[u8]`,
or plain values such as `&[(String, String)]`, a `serde_json::Value`, a `Criteria`),
runs the parser, and asserts the target's invariants by panicking. The `proptest` tests
beside it call it with generated input; `cargo-fuzz` sets `--cfg fuzzing`, so its
libFuzzer targets can call the same function from outside the crate. The module is
never compiled into a normal build: `just check` builds every feature combination
without it, and the workspace declares the `fuzzing` cfg
(`[workspace.lints.rust] unexpected_cfgs`), which the crates with targets inherit
(`[lints] workspace = true`).

The rules for a target:

- **It lives in the crate whose code it tests**, and tests only that crate's code
  (ADR-001). A target that needs two crates lives in the outer one: `Criteria` into SQL
  is `jenny-persistence`'s. The core's allowlists and strategies are not visible to
  another crate's tests (its `fuzzing` module is compiled only for its own), so such a
  target repeats the few lines it needs.
- **It drives the code a request goes through**, not a copy: `Body` through an axum
  route, stream resumption through `Routes::changes` and `Routes::events`, gRPC's
  length check through `codec::Limited`. An async path runs on a current-thread runtime
  the target makes, so every target is a plain synchronous function.
- **Its invariants are stated independently of the parser** where that is possible: a
  path checked with a predicate of the target's own, SQL read by a tokenizer that knows
  the grammar `SqlCriteria` writes and the allowlist, and nothing else, a version or a
  media type read by the grammar its documentation gives. Inputs the documentation
  does not cover are held only to what every reading allows, never to what the code
  happens to do. Two oracles reuse code on purpose, because restating it would copy
  it: `Queryable`'s target asks `ValueKind::accept` whether a value fits its kind, and
  the SQL target refuses exactly what `Queryable` refuses, which makes the two listing
  implementations agree (ADR-015).
- **Strategies reach deep.** They build valid-looking input (query strings from the
  parameters the parser knows, encoded messages with a byte changed, frames with a
  length that lies) and mix in arbitrary bytes and strings. Arbitrary bytes alone stop
  at the first check. Neither `arbitrary` nor `Arbitrary` types are needed: the inputs
  are plain types, and #150's targets derive what they need on their side.
- **No production change.** If a property holds only after the code changes, that is a
  finding (below), not part of the target's pull request.

### Case counts and time

Each property test takes its case count from `PROPTEST_CASES` when it is set, else a
default chosen per target so that all of them together add about 30 s at most to `just
test-all` in the sandbox (the table below). The defaults are low: depth is the nightly
run's job. A target worth more cases on a pull request gets them by an issue that says
why. `PROPTEST_CASES=10000 cargo test -p <crate> --all-features fuzzing` runs one
crate's targets deeply by hand. Each crate reads `PROPTEST_CASES` in a `config()` of its own,
since a `fuzzing` module is invisible to another crate's tests.

Shrunk failures are committed under the crate's `proptest-regressions/` (proptest
writes them there, mirroring the source path), so every later run replays them first.
A security finding is the exception.

### The targets

| Crate | Function | Input | Invariants | Default cases | Issue |
|---|---|---|---|---|---|
| `jenny-core` | `fuzzing::criteria::from_query`, `from_params` | a query string; parameter pairs | no panic; a refusal is `DomainError::Invalid` (400); every path accepted is a dotted ASCII identifier path; the page within bounds; what parses round-trips through its query form and through serde; pairs parse as the query string encoding them | 512 each | #148 |
| `jenny-core` | `fuzzing::queryable::select`, `select_from_query` | JSON documents and `Criteria` (or a query string) over a fixed allowlist | no panic; refused, as invalid, exactly when a path is not queryable or a value does not fit its kind (as Postgres refuses it); otherwise a page of the documents given, each once, in their order when unsorted | 256 | #148 |
| `jenny-core` (`protobuf`) | `fuzzing::codec::decode`, `round_trip` | bytes; a message holding every field kind the derive maps | no panic, an error is a `DecodeError`; what decodes encodes and decodes to itself; encode then decode is the identity (`merge_top`, `merge_top_delimited`, `message_decode`); a delimited message reads exactly the bytes its prefix counts, and what follows changes nothing; a prefix longer than the bytes is an error; as a field (`message_decode`), any bytes read exactly as `merge_top_delimited` reads them, and under another wire type are refused | 256 each | #148 |
| `jenny-core` | `fuzzing::credentials::lift_credentials` | header maps (several values, any name casing, any bytes), a peer, the connection's certificate, forwarding settings (XFCC or nginx, default or custom header, trusted proxies) or none | no panic; a refusal is `401`, `malformed` or `untrusted_proxy`; a forwarded-certificate header from outside the trusted proxies, or either default header without forwarding, is `untrusted_proxy` whatever else the request carries; from a trusted proxy its own certificate is never used; one usable `Authorization` value wins, any other is `malformed`, never a fallback; else the forwarded certificate, naming its proxy, else nothing from a proxy, else the connection's | 512 | #149 |
| `jenny-core` | `fuzzing::credentials::forwarded_certificate` | XFCC and nginx headers built around a known certificate (earlier hops, quoting, escapes, line splits, URL-encodings, zero to two `Cert`s), mutated, and arbitrary | through `lift`, from a trusted proxy: no panic; a refusal is `malformed`; a certificate is a PEM block of the header, its base64 there once quotes, escapes and URL-encoding are undone; a well-formed header lifts exactly its last hop's one `Cert` | 512 each | #149 |
| `jenny-core` | `fuzzing::caller::event_caller` | a `caller-subject` | no panic; at most one of `user`, `certificate`, `system`; `<Tag>[<id>]` with a non-empty id names that kind, the id exactly what the outer brackets hold; anything else names none | 1024 | #149 |
| `jenny-core` | `fuzzing::member::member_key`, `member_keys` | a member kind and any id (any Unicode, `.`, `=`, empty, long); two members | no panic; the key read by `Member`'s documented grammar is the member again, so different members never share a key; the `.` form exactly for plain ids; a NATS key and a Postgres `text` value (the store rules restated, as the stores' checks are private or the database's); serde round-trips it, an empty id refused | 1024 each | #149 |
| `jenny-messaging` | `fuzzing::envelope` | a `caller-subject` and `caller-actor` | through `Dispatcher::context` under `envelope`, over a trusted transport: no panic; `User[<id>]` and `Certificate[<id>]` restore that kind and id, marked `RestoredCaller`, with the actor as `act.sub`; `System[…]` and no subject run as the service, never a restored system principal; anything else is `Forbidden`; the `EventCaller` is the header as received | 512 | #149 |
| `jenny-persistence` | `fuzzing::build`, `build_from_query` | `Criteria` (or a query string) and a fixed `Columns` | refused, as invalid, exactly when `Queryable` refuses; every identifier in the `WHERE` and `ORDER BY` clauses is a column of the allowlist, the one its path maps to, read by tokenising against the grammar; one placeholder per binding, `$1` up in order; each condition has its check's operator and binds its filter's value (a `LIKE` pattern unescaped, the value's own wildcards escaped); no value with a character the grammar never writes occurs in the SQL; the key ends the ordering, once; no database | 1024 | #148 |
| `jenny-rest` | `fuzzing::body::body` | a content type and bytes, into a DTO a handler echoes | no panic, never a 5xx; the encoding by `Body`'s documented rule (type and subtype, any case, parameters ignored): `415` for another type, for protobuf without the feature, and for a body without a type; in an encoding the route reads, `413` exactly when over the limit, else `200` exactly when the bytes decode, echoing what they decode to (`Body` validates nothing) | 256 | #148 |
| `jenny-rest` (`streams`) | `fuzzing::resumption::changes`, `events` | a `Last-Event-ID` (raw bytes) and a query | through the routes, a version read by the documented grammar (`3`, `"3"`, `W/"3"`): a `Last-Event-ID` is never refused, one that is no version is "no version" (`reset` first); else a `?since=` that is no version is `400`; a client at the current version gets the next patch first; an undocumented form (`+3`, `W/3`) gets one of those outcomes; an events stream after any `Last-Event-ID` starts with `reset` | 128 each | #148 |
| `jenny-grpc` | `fuzzing::length_prefix` | a limit, a body of gRPC frames, the points it is split at | a prefix over the limit is `RESOURCE_EXHAUSTED`, and nothing from the frame that completes it on passes, so the message never reaches the handler; under the limit every byte passes unchanged, a partial frame included (tonic refuses it); the split changes neither | 512 | #148 |

JSON Patch (ADR-014) has no target yet: it is added once #250 is fixed. Credentials, tokens, certificates, caller headers, scope
keys, Cedar ids and claim paths are #149's.

### Handling a finding

A target that fails on a property the code should hold has found a bug, and the
repository is public:

1. **Stop and report it privately** to the maintainer, with the shrunk input and what
   it breaks. Do not open a public issue, and do not push a branch that holds the
   crashing input or its `proptest-regressions` entry.
2. **Do not fix it in the pull request that found it.** The maintainer decides how it
   is disclosed and fixed. A defect with no security consequence may become a public
   issue straight away; one that can be abused (a panic a client triggers, a check a
   client gets past) is fixed in a pull request of its own first, worded neutrally,
   and the crashing input becomes a regression test there.
3. **A defect in a dependency** goes upstream once it is known to be fixable; check
   first whether upstream already knows (its issues, pull requests and unreleased
   `main`), and ask for a release rather than reporting it again.
4. The target keeps its invariant. Until the fix is merged it may leave out exactly the
   cases the open issue names, with the issue's number beside the exception, or wait
   for the fix; it is never weakened to pass.

### Considered and rejected

- **`bolero`**, one harness over both proptest and libFuzzer. It is a third framework
  over the two, with a smaller community, and the plain function a `fuzzing` module
  holds already gives one target for both engines.
- **Property tests only.** No coverage guidance: a strategy explores what its author
  imagined, which is where the bugs are not.
- **`cargo-fuzz` only.** It needs nightly and long runs, so it never runs on a pull
  request: a regression would be found at night, after the merge.

## Consequences

- A change to a parser on the request path runs against generated input on its own
  pull request; a new parser of client bytes gets a target and a row in the table.
- `proptest` is a dev-dependency of four crates; `jenny-core`'s tests also use the derive
  (`jenny-macros`, and `utoipa` for its `openapi` output) for the codec's messages, through
  an `extern crate self as jenny_core` that exists only for tests and fuzzing.
- `just test-all` takes a little longer; `PROPTEST_CASES` trades time for depth either
  way.
- Targets that use a dev-dependency (`jenny-core`'s codec: `jenny-macros` and `utoipa`; `jenny-rest`:
  `prost`'s derive and `form_urlencoded`) need it as a dependency under
  `cfg(fuzzing)` when `cargo-fuzz` builds them: #150 declares those
  (`[target.'cfg(fuzzing)'.dependencies]`).
- Findings follow a procedure that keeps them private until the maintainer decides.

## Not built yet

- Authentication and authorization invariants (#149).
- Coverage-guided fuzzing at night, with corpora seeded from these strategies (#150).
- A JSON Patch target, after #250.
- A gRPC target end to end through `GrpcRouter`: the length-prefix target stops at
  `codec::Limited`, and that tonic never decodes what it refused is tonic's behaviour,
  covered end to end by `jenny-grpc`'s `a_message_over_the_limit_is_resource_exhausted`
  rather than by a target.
