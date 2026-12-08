+++
title = "Coming"
description = "What is planned and written up as architecture decisions, but not built yet."
+++

<span class="status">Not built</span> Nothing on this page works yet. Each line links the
architecture decision record (ADR) that describes it; a *Proposed* ADR is agreed in
need, with its design open for discussion.

## Milestone 2

Next, now that day 2 is complete and released as 0.1.0. Each series begins with an issue
that accepts its ADR and settles the open questions.

- **Rust frontends with Dioxus**, compiled to WebAssembly and served by jenny, talking
  to its adapters through a typed `jenny-client`
  ([ADR-028](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-028-rust-frontends-with-dioxus.md), proposed). Planned: accepting the ADR
  ([#61](https://github.com/sashakm/jenny/issues/61)), a core and facade that build for wasm32 ([#62](https://github.com/sashakm/jenny/issues/62)), `jenny-client` over REST
  ([#63](https://github.com/sashakm/jenny/issues/63)), a UI adapter that serves a built single-page application ([#64](https://github.com/sashakm/jenny/issues/64)), and event
  streams and live resources over SSE in `jenny-client` ([#157](https://github.com/sashakm/jenny/issues/157)).
- **Server-side WebAssembly components** that extend a running service without
  recompiling it: a tenant's validation rules, reactions to events, attribute sources
  ([ADR-030](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-030-server-side-wasm-components.md), proposed). Planned: accepting the ADR
  ([#158](https://github.com/sashakm/jenny/issues/158)), `jenny-wasm`, a runtime with limits, and validator components ([#159](https://github.com/sashakm/jenny/issues/159)),
  signed components installed by a use case and reloaded, running as the `Component`
  principal ([#160](https://github.com/sashakm/jenny/issues/160)), event-handler components with granted capabilities ([#161](https://github.com/sashakm/jenny/issues/161)), and
  attribute-resolver components ([#162](https://github.com/sashakm/jenny/issues/162)).

## Milestone 3

- **Clustered deployments**: the framework's state replicated with Raft, so a service
  runs on several replicas without Postgres or NATS
  ([ADR-029](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-029-clustered-deployments.md), proposed). Its first step, leases for scheduled
  tasks, is [built](@/features/tasks.md) ([#20](https://github.com/sashakm/jenny/issues/20)). Planned: accepting the ADR
  ([#163](https://github.com/sashakm/jenny/issues/163)), change notification across replicas, so caches of revocations, scopes and
  profiles are invalidated ([#164](https://github.com/sashakm/jenny/issues/164)), `jenny-cluster`, openraft over a pluggable
  transport, gRPC first ([#165](https://github.com/sashakm/jenny/issues/165)), `RaftStore`, `RaftLease` and `RaftChangeNotifier`
  ([#166](https://github.com/sashakm/jenny/issues/166)), a signed hash chain over the Raft log with `cluster verify` ([#167](https://github.com/sashakm/jenny/issues/167)), and
  `cargo jenny new --features cluster` with a StatefulSet chart ([#168](https://github.com/sashakm/jenny/issues/168)). Not planned:
  the ADR's step 4, several services cooperating, and Byzantine fault tolerance.
- **QUIC**: a QUIC transport for the cluster, HTTP/3 beside the API listener's TCP, and
  WebTransport for event streams, sockets and live resources, each with its TCP form kept
  ([ADR-035](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-035-quic-and-http3.md), proposed). Planned, after `jenny-cluster`: accepting the ADR
  ([#215](https://github.com/sashakm/jenny/issues/215)), `jenny_server::quic` and an opt-in QUIC cluster transport ([#216](https://github.com/sashakm/jenny/issues/216)), HTTP/3 on the API
  listener, with gRPC over it where gRPC shares it ([#217](https://github.com/sashakm/jenny/issues/217)), WebTransport ([#218](https://github.com/sashakm/jenny/issues/218)), and QUIC as
  the default cluster transport, with HTTP/3 in the scaffold and chart ([#219](https://github.com/sashakm/jenny/issues/219)).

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
