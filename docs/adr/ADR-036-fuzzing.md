# ADR-036: Fuzzing the Parsers an Attacker Feeds

**Status:** Accepted — implemented: the harness and the request-path targets (#148), the authentication and authorization targets and JSON Patch's (#149), and coverage-guided fuzzing at night (#150)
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

What runs where:

| Where | Engine | Toolchain | How long | Inputs |
|---|---|---|---|---|
| every pull request (`just test`, `just test-all`) | `proptest`, the strategies beside each target | stable | the default cases below, about 30 s in all | generated afresh, shrunk failures replayed from `proptest-regressions/` |
| every night (`.github/workflows/fuzz.yml`), and by hand (`just fuzz`, `just fuzz-all`) | libFuzzer through `cargo-fuzz`, AddressSanitizer | nightly | 10 minutes per target in CI | the committed seeds, then a corpus kept in the CI cache that grows run by run |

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
| `jenny-rest` | `fuzzing::patch::patch` | a stored note, a content type, and a body: patches from the representation's own paths (every operation, on the root and on ancestors of ignored fields, writing values like the ones there), arbitrary JSON and bytes | through the derived `PATCH` of a resource whose `PUT` ignores fields (top-level, nested, in an `Option` object, each array element's `id`) and of one whose `PUT` reads everything: no panic, never a 5xx; not `application/json-patch+json` is `415` with `Accept-Patch`, not RFC 6902 `400`, an unresolved operation `422`, a failed `test` `409`; else decided from the representation before and after alone (`json_patch::diff` and the body type's declared fields read by serde's rules, not `PatchedPaths`): `422` when the root changes kind or a changed path is, contains or lies inside an ignored field before or after, `400` when the result is no body the `PUT` reads, else `2xx`; after a `2xx` the next `GET`, read as the `PUT` reads it, is the patched document read that way (defaults for removed defaulted fields); after a refusal the `GET` and `ETag` are unchanged | 256 each | #149 |
| `jenny-security` | `fuzzing::signed_key::signed_key`, `is_signed` | a minted key (each family signing, the others published), changed in its header (`alg`, `kid`, `typ`, `crit`, `jku`, …), a claim, a byte, its length, re-signed with `none`, `HS*` over the public key, or an attacker's key; JWS-shaped and arbitrary strings | no panic; signed exactly when the header's `typ` is `jenny-key+jwt` (any case), whatever the `alg`; only the key as minted verifies, with and without revocation, carrying its claims; through `AuthenticationConfig` with hashed keys too, and a hashed key stored under the same string, a key that looks signed is never looked up as a hashed key | 128; 1024 | #149 |
| `jenny-security` | `fuzzing::jwt::verify_token`, `signed_key_as_token` | a token from Ed25519, P-256, P-384 or RSA (RS/PS), with valid and invalid claims, changed as above (`alg` RS↔PS and ES256↔ES384 included), against a key set served from `127.0.0.1` (the signer's key with or without a declared `alg`, `oct`, 1024-bit RSA, DSA, other curves, `use: enc`, malformed, mismatched `alg`, not keys); a signed API key | no panic; only the unchanged token verifies, exactly when its claims hold (`exp` not past and `nbf` not ahead, 60 s of leeway each; the issuer), its key is published and a declared `alg` is its own; every key the cache hands out passes the key policy, restated; a signed API key is never a token, even with the service's keys published | 96; 16 | #149 |
| `jenny-security` | `fuzzing::certificate::certificate` | `rcgen` leaves (common name, URI/DNS/email SANs, serial, validity, extended key usages, basic constraints) from a listed users' CA or a machines' one, each principal-id field, direct or forwarded; leaves with a byte changed; arbitrary bytes | no panic; outside the validity period expired; a leaf that verifies against the users' CA for client authentication (no `CA:TRUE`, no extended key usage or `clientAuth` among them) is the resolver's user or refused, never a machine, and only it reaches the resolver; a machine's id is the field named, by its documentation, or it is refused; its SANs, serial, validity and proxy are its attributes | 128 each | #149 |
| `jenny-security` | `fuzzing::cedar::authorize` | principals of each kind with ids near the one the policies name (padded, trimmed, cased, cut, decomposed, `System::"x"`), roles, resources of valid and invalid kinds with `Adapter` and `Scope` parents, actions, valid and invalid namespaces | through `CedarAuthorizer` over policies naming exact ids, every character escaped: no panic; allowed or `Denied`, never anything else; an unrepresentable namespace or kind is denied, and a resource that is its own parent may be; otherwise allowed exactly when a policy names the request (`in` reflexive): the kind picks the entity type whatever the id, ids compared exactly as given | 256 | #149 |
| `jenny-security` | `fuzzing::cedar::scoped` | stored scopes (nested, one under two parents, case variants, `open_grants`), memberships of each principal kind with ids near the principal's, a `@delegable` template's link (its scope and resource scope, nested or not, granted to a member or a scope), resources with stored, unstored and invalid `Scope` parents | through `CedarAuthorizer` with `with_scopes` and `with_policy_links`: no panic; allowed or `Denied`; a principal is in a scope only through a membership of its own kind and id, in it or nested in it; a resource only through a parent that is it or nested in it; a link grants by its documented rules (scope stored, resource nested, grantee inside unless `open_grants`), only to its grantee or the grantee scope's members | 256 | #149 |
| `jenny-security` | `fuzzing::identity::claim_path`, `conform`, `resolve` | claim paths; declared types and any JSON; identity schemas (valid and not) with claim, profile and certificate sources, claims, claimed values, a stored profile, each way of authenticating | no panic; a path accepted exactly by its grammar, displayed as written, looking up its segments; `conform` agrees with its documented rule and passes on only values of the type; a resolved principal (alone and through `IdentityAuthenticator`) keeps its id and kind, carries only declared attributes, `user_editable` ones only as claimed values, each of its type and one of its sources' values | 512 each | #149 |

The JSON Patch target holds without exceptions since #250's fix. Two of #149's rows
restate a rule that lives elsewhere, because the code that enforces it is out of the
target's reach: the store key rules (`NatsKv`'s check is private to `jenny-messaging`,
Postgres's is the database's), and the key policy, restated to check what the JWKS
cache hands out. The JWT target's identity provider is a local listener rather than a
seam in `JwksCache`, which only fetches over HTTP: the fetch and the filter run as in a
service. The principal an inbound event restores is `jenny-messaging`'s target, beside
`Dispatcher`, while `EventCaller`'s reading of the subject is `jenny-core`'s.

