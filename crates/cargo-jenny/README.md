# cargo-jenny

Scaffolding and a dev environment for services built with
[jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for
Rust. It is a cargo subcommand: `cargo jenny`.

```sh
cargo install cargo-jenny
```

## Subcommands

- `cargo jenny new <name>`: a new service, laid out in jenny's rings (`domain/`,
  `application/`, `adapter/`), with a starter resource, tests, `config.yaml`, a justfile,
  a `Containerfile`, a Helm chart and a `compose.yaml` dev environment. `--features`
  picks optional pieces (persistence, graph, messaging, objects, security, openapi,
  swagger-ui, telemetry, grpc), `--idp keycloak|zitadel|dex` adds a dev identity
  provider, `--no-dev-tls` keeps the dev environment plaintext, `--agents` writes
  `AGENTS.md` for coding agents, and `--dry-run` prints what would be written.
- `cargo jenny add resource <name>`: an aggregate, its store port, use cases, REST routes
  and tests in an existing service.
- `cargo jenny add idp <provider>`: a dev identity provider in `compose.yaml`, with its
  configuration and a `token` recipe.
- `cargo jenny add agents`: `AGENTS.md` and a `CLAUDE.md` importing it.
- `cargo jenny proto`: writes the service's protobuf contract to `proto/<package>.proto`
  (a `grpc` project); `--check` fails on a stale file or a breaking change.
- `cargo jenny dev`: runs the service and its dependencies in containers, rebuilt on
  every change.

A generated service depends on the [`jenny`](https://crates.io/crates/jenny) facade, on
the release this CLI belongs to.

## Learn more

- [The website](https://sashakm.github.io/jenny), whose tutorials start from `cargo jenny new`
- [API documentation](https://docs.rs/jenny) of the facade
- [The repository](https://github.com/sashakm/jenny)
- [ADR-009](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-009-cli-bootstrapper.md): the CLI bootstrapper
- [ADR-027](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-027-container-image-and-helm-chart.md): the container image and Helm chart
- [ADR-034](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-034-container-based-dev-environment.md): the container-based dev environment

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
