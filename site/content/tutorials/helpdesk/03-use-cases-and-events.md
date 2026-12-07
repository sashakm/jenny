+++
title = "3. Use cases and events, with the outbox"
description = "A use case asks Cedar, changes the ticket, and raises its event with the write, so the event and the ticket commit together."
weight = 30
+++

A use case is a method on a plain struct that holds its ports. `Tickets` holds the
ticket store, the scopes, the attachments and the event publisher, and its methods do
the same things: ask Cedar, change the ticket through the store, and hand what the
change raised, if anything, to the write (an edit raises no event).

## Opening a ticket

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="open" /> }}

The order matters. The ticket is built first, so Cedar can be asked about *it*, inside
its team ([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md)); only then is it
stored. `add(ticket, opened).raising(&self.events, cx)` stores the ticket and raises
`ticket.opened` as one operation.

Changing a ticket that exists reads the same way, with `change`: load, apply a domain
method, save with a compare-and-swap on the version, raise what the method returned:

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="escalate" /> }}

Two people escalating at once cannot both win: the slower save finds the version moved
on and fails as a conflict, and an escalation that starts after the first one committed
is refused by the domain's own rule ("escalated already"). Either way, `409`.

## Why "with the write"

The rule jenny holds every service to is that events reporting a write go *with* the
write, never `save(…).await` followed by `events.publish(…)`. In between, the process
can die, and then the ticket is escalated and nobody is told, or the other way round.

With `persistence.postgres.outbox` on, a store that is given events writes them into
`jenny_outbox` in the same transaction as the ticket. A relay reads the outbox, hands
each event to the in-process bus, and deletes it once delivered. A ticket is never saved
without its event, nor an event sent for a ticket that was not:

{{ <code path="examples/helpdesk/config.yaml" anchor="persistence" /> }}

Delivery is at least once: a relay that dies after publishing and before deleting
publishes again. Consumers are idempotent for that reason ([chapter 4](@/tutorials/helpdesk/04-consumer.md)).

## From the bus to JetStream

The bus is in-process. To reach other services, and this one's other replicas, a
gateway forwards every `helpdesk.*` topic to a JetStream stream, as
`<stream>.<namespace>.<event name>`:

{{ <code path="examples/helpdesk/main.rs" anchor="events" /> }}

The stream is infrastructure, which jenny never creates: an operator makes `HELPDESK`,
capturing `HELPDESK.>`. The use cases know none of this; swap the outbox for a plain
publisher and they do not change.

`#[use_cases]` on the `impl` gives each method a span (`tickets.open`, …) and a duration
measurement labelled with its outcome ([chapter 9](@/tutorials/helpdesk/09-observability.md)).

Go deeper: [events](@/features/events.md),
[aggregates, stores and use cases](@/features/aggregates.md),
[ADR-016](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-016-raising-events-and-the-outbox.md),
[ADR-006](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-006-messaging-and-events.md).
