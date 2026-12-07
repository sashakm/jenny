+++
title = "2. Stores: documents and tables"
description = "Tickets as jsonb documents, agents as a table of their own, and listings that can only name what an allowlist holds."
weight = 20
+++

Everything durable in the helpdesk is in one Postgres. That is one backup, one
transaction for a write and its events, and one thing to run. Within it, the example
uses both of jenny's Postgres stores, and the reason is who reads the data.

## Documents for tickets

A ticket's shape grows with the product (a channel, tags, a satisfaction score), and
nothing outside the service reads it. So it is one `jsonb` document per ticket, in a
table jenny creates: adding a field is a change to the aggregate, never a migration.
Its comments are part of it, as they are only ever read with it.

## A table for agents

An agent's shape is fixed, and other tools read it: a roster, a staffing report, a join
with the HR system. So agents are a `PgTable`: a table the service owns, with a column
per field, made by the service's own migration:

{{ <code path="examples/helpdesk/migrations/0001_agents.sql" anchor="table" /> }}

The aggregate does not say which it is. It is the same plain serde type a document
store would keep:

{{ <code path="examples/helpdesk/domain/model/agent.rs" anchor="agent" /> }}

## Wiring them

Both are made from the server's one pool, in `main.rs`. The migration is embedded in the
binary and runs in `bind`, before jenny's own tables and before the service serves:

{{ <code path="examples/helpdesk/main.rs" anchor="stores" /> }}

The scopes and memberships live beside the tickets too, and the same stores are both
what Cedar sees and the port the use cases read a team's tenant from: one tree for both
([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md)). The object store for
attachments comes from the same server ([chapter 5](@/tutorials/helpdesk/05-attachments.md)).

## Listings through an allowlist

A client lists a team's tickets with `?filter=priority:eq:low&sort=sla_due_at`. Each
store is built with the attributes a listing may name, and what each holds:

{{ <code path="examples/helpdesk/main.rs" anchor="queryable" /> }}

Filter paths are attacker-controlled, so nothing turns them into SQL without that list:
identifiers come from it, values are always bound parameters, and a listing that names
anything else is a `400` before it reaches the database. The example's test asks for
`?filter=requester:eq:alice`, a field every ticket has but no list names, and gets
exactly that.

Go deeper: [storage](@/features/storage.md), [listings](@/features/listings.md),
[ADR-013](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-013-storage-backends.md),
[ADR-015](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-015-postgres-document-store.md),
[ADR-010](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-010-listing-criteria.md).
