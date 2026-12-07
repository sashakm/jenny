---
name: verify
description: Run the right jenny quality gates for the current change (fmt, clippy, rustdoc, feature combinations, tests, scaffolding, MSRV, packaging) and report the results. Use before declaring any code change in this repo done, before committing, and whenever asked to "run the tests" or "make CI green".
---

# Verify a jenny change

Pick the gates from what the change touched, run them, and report only what the output
shows. Never call something green without having seen it pass in this session.

## 1. Find what changed

```sh
git status --short && git diff --stat
```

## 2. Choose the gates

Always:

```sh
cargo fmt --all
just check       # fmt --check, clippy -D warnings, rustdoc -D warnings, `just features`
just test-all    # every test with all features
```

Then add whatever the change touched:

| Touched                                                                                                                                                                                                             | Also run                                                                          | Why                                                                                                                                                                                                                                                                                     |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/cargo-jenny/templates/**` or `crates/cargo-jenny/src/**`                                                                                                                                                    | `just test-cli`                                                                   | templates are only checked by generating from them; when a default project's output changes, regenerate `examples/basic` (`cargo test -p cargo-jenny --test basic_example` says what differs) |
| a template inside `{{#if <feature>}}` or `{{#if idp…}}`, or the feature list in `scaffold.rs`                                                                                                                       | `just test-cli-features`                                                          | `test-cli` generates the default features only                                                                                                                                                                                                                                          |
| `crates/cargo-jenny/templates/project/Containerfile.tmpl` or `dockerignore.tmpl`                                                                                                                                    | `just test-image` (docker)                                                        | builds the generated image, default and all features, and probes it read-only                                                                                                                                                                                                           |
| `crates/cargo-jenny/templates/project/deploy/helm/**`, `config.yaml.tmpl`, or the chart's file list in `scaffold.rs`                                                                                                | `just test-chart` (docker)                                                        | `helm lint --strict` and `helm template` over the generated chart, default and all features, with several value sets; `kubeconform -strict` and `yq` assertions on each. The chart's templates are copied verbatim, so `test-cli` never checks them                                     |
| `crates/cargo-jenny/templates/project/compose.yaml.tmpl`, `Containerfile.tmpl`, `devcontainer.json.tmpl`, `dev_*.tmpl` (the dev PKI), `idp_*.tmpl` (the dev identity providers), or `crates/cargo-jenny/src/dev.rs` | `just test-dev-env` (docker, slow; `just test-dev-env zitadel` for Zitadel)       | runs `cargo jenny dev` on an all-features project, with `--no-dev-tls` and with the dev PKI: readiness with every backend, TLS enforced, certificate rotation, a restart on an edit, `--down`; and per identity provider, a token for alice accepted, none or another service's refused |
| any `Cargo.toml` (dependency, version, feature)                                                                                                                                                                     | `just package`, `just msrv`                                                       | crates.io packaging and the declared `rust-version`                                                                                                                                                                                                                                     |
| a new cargo feature or `#[cfg(feature = …)]`                                                                                                                                                                        | add it to the lists in the `features` recipe                                      | `--all-features` hides combination bugs                                                                                                                                                                                                                                                 |
| `examples/basic/**`                                                                                                                                                                                                 | `cargo test -p jenny --example basic --features server`, `cargo test -p cargo-jenny --test basic_example`| the generated project's tests, and the test that keeps `domain/`, `application/`, `adapter/` and `config.yaml` identical to a default `cargo jenny new`                                                                                                                                 |
| `examples/kitchen-sink/**`                                                                                                                                                                                          | `cargo test -p jenny --example kitchen-sink --features server`; `just test-postgres`, `just test-nats`, `just test-objects` and `just test-age` when it touches a store, events, attachments or links | its end-to-end test boots the real composition root, and each backend recipe runs it against that backend |
| `examples/postgres/**`                                                                                                                                                                                              | `just test-postgres` (it runs `cargo test -p jenny --features server,persistence,messaging --example postgres` against a disposable Postgres) | its end-to-end test needs a database, and skips without one                                                                                                                                                                                                                             |
| `examples/feature-flags/**`                                                                                                                                                                                         | `just test-nats` (it runs `cargo test -p jenny --features server,messaging --example feature-flags` against a disposable NATS)                | its end-to-end test needs a NATS with JetStream, and skips without one                                                                                                                                                                                                                  |
| `examples/file-drop/**`                                                                                                                                                                                             | `just test-objects` (it runs `cargo test -p jenny --features server,objects --example file-drop` against a disposable RustFS)                 | its end-to-end test needs an S3 bucket that honours conditional writes, and skips without one                                                                                                                                                                                           |
| `examples/follows/**`                                                                                                                                                                                               | `just test-age` (it runs `cargo test -p jenny --features server,graph --example follows` against Postgres with Apache AGE, preloaded and not) | its end-to-end test needs a database with AGE, and skips without one                                                                                                                                                                                                                    |
| `examples/scoped-policies/**`                                                                                                                                                                                       | `cargo test -p jenny --example scoped-policies --features server,security`        | its end-to-end test boots the real composition root, with scopes, links and issues in memory: no backend                                                                                                                                                                                |
| `crates/jenny-persistence/**`, the runtime's `persistence` wiring, or a store's contract in `jenny-core`                                                                                                            | `just test-postgres`                                                              | database tests skip without `JENNY_TEST_POSTGRES_URL`, so `test-all` never ran them                                                                                                                                                                                                     |
| `crates/jenny-messaging/src/kv.rs`, `crates/jenny-messaging/src/stream.rs`, the runtime's NATS wiring, `Queryable`, or a store's contract                                                                           | `just test-nats`                                                                  | the same, for `JENNY_TEST_NATS_URL`                                                                                                                                                                                                                                                     |
| `crates/jenny-objects/**`, the runtime's `objects` wiring, or the `Blobs` port                                                                                                                                      | `just test-objects`                                                               | the same, for `JENNY_TEST_S3_URL`                                                                                                                                                                                                                                                       |
| `crates/jenny-persistence/src/graph.rs`, `Postgres::graph`/`prepare`, or the example's links                                                                                                                        | `just test-age`                                                                   | the same, for `JENNY_TEST_AGE_URL`                                                                                                                                                                                                                                                      |
| public API of any crate                                                                                                                                                                                             | `just package`; mark the commit breaking (`!`) if anything was removed or changed | release-plz versions from the commit header                                                                                                                                                                                                                                             |

`just test` is what CI runs (doc tests, then everything under llvm-cov); use it when
coverage matters or to reproduce a CI failure exactly.

Known noise: `jenny-security`'s JWKS cache test fetches from googleapis.com and fails
without network. Say so rather than retrying it.

The slow gates (`test-cli`, `test-cli-features`, `package`) build whole projects under
`/tmp`, which has a per-user quota. If one fails with "Disk quota exceeded", rerun it with
`TMPDIR=$PWD/target/tmp`; that is the environment, not the change.

## 3. Fix, then rerun

On a failure, read the first error, fix the cause, and rerun the failing gate before the
full set again. Do not silence a lint with `#[allow]` without saying why in a comment,
and do not mark a test `#[ignore]` to get green.

## 4. Report

One line per gate that ran, pass or fail, with the test counts from the output (for
example `just test-all: 299 passed, 5 ignored`). List any gate the change needed but
that was skipped, and why.