### libFuzzer at night

`fuzz/` is a `cargo-fuzz` crate (`cargo-fuzz = true`, `publish = false`) with a
`[workspace]` of its own, outside jenny's (`[workspace] exclude`), so `cargo test
--workspace`, `just check`, `just package` and `just msrv` neither build nor see it. It
depends on the six crates with every feature, as `--all-features` does.

- **One libFuzzer target per function in the table**, in
  `fuzz/fuzz_targets/<crate>_<module>_<function>.rs` (`core_criteria_from_query`,
  `messaging_envelope`): it calls that function, by its full path, and nothing else, so
  an invariant lives in one place. `jenny-core`'s `tests/fuzz_targets.rs` fails when a
  row's function does not exist, has no target or no `[[bin]]`, when a target names no
  row, and when a `fuzzing` module has a `pub fn` returning nothing that is in no row
  (the few oracles the targets share are listed there by name).
- **Inputs are derived on the fuzz side.** A target over `&str` or `&[u8]` takes
  libFuzzer's bytes. Any other reads them through `arbitrary`, into types of
  `jenny-fuzz`'s library (`fuzz/src/`) that stay inside the domain the function
  documents, as its strategies do: finite floats, timestamps in the well-known
  `Timestamp`'s range, a system principal's `<service>/<component>`, the strategies'
  word lists and weights, and ids near the ones a policy names (the same, padded,
  cased, cut), so that exact matches are reached at all. A crash is then the target's
  finding, never an input it does not take. Inputs the target builds itself (a token it
  signs, a certificate it issues) stay the target's.
- **Seeds** are committed in `fuzz/corpus/<target>/`, small and without secrets, written by
  `just fuzz-seeds` (`fuzz/examples/seeds.rs`) from the tests' vectors: listing query
  strings, XFCC and nginx headers, bodies, patches and versions, protobuf messages and
  gRPC frames, and tokens, signed keys and certificates minted with keys generated for
  that run alone. An input type with a raw form reads `seed:` followed by the vector
  (`jenny_fuzz::generate::SEED`; each type says how the vector maps onto the
  function's arguments), so a seed stays readable and libFuzzer mutates around it. A
  structured target without one starts from a few fixed byte strings; its vectors are
  its generators' word lists. Dictionaries (`fuzz/dict/<target>.dict`) give the
  textual formats' tokens: the listing query syntax, credential headers and XFCC, JWS
  headers, `caller-subject`.
- **Recipes.** `just fuzz <target> [seconds]` (60 by default) runs one target with its
  seeds and dictionary; `just fuzz-all [seconds]` (30) runs every target in turn and
  stops at the first crash. Both need nightly and `cargo install cargo-fuzz`. The
  corpus grows in `fuzz/corpus-work/<target>`, ignored by git; the seeds are read,
  never written. A crash is written to `fuzz/artifacts/<target>/`, also ignored.
- **The nightly workflow** (`.github/workflows/fuzz.yml`: `schedule` and
  `workflow_dispatch`, `contents: read` and no secrets) runs one job per target with a
  time budget (10 minutes, a dispatch input), restoring and saving the corpus through
  `actions/cache` under a key per target, so it grows across runs without being
  committed; each run minimises it (`cargo fuzz cmin`, libFuzzer's `-merge=1`) before
  saving, which keeps the cache small. The cache is not private: any pull request's
  workflow can restore it. So a job that crashed saves no corpus (the inputs that led to
  the crash would be in it), and only the artifact holds a crashing input. On a crash the job fails and uploads the crashing input and
  its minimised reproducer as an artifact kept 7 days, which only people with access to
  the repository's Actions can download. The workflow never opens an issue or posts a
  comment: a public issue would disclose the bug.
- **Reproducing a crash.** Download the artifact, then `cd fuzz && cargo +nightly fuzz
  run <target> <file>` runs the target on that one input and prints the panic;
  `cargo +nightly fuzz fmt <target> <file>` prints the input `arbitrary` read from it.
  The JWT and signed-key targets build their time claims relative to now, so on another
  day the same file may decode to other claims: the printed input, not the file, is
  what to turn into a regression test.

To add a target: write the function in the crate's `fuzzing` module, a property test
beside it with a default case count, a row in the table above, a
`fuzz/fuzz_targets/<crate>_<module>_<function>.rs` (and its `[[bin]]` in
`fuzz/Cargo.toml`) with an input type in `fuzz/src/` if the function takes more than
bytes, seeds in `fuzz/examples/seeds.rs` (then `just fuzz-seeds`), and a dictionary if
the input is textual. `jenny-core`'s `fuzz_targets` test says what is missing, and
`just fuzz <target> 60` shows it finds coverage past its seeds.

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
4. **A crash at night** is the same: the artifact is private to the repository's
   Actions, and nothing about it goes into a public issue, comment or branch until the
   maintainer decides. Its fix's pull request turns the minimised input into a
   `proptest-regressions` entry or a plain regression test beside the target,
   committed only with the fix.
5. The target keeps its invariant. Until the fix is merged it may leave out exactly the
   cases the open issue names, with the issue's number beside the exception, or wait
   for the fix; it is never weakened to pass.

### Considered and rejected

- **`bolero`**, one harness over both proptest and libFuzzer. It is a third framework
  over the two, with a smaller community, and the plain function a `fuzzing` module
  holds already gives one target for both engines.
- **Property tests only.** No coverage guidance: a strategy explores what its author
  imagined, which is where the bugs are not.
- **AFL++** instead of libFuzzer: no gain for Rust targets here, and `cargo-fuzz`
  drives libFuzzer with no harness of jenny's own.
- **The corpus in the repository.** It grows with every run; the repository holds only
  the small seeds, and the CI cache the rest.
- **`cargo-fuzz` only.** It needs nightly and long runs, so it never runs on a pull
  request: a regression would be found at night, after the merge.

## Consequences

- A change to a parser on the request path runs against generated input on its own
  pull request; a new parser of client bytes gets a target and a row in the table.
- `proptest` is a dev-dependency of six crates; `jenny-core`'s tests also use the derive
  (`jenny-macros`, and `utoipa` for its `openapi` output) for the codec's messages, through
  an `extern crate self as jenny_core` that exists only for tests and fuzzing.
- `just test-all` takes a little longer; `PROPTEST_CASES` trades time for depth either
  way.
- Targets that use a dev-dependency (`jenny-core`'s codec: `jenny-macros` and `utoipa`; `jenny-rest`:
  `prost`'s derive and `form_urlencoded`; `jenny-security`'s: `rcgen`, `base64` and
  `tokio`'s `net` and `io-util`) need it as a dependency under
  `cfg(fuzzing)` when `cargo-fuzz` builds them, declared as
  `[target.'cfg(fuzzing)'.dependencies]` (#150): never built otherwise.
- The nightly job needs a nightly toolchain and `cargo-fuzz`; nothing on a pull
  request does. Its corpora live in the CI cache: losing it loses progress, never the
  seeds' coverage.
- Findings follow a procedure that keeps them private until the maintainer decides.

## Not built yet

- OSS-Fuzz, or another continuous fuzzing service: possible once jenny has users, as
  a decision of its own (it needs an application, and makes bug reports public after a
  disclosure window).
- Sanitizers other than libFuzzer's default AddressSanitizer.
- A gRPC target end to end through `GrpcRouter`: the length-prefix target stops at
  `codec::Limited`, and that tonic never decodes what it refused is tonic's behaviour,
  covered end to end by `jenny-grpc`'s `a_message_over_the_limit_is_resource_exhausted`
  rather than by a target.
