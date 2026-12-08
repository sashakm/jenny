+++
title = "The runtime"
description = "Configuration, health and readiness, a management listener and a graceful shutdown, from one JennyServer."
weight = 90
+++

`JennyServer` is the composition root's runtime: it loads configuration, brings
telemetry up, connects the backends it was configured for, mounts every registered
adapter on one server, drives scheduled tasks, and shuts down gracefully.

**Configuration** is layered: a YAML file, then `JENNY__…` environment variables, then
command-line flags. The framework reads its own sections and passes `applications.<name>`
through untyped, so no schema is imposed on yours.

**Its own endpoints** live under `/j`, apart from your API under `/api`: liveness and
readiness probes, a status page with every dependency's state, Prometheus metrics,
OpenAPI and Swagger, and, with `security`, signed-key, profile and scope endpoints. Each
group can be moved, renamed or turned off, and set `server.management.address` to put
them on a listener of their own:

```yaml
server:
  management:
    address: "[::]:8081"
  endpoints:
    swagger: { enabled: true }
    public_status: { enabled: true, listener: api, path: /status }
```

**Shutdown** on `SIGTERM` turns readiness to 503 first, keeps serving for
`server.shutdown_delay_seconds` (set it to your load balancer's probe interval; it is 0
by default), then gives in-flight requests, scheduled runs and messages time to finish,
closing backends in dependency order.

## Go deeper

- Configuration: [how it works](@/configuration/how-it-works.md), and every key in the
  [reference](@/configuration/reference/_index.md)
- API docs: [`JennyServer`](https://docs.rs/jenny-server/latest/jenny_server/struct.JennyServer.html),
  [`jenny-server`](https://docs.rs/jenny-server/latest/jenny_server/)
- Decisions: [ADR-007 the server runtime](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-007-server-runtime.md),
  [ADR-020 the management interface](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-020-management-interface.md)
- Example: [`helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk)
  (a management listener, three backends in readiness)
