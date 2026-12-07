+++
title = "Tasks and leases"
description = "Scheduled tasks that run once per slot across replicas, as the service's own principal."
weight = 110
+++

A scheduled task is a driving adapter like a route: it calls a use case, on a clock
instead of a request. The runtime drives the schedule, starts a trace per run, and stops
the tasks gracefully at shutdown. Each run has a `Context` whose principal is the
service itself, `System[my-notes/tasks]`, so Cedar policies can grant a task exactly what
it needs and no token can impersonate it.

Scale a service to three replicas and every task runs three times, unless it takes a
lease. With `tasks.lease`, each slot of a scheduled task runs on the one replica that
acquires it, and the run carries a fencing token to pass on to what it writes.
`ScheduledTask::per_replica()` keeps a task on every replica, such as a local cache
refresh.

```yaml
tasks:
  lease:
    backend: postgres     # memory | postgres | nats
    ttl: 30               # seconds
```

`JennyServer::lease()` hands the same lease to your own code, for a leader election of
its own.

## Go deeper

- API docs: [`jenny::task`](https://docs.rs/jenny/latest/jenny/task/index.html),
  [`Lease`](https://docs.rs/jenny/latest/jenny/port/trait.Lease.html)
- Decisions: [ADR-029 clustered deployments](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-029-clustered-deployments.md)
  (its first step, leases), [ADR-033 system principals](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-033-service-identity-and-system-principals.md)
- Examples: [`tasks`](https://github.com/sashakm/jenny/tree/main/examples/tasks) (a
  scheduler on its own), [`postgres`](https://github.com/sashakm/jenny/tree/main/examples/postgres)
  (a task leased in Postgres)
