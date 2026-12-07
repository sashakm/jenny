+++
title = "8. The leased SLA task"
description = "A scheduled task escalates overdue tickets once per slot, on whichever replica takes the slot's lease, as a system principal one policy allows to do exactly that."
weight = 80
+++

A ticket nobody answers in time is escalated by the service itself. Every minute,
something has to find the tickets still waiting for their first answer past their
deadline and escalate each. With three replicas, that something must run on one of them
per minute, not three.

## A task is a driving adapter

The clock drives the service like HTTP does, so the task is an adapter: a few lines that
call a use case, and nothing more.

{{ <code path="examples/helpdesk/adapter/inbound/tasks.rs" anchor="task" /> }}

It is scheduled in `main.rs` from `applications.helpdesk.sla_schedule`, a seven-field
cron expression (seconds first), every minute by default.

## The use case does the work

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="escalate_overdue" /> }}

The listing is a candidate list, not the decision. Each ticket is changed through the
store, so the domain checks again ([chapter 1](@/tutorials/helpdesk/01-domain.md)): one
answered since the listing is a conflict, left as it is, and running twice escalates
nothing more. One ticket failing does not keep the others waiting; the run fails at the
end, so the next one tries them again.

Each escalation raises `ticket.escalated` with the write, and the consumer of
[chapter 4](@/tutorials/helpdesk/04-consumer.md) tells the team, with `reason: sla`.

## One replica per slot

{{ <code path="examples/helpdesk/config.yaml" anchor="lease" /> }}

With a lease backend, each slot runs on the one replica that takes its lease, a row in
`jenny_leases`; the others count it as skipped (`jenny.task.skipped`, with reason
`lease_held`). A replica that misses a slot leaves those tickets to the next one, which
finds them still overdue. The test runs two replicas and checks both: the overdue ticket
is escalated, and a slot was skipped for its lease.

## Who the task is

A task runs as the service's own system principal, `System::"helpdesk/tasks"`. It is
not a user, no token can name it, and the `sla-escalation` policy
([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md)) lets it escalate tickets,
in any tenant, and do nothing else. The test asks Cedar directly: escalating is allowed,
resolving is refused, and the notifier's principal may not escalate.

Go deeper: [tasks](@/features/tasks.md),
[ADR-029](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-029-clustered-deployments.md),
[ADR-033](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-033-service-identity-and-system-principals.md).
