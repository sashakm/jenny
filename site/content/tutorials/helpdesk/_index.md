+++
title = "A multi-tenant helpdesk"
description = "A support-ticket service on Postgres, NATS JetStream and object storage, with tenants, teams, Cedar policies and signed API keys, one piece per chapter."
weight = 20
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

Companies (tenants) run support teams. Customers' problems arrive as tickets, opened by
agents or by the company's other systems: a CRM, a monitoring tool. Agents answer,
escalate and resolve them; a ticket nobody answers in time is escalated by the service
itself, and whenever a ticket is escalated the team's agents are told. Each tenant sees
its own tickets and nothing of the others'.

That is [`examples/helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk),
and these chapters walk through it in the order it was built: the rules first, the
backends and the wiring last. Each says *why* the example does what it does and links
the feature page and the architecture decision behind it; the API docs say the rest.

| Piece | Carried by |
|---|---|
| tickets, comments, priorities, the SLA | the domain: an aggregate and value objects |
| tickets and agents | Postgres: `jsonb` documents and a table of its own |
| `ticket.*` events | the outbox, the bus, a JetStream stream |
| telling a team | a JetStream consumer, with dead letters |
| screenshots and logs | object storage, through the `Blobs` port |
| tenants, teams, who may do what | stored scopes and Cedar policies |
| people and integrations | JWTs, and signed API keys held to one tenant |
| overdue tickets | a scheduled task, leased so one replica runs each slot |
| operations | use-case spans, a metric, a management listener |

If you have not built a jenny service before, [Your first service](@/tutorials/first-service.md)
is the shorter way in.
