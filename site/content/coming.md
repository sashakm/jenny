+++
title = "Coming"
description = "What is planned and written up as architecture decisions, but not built yet."
+++

<span class="status">Not built</span> Nothing on this page works yet. Each line links the
architecture decision record (ADR) that describes it; a *Proposed* ADR is agreed in
need, with its design open for discussion.

## Proposed

- **Rust frontends with Dioxus**, compiled to WebAssembly and served by jenny, talking
  to its REST, gRPC-Web, SSE and WebSocket adapters through a typed `jenny-client`
  ([ADR-028](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-028-rust-frontends-with-dioxus.md)).
- **Server-side WebAssembly components** that extend a running service without
  recompiling it: a tenant's validation rules, reactions to events, attribute sources
  ([ADR-030](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-030-server-side-wasm-components.md)).
- **Clustered deployments**, milestone 3.0: Raft-replicated state, then several services
  cooperating. Its first step, leases for scheduled tasks, is [built](@/features/tasks.md)
  ([ADR-029](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-029-clustered-deployments.md)).

## Deferred parts of what is built

- **gRPC**: client and bidirectional streaming, gRPC-Web, protobuf event payloads
  ([ADR-021](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-021-protobuf-contracts.md)).
- **Streaming**: replaying `Last-Event-ID` from a JetStream stream, a live resource over
  WebSocket, per-event Cedar checks
  ([ADR-022](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-022-streaming-sse-and-websocket.md)).
- **Delegation**: free-form delegated Cedar policies, beyond `@delegable` templates
  ([ADR-025](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-025-scopes-and-delegated-policies.md)).
- **Deployment**: a platform chart for the shared infrastructure, multi-arch images and
  an SBOM ([ADR-027](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-027-container-image-and-helm-chart.md)).

Every accepted ADR lists its smaller gaps at the end, under *Not built yet*; the
[README's roadmap](https://github.com/sashakm/jenny#roadmap) gives the order.
