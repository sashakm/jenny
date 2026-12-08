# ADR-035: QUIC — the Cluster Transport, HTTP/3 and WebTransport

**Status:** Proposed — milestone 3, after `jenny-cluster` (#165)
**Date:** 2026-12-08

## Context

Every jenny listener is TCP today. The API and management listeners are hyper and axum
over rustls (`jenny_server::tls`: TLS 1.2 minimum, ALPN `h2` and `http/1.1`). gRPC is
tonic, either on the API listener (routed by `content-type`) or on its own
(`server.grpc.address`). ADR-029's cluster will be tonic too: #165 builds a
`ClusterTransport` seam with gRPC as the only transport. It refuses
`cluster.transport: quic` as "not built yet", and the seam already lets a transport own
its socket so that QUIC can plug in later.

QUIC (RFC 9000, with TLS 1.3 as RFC 9001 specifies) offers four things TCP+TLS does not:

- **Independent streams.** A lost packet stalls only its own stream. On one HTTP/2
  connection, a lost segment stalls every stream on it. For the cluster, that means a
  snapshot being installed delays heartbeats and votes. For clients, it means many SSE
  streams and requests on one lossy mobile connection.
- **A shorter handshake.** It takes one round trip, where TCP plus TLS 1.3 takes two.
- **Connection migration.** A client that changes networks keeps its connection, and
  with it its open streams.
- **Browser access to raw streams.** WebTransport (HTTP/3 extended CONNECT) gives a
  browser unidirectional and bidirectional streams and datagrams. It does this without
  WebSocket's single ordered pipe.

The forces against:

- **UDP in deployment.** Most Kubernetes ingress controllers and cloud HTTP load
  balancers terminate HTTP/3 at the edge and talk HTTP/1.1 or HTTP/2 to the pod. HTTP/3
  at jenny itself matters only when jenny is exposed directly: through an L4 load
  balancer with a UDP port, `hostNetwork`, or on bare metal. Pod-to-pod traffic, which
  is what the cluster uses, has none of these problems. Network policies need UDP rules,
  though.
- **Maturity.** `quinn` (0.11, rustls-based) is widely used and stable
  enough. Everything built on it is younger:
  - `h3` and `h3-quinn` are 0.0.x and call themselves experimental;
  - `h3-webtransport` is 0.1;
  - WebTransport over HTTP/3 is still an IETF draft, and browsers implement particular
    draft versions;
  - tonic has no HTTP/3 support, and `tonic-h3` (0.0.x) is a third-party crate.
- **What already exists.** Each protocol jenny speaks has a TCP form that works: gRPC,
  SSE, WebSocket. QUIC must be an addition beside them, never a replacement.

ADR-023's rules hold on any transport: TLS through rustls with the aws-lc-rs provider,
the key-algorithm policy, client certificates verified during the handshake, and
credentials lifted by `jenny_core::credentials::lift`.

## Proposal

### quinn, one endpoint per listener, built from the same `TlsConfig`

The QUIC library is `quinn`, with `quinn`'s rustls integration and the process's crypto
provider. The provider is aws-lc-rs as on the TCP listeners, so X25519MLKEM768 is
preferred there too. A new module, `jenny_server::quic`, builds a `quinn::Endpoint` from
a listener's `TlsConfig`, so the certificates, `client_ca`, `client_auth`, `crls` and
`refresh_interval` stay the same as on TCP. Two things differ:

- **TLS 1.3 only**, since QUIC requires it, with the ALPN its use names: `h3`, or
  `jenny-cluster/1`. `TlsConfig` builds its `rustls::ServerConfig` with the versions and
  ALPN as parameters, so the reload logic stays in one place.
- **Reload** goes through `Endpoint::set_server_config`. As on TCP, new connections get
  the new files and open ones keep theirs.

These apply to every QUIC endpoint:

- **0-RTT is refused.** Early data can be replayed, and a request carrying a bearer token
  or making a write must not be. Losing that round trip saves no more than a session
  ticket would.
- **Address validation.** A `Retry` is sent once unvalidated handshakes pass a
  threshold, along with `quinn`'s built-in limits against amplification.
- **Limits from configuration.** Idle timeout, keep-alive interval, and the maximum
  number of concurrent bidirectional and unidirectional streams per connection come from
  configuration. The defaults are conservative.
- **Stateless-reset keys** are random per process. A replica that restarts cannot reset
  its predecessor's connections, and nobody should be able to.
- **Congestion control** is quinn's default (Cubic). BBR is experimental in quinn.

`s2n-quic` was rejected because the HTTP/3 and WebTransport crates (`h3-quinn`,
`h3-webtransport`) build on `quinn`, and because it puts its own TLS integration where
jenny already has rustls. Its MSRV (1.95, above jenny's 1.94) was not the reason: raising
`rust-version` is acceptable when a dependency needs it. `quiche` was rejected because it is built on
BoringSSL rather than rustls, so it would bypass ADR-023's provider and key policy.

### 1. The cluster transport: `cluster.transport: quic`

This is where QUIC fits best. jenny is at both ends, the traffic stays inside the pod
network, and it is the case independent streams were made for. It implements #165's
`ClusterTransport`:

- **Its own socket.** It binds a UDP socket on `cluster.address`, whose port number may
  equal the gRPC transport's. Only one transport runs at a time.
- **Mandatory mTLS.** It uses `cluster.tls`, as gRPC does, with ALPN `jenny-cluster/1`.
  An unknown client is refused in the handshake.
- **A connection per peer,** kept open and re-established when it is lost.
- **A bidirectional stream per frame call,** carrying the request frame and then its
  response frame. Frames stay opaque, versioned bytes, so the frame encoding is the same
  on every transport (#165).
- **Snapshots in chunks** on a stream of their own. A snapshot being installed then
  never delays a heartbeat or a vote, which is the point of the transport.
- **No QUIC datagrams.** Raft needs every message delivered.

It passes #165's transport conformance suite over real UDP on `127.0.0.1`. The fault
harness gets a run whose in-memory transport emulates per-stream loss, so a lost chunk
cannot hold up a vote. gRPC stays the default transport. Whether QUIC becomes the
default is decided once there is data from `just test-cluster` (an open question). The
chart adds a UDP port to the headless Service and to the network policy.

### 2. HTTP/3 on the API listener: `server.http3`

```yaml
server:
  address: "[::]:8443"
  tls: { cert: …, key: …, client_ca: …, client_auth: optional }
  http3:
    enabled: true
    address: "[::]:8443"     # UDP; unset: the API listener's own port number
    advertise: true          # Alt-Svc: h3=":8443"; ma=86400 on TCP responses
    max_idle_timeout: 30
    max_concurrent_streams: 100
```

- **Requires `server.tls`** (QUIC has no plaintext form). It is refused without it,
  and also on the management listener: probes and scrapes stay on TCP.
- **The same router, unchanged.** `jenny-server` serves HTTP/3 through `h3` and
  `h3-quinn`, converting each request into an `http::Request` with a streaming body and
  calling the API listener's axum service. Request ids, authentication, Cedar, limits,
  metrics and the REST and gRPC routing by `content-type` therefore apply as they are.
  Nothing in `jenny-rest` knows which HTTP version carried a request.
- **Connection data.** The connection's verified chain becomes the same
  `ClientCertificate` extension as on TCP. `ConnectInfo` carries the path's current
  remote address, since migration can change it. `server.forwarded_client_cert` applies
  as on the TCP side.
- **Advertising.** `advertise` adds `Alt-Svc` to the TCP listener's responses, so
  browsers discover HTTP/3 and fall back to TCP on their own. HTTP/3 is never the only
  way in.
- **SSE works over it as it is.** An SSE stream is just a streaming response.
  WebSocket stays on TCP: RFC 9220 (WebSocket over HTTP/3) has neither a server in
  `h3` nor much browser support. WebTransport below is the HTTP/3 answer.
- **Shutdown.** The HTTP/3 side follows the API listener's sequence (ADR-007). It sends
  GOAWAY when the listener closes, lets in-flight requests finish within
  `shutdown_timeout_seconds`, then closes the endpoint.
- **Metrics.** `http.server.request.duration` records `network.protocol.name` and
  `network.protocol.version` (`3`), as the OpenTelemetry conventions name them. QUIC
  itself adds `jenny.quic.connections` (an up-down counter per listener) and
  `jenny.quic.handshake.failures` (by `reason`). Both get ADR-026 rows.

`h3` is 0.0.x, so the feature is called `http3` and documented as experimental. It is
pinned to an exact minor like `openraft`. hyper has no HTTP/3 of its own, and h3 is
what the hyper project is building toward.

### 3. gRPC over HTTP/3, where gRPC shares the API listener

tonic's server routes are a tower service over `http` types. When gRPC shares the API
listener, the HTTP/3 bridge already hands it gRPC requests. What gRPC needs beyond
REST is trailers (`grpc-status`), and `h3` sends those. So gRPC over HTTP/3 comes with
step 2, provided:

- the bridge carries request and response trailers, with a test that a unary call and a
  server stream end with the right `grpc-status` over HTTP/3;
- its deadlines, limits and stream slots are the ones `jenny-grpc` already enforces.

gRPC on its own listener (`server.grpc.address`) gets no HTTP/3 at first. Few clients
speak gRPC over HTTP/3 (tonic does not, and `tonic-h3` is third-party), and a service
that wants it can share the API listener. Whether `server.grpc.http3` follows is an
open question.

### 4. WebTransport for ADR-022's streams: one `Socket`, two transports

A WebTransport session opens with an extended CONNECT on the HTTP/3 connection. That
request goes through the same gate as a WebSocket handshake: the route template's Cedar
check, then `events::admit` (the `subscribe` check, stream limits, the credential's
expiry and the `StreamRuntime`). Rather than a third route kind, the `Socket` that
`Routes::socket` declares is served over both transports. A WebSocket upgrade arrives on
TCP, and a WebTransport CONNECT arrives on HTTP/3 at the same path. Inside a session:

- **Events** go on one server-initiated unidirectional stream, as length-prefixed
  `jenny.json` frames, the same messages as the WebSocket subprotocol. The subprotocol is
  negotiated through the draft's `WT-Available-Protocols` and `WT-Protocol` headers.
- **Messages to the `SocketHandler`** go one per client-initiated bidirectional stream,
  with the request and its answer on that stream. Over WebSocket, a socket's messages are
  handled one at a time. Over WebTransport, they are handled concurrently up to a
  per-session limit, since each stream can carry its own answer.
- **No datagrams for events,** because events must arrive. Heartbeats use QUIC's own
  keep-alive.
- **Closing** maps WebSocket's close codes (1001, 1008, 1011, 1013) to WebTransport
  session error codes, which a table documents.

To keep `jenny-rest` free of QUIC dependencies, it defines the seam. A
`jenny_rest::socket::Session` trait (open a unidirectional stream, accept
bidirectional ones, close with a code) reaches the CONNECT request through its
extensions, the way hyper's `OnUpgrade` does for WebSocket. `jenny-server` implements
it over `h3-webtransport`. `wtransport` was rejected because it owns its endpoint and
does not serve ordinary HTTP/3 requests, so it would need a second UDP port and a
second set of certificates.

WebTransport is behind its own feature, `webtransport` (implying `http3` and
`websocket`'s `Socket`). It is experimental for as long as the draft is a draft. A
browser without WebTransport uses the same `Socket` over WebSocket, or SSE.

### Order of work

All of it is in milestone 3, after #165 builds the `ClusterTransport` seam:

0. Accept this ADR: settle the open questions and file the series.
1. `jenny_server::quic`, the endpoint built from `TlsConfig`, and the QUIC cluster
   transport (`cluster.transport: quic`), which passes the conformance suite.
2. HTTP/3 on the API listener (`server.http3`, feature `http3`), with `Alt-Svc`,
   metrics and shutdown, and gRPC over it when gRPC shares that listener.
3. WebTransport for `Socket`s (feature `webtransport`).
4. Scaffold and chart: UDP ports on the Service and network policy,
   `cargo jenny new --features http3`, and the configuration reference pages.

### Considered and rejected

- **HTTP/3 only at the edge**, never in jenny. That remains the recommended setup
  behind an ingress, and the documentation says so. But the cluster has no edge, and
  WebTransport rarely passes through proxies.
- **A custom protocol over raw QUIC for clients.** Browsers cannot speak it.
  WebTransport is the form of QUIC that browsers can use.
- **Replacing TCP.** UDP is blocked on enough networks that every QUIC path needs a
  TCP fallback, and every TCP path stays.

## Open questions

- **Maturity.** Is a 0.0.x `h3` acceptable behind an experimental feature, or does
  step 2 wait for `h3` 0.1 or for HTTP/3 in hyper? Step 1 needs only `quinn`, so it
  does not wait either way.
- **Making QUIC the cluster default.** On what evidence would QUIC replace gRPC as the
  default cluster transport, and would gRPC then remain?
- **gRPC's own listener.** Should `server.grpc.address` get HTTP/3, and is `tonic-h3`
  acceptable as a dev-dependency for interop tests?
- **The live resource over WebTransport.** ADR-022 has not built it over WebSocket
  either. Does WebTransport get it?
- **Draft churn.** Which WebTransport draft does jenny target? Does a draft change
  count as a breaking change of the `webtransport` feature, or is the feature exempt
  while it is experimental?
- **`jenny-client` (ADR-028).** Does it speak HTTP/3, through `reqwest`'s unstable
  `http3`, and WebTransport, through the browser's API in wasm and `quinn` natively?
- **Connection migration behind L4 load balancers.** A load balancer that hashes the
  4-tuple breaks migration. QUIC-LB connection-id routing would fix that. Is it in
  scope, or a deployment note?
- **Datagrams.** Is there a use for unreliable delivery, such as presence or
  ephemeral cursors? That would need its own feed semantics.

## Consequences

- **QUIC is additive, everywhere.** Every QUIC path has a TCP equivalent that stays
  the default. A deployment that cannot pass UDP loses nothing.
- **More of the network stack is jenny's job.** An HTTP/3 bridge from `h3` to axum,
  QUIC tuning, and UDP buffer sizes in the deployment notes. Pinned pre-1.0 dependencies
  (`h3`, `h3-quinn`, `h3-webtransport`) need watching like `openraft`.
- **TLS stays in one place.** `TlsConfig` grows versions and ALPN as parameters, and
  every listener and the cluster share its loading, reload and CRL handling. QUIC
  listeners are TLS 1.3 only, refuse 0-RTT, and lift credentials exactly as TCP does.
- **The cluster gets head-of-line-free RPCs.** Large snapshots no longer delay
  elections. That has to be shown by tests under loss, not assumed.
- **ADR-022's `Socket` becomes transport-neutral.** A service declares it once, and it
  is served over WebSocket and WebTransport alike, gated by the same checks.
- **Deployment.** The chart and documentation must cover UDP ports, network policies
  and how ingresses differ. HTTP/3 behind a typical ingress is terminated by the
  ingress, not by jenny.
