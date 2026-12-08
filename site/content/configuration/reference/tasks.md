+++
title = "tasks"
description = "How scheduled tasks run across replicas: a lease per slot, in memory, Postgres or NATS."
weight = 20
+++

{{ <code path="site/content/configuration/reference.yaml" anchor="tasks" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `tasks.lease` | map | unset | — | Run each slot of every scheduled task on one replica only, the one that acquires its lease (ADR-029). Unset, every replica runs every task, as with one replica. A task made with `ScheduledTask::per_replica` ignores it. |
| `tasks.lease.backend` | `memory` \| `postgres` \| `nats` | required | `persistence` for `postgres`, `messaging` for `nats` | Where leases live. `memory`: in the process, for one replica or tests. `postgres`: the table `jenny_leases` in `persistence.postgres`. `nats`: the bucket `<namespace>-leases` on `messaging.nats`. A backend whose connection is not configured stops the service. |
| `tasks.lease.ttl` | integer, seconds | `30` | — | How long a slot's lease outlives the run's last renewal; renewed every third of it. Must exceed the clock skew between replicas. `0` is a startup error. |

A run that outlives its lease (a replica paused for longer than `ttl`) can overlap with
the next holder's: make tasks idempotent. See
[scheduled tasks](@/features/tasks.md).
