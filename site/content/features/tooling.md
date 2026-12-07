+++
title = "Scaffolding, dev environment and deployment"
description = "cargo jenny writes a project that builds and passes its tests, runs it with its dependencies, and ships a container image and a Helm chart."
weight = 120
+++

A new service should be minutes from its first passing test, not a day of copying
files. `cargo jenny new` writes a project in the full ring layout with a starter
resource, its end-to-end test, a `config.yaml`, a `justfile`, and only the
dependencies the features you chose need. `add resource` stubs a vertical slice across
every ring and prints the wiring for you to add, because `main` is the one file worth
reading top to bottom.

```sh
cargo jenny new my-notes --features persistence,messaging --idp keycloak
cargo jenny add resource order
cargo jenny add agents   # AGENTS.md and CLAUDE.md, for coding agents
cargo jenny dev          # the service and its dependencies, in containers
cargo jenny proto        # with grpc: rewrite proto/<package>.proto; --check compares
```

**The dev environment** runs the project's `compose.yaml`: the service rebuilt from the
mounted sources on every change, beside the Postgres, NATS or S3 it needs and, with
`--idp`, a pre-seeded Keycloak, Zitadel or Dex. It talks TLS by default, with a step-ca
issuing short-lived certificates, so certificate reloading runs in every development
session. A dev container definition is included.

**For coding agents**, `new --agents` (or `add agents` later) writes an `AGENTS.md`
with the project's layout, rules and recipes for the features it has, and a `CLAUDE.md`
that imports it; the [agents guide](@/agents/index.md) is the long form. Neither file is
written unless asked for.

**For deployment** the project has a `Containerfile` with a `dev` stage, and a Helm chart
with cert-manager certificates for the listeners, NATS and Postgres.

## Go deeper

- API docs: [`cargo-jenny`](https://docs.rs/cargo-jenny/latest/cargo_jenny/)
- Decisions: [ADR-009 the CLI bootstrapper](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-009-cli-bootstrapper.md),
  [ADR-027 container image and Helm chart](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-027-container-image-and-helm-chart.md),
  [ADR-034 the container-based dev environment](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-034-container-based-dev-environment.md)
- Example: [`basic`](https://github.com/sashakm/jenny/tree/main/examples/basic), what `cargo jenny new`
  writes with the default features
