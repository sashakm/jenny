+++
title = "1. The domain: tickets and their rules"
description = "An aggregate whose fields are private, value objects that cannot hold a bad value, and events that say what happened."
weight = 10
+++

The domain is the part of the helpdesk that would survive a rewrite on another
framework: what a ticket is, what may happen to it, and what it announces when it does.
It imports jenny's domain types, serde, `uuid` and `chrono`, and nothing that knows
about HTTP, Postgres, NATS or S3.

## Value objects

A subject is not a `String`. It is a type whose only constructor refuses a blank or
overlong one, so every `Subject` in the program is a valid subject, and no code
downstream checks again:

{{ <code path="examples/helpdesk/domain/model/ticket.rs" anchor="value_object" /> }}

The line that matters for storage is `#[serde(try_from = "String")]`. Tickets are
stored as JSON, and deserialising goes through `new` too, so a row someone edited by
hand into a blank subject fails to load rather than reaching the code as if it were
valid. [Chapter 4](@/tutorials/helpdesk/04-consumer.md) uses exactly that to produce a
message that can never succeed.

`Text` and `AttachmentName` (one path segment, so it can never reach outside its
ticket's prefix in the bucket) work the same way; `Priority` and `Status` are enums,
so a value outside them cannot even be written down.

## The aggregate

A ticket's fields are private. It changes only through its methods, and each keeps its
rules and returns the event that says what happened:

{{ <code path="examples/helpdesk/domain/model/ticket.rs" anchor="ticket" /> }}

`#[derive(Aggregate)]` makes `id` its identity, which is all a store needs.
`#[aggregate(scopes = team)]` says which scope the ticket lives in, so the events its
changes raise carry it ([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md) is
about scopes). The team is set when a ticket is opened and never changes: moving one
would be a write in two teams, and who may see it would change under its readers.

A rule is checked where the state is. Escalating for the SLA is allowed only while the
ticket still waits for its first answer and is past its deadline, and that is checked
here, not only in the query that found it: the ticket may have been answered in between.

{{ <code path="examples/helpdesk/domain/model/ticket.rs" anchor="escalate_overdue_rule" /> }}

## Events

An event is a plain struct that derives `DomainEvent`. What it carries *is* its
published contract, so it is defined beside the aggregate, with nothing about a bus:

{{ <code path="examples/helpdesk/domain/event.rs" anchor="escalated" /> }}

`resource = id` and `scopes = team` put the ticket and its team in the event's headers
(`event-resource`, `event-scopes`), so a consumer or a stream can filter on them
without decoding the payload.

## Ports

The domain says what it needs from the outside in its own vocabulary. Tickets, agents
and notifications are read by id and listed, so jenny's `Store<A>` is each one's whole
port; attachments are files, so they go through `Blobs`; and where a team sits is
jenny's `Scopes`. The helpdesk writes no adapter for any of them: `main.rs` picks
jenny's.

Go deeper: [aggregates, stores and use cases](@/features/aggregates.md),
[layering](@/features/layering.md),
[ADR-001](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md),
[ADR-012](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-012-aggregates-stores-and-use-cases.md).
