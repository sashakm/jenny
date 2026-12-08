+++
title = "persistence"
description = "The Postgres pool: where it connects, its size, the tables jenny creates and the transactional outbox."
weight = 70
+++

With jenny's `persistence` feature; ignored without it.

{{ <code path="site/content/configuration/reference.yaml" anchor="persistence" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `persistence.postgres.url` | string | unset | `persistence` | Where to connect: `postgres://user:password@host:5432/db`, with libpq's parameters (`sslmode=verify-full&sslrootcert=…`). Unset, there is no database, and a scaffolded service keeps its data in memory. It carries the password: set it with `JENNY__PERSISTENCE__POSTGRES__URL`. Never logged. |
| `persistence.postgres.max_connections` | integer | `10` | `persistence` | The most connections the pool opens. |
| `persistence.postgres.min_connections` | integer | `0` | `persistence` | Connections kept open while idle. |
| `persistence.postgres.acquire_timeout_seconds` | integer, seconds | `5` | `persistence` | How long a query waits for a free connection before it fails. |
| `persistence.postgres.create_tables` | boolean | `true` | `persistence` | Create the tables document stores need, the outbox's and the leases', if missing, before serving; with `graph`, also the AGE extension and every graph handed out. Turn it off where migrations own the schema, and create them from `PgDocuments::schema`, `Postgres::outbox_schema`, `Postgres::lease_schema` and `Graph::schema`. |
| `persistence.postgres.outbox` | boolean | `false` | `persistence`, and `messaging` (or `Postgres::with_outbox` with a publisher of yours) | Commit the events a change raises in the same transaction as the change (`jenny_outbox`), and relay them to the event bus from there (ADR-016). Delivery is at least once, in order per relay. |

The database must be reachable at startup: the pool is prepared (tables created,
migrations run) before the service binds its socket, and a database that is down stops
it. Readiness checks it afterwards. See [storage](@/features/storage.md).
