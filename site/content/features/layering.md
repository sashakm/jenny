+++
title = "Hexagonal layering"
description = "Dependencies point inward, and one facade crate is all a service depends on."
weight = 10
+++

Web services rot from the outside in: a database type leaks into a handler, a handler
starts making business decisions, and soon nothing can be tested without the whole
stack. jenny makes the inward-pointing version the easy one to write. The domain
depends on nothing external; use cases depend on the domain and on ports, traits the
domain owns; adapters implement those ports or drive the use cases; and `main` is the
only place that knows every layer, wired by hand, without a DI container.

The layout is the same in every jenny service, so a misplaced dependency shows in the
`use` line that introduces it:

```text
src/
  domain/        model · event · service · port      no web, database or broker crate
  application/   use cases: load, change, save, raise
  adapter/
    inbound/     rest · grpc · events · tasks       drive the use cases
    outbound/    persistence · storage · eventbus   implement the ports
  main.rs        the composition root
```

A service depends on one crate, `jenny`, and turns on what it needs with features
(`server`, `persistence`, `messaging`, `objects`, `security`, `grpc`, `streams`, …).
REST, gRPC and a message consumer are interchangeable drivers because each converts
its input into the same domain command.

## Go deeper

- API docs: [the `jenny` facade](https://docs.rs/jenny/latest/jenny/), its feature list
  and where each building block lives
- Decisions: [ADR-001 hexagonal layering](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md),
  [ADR-002 workspace decomposition](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-002-workspace-decomposition.md),
  [ADR-003 inbound ports](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-003-inbound-ports.md),
  [ADR-004 outbound ports](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-004-outbound-ports.md)
- Example: [`basic`](https://github.com/sashakm/jenny/tree/main/examples/basic), the
  layout exactly as `cargo jenny new` writes it
