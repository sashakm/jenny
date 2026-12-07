+++
title = "4. The JetStream consumer and dead letters"
description = "ticket.escalated, read back from the stream, becomes a notification for the team: idempotent on the event id, and dead-lettered when it keeps failing."
weight = 40
+++

When a ticket is escalated, the agents of its team are told. That could be a line at
the end of `escalate`, but then it would happen on whichever replica escalated, only if
that replica lived long enough, and an SLA escalation by the task would need the same
line again. Instead, the helpdesk listens to its own event, on the stream.

## The consumer

A `MessagingAdapter` is a driving adapter, like the REST routes: it turns messages into
use-case calls. This one is a durable pull consumer on the stream, filtered to
`ticket.escalated`, so whichever replica escalated a ticket, one replica handles it:

{{ <code path="examples/helpdesk/adapter/inbound/events.rs" anchor="consumer" /> }}

The handler decodes the payload into a DTO of the adapter's own, not the domain's event,
so the two can change apart. It runs as `System[helpdesk/events]`, the service's own
principal for events, which one policy allows `ticket.notify` on the ticket it is told
about, and nothing else
([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md)):

{{ <code path="examples/helpdesk/adapter/inbound/events.rs" anchor="handler" /> }}

## Idempotent on the event id

Delivery is at least once (the outbox relay can publish twice, JetStream redelivers what
was not acknowledged), so handling an event twice must do nothing the second time. The
notification's id *is* the event's id:

{{ <code path="examples/helpdesk/application/notifications.rs" anchor="notify" /> }}

A redelivery finds the notification and returns. Two deliveries racing each other
conflict on the insert, which is the same answer.

## When it keeps failing

What becomes of a failure is configuration, not code in the handler:

{{ <code path="examples/helpdesk/config.yaml" anchor="messaging" /> }}

An internal error (a database that is down) is retried after one second, then five; the
third failure terminates the message and publishes a copy to `HELPDESK.dead`, with
headers saying why, how often and from where. An event that cannot be decoded, or whose
ticket is gone (`NotFound`), cannot succeed on a retry, so it goes there at once. A
failing message never blocks the ones behind it.

The example's test produces one: it breaks a stored ticket's subject so the ticket no
longer loads (the value object of [chapter 1](@/tutorials/helpdesk/01-domain.md)),
publishes an escalation for it, and waits for the dead letter:

{{ <code path="examples/helpdesk/example_test.rs" anchor="dead_letter" /> }}

Go deeper: [events](@/features/events.md),
[ADR-006](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-006-messaging-and-events.md),
[ADR-033](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-033-service-identity-and-system-principals.md).
