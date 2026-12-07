+++
title = "9. Observability and the management listener"
description = "Spans and durations for every use case, a metric of the service's own, and health, readiness and metrics on a port the API never exposes."
weight = 90
+++

Most of what operating the helpdesk needs, it gets without code: jenny traces every
request, every use case and every event handler, and measures them. The service adds
one metric of its own and moves the framework's endpoints to a port of their own.

## Use cases are observed by default

`#[use_cases]` on `Tickets`, `Agents` and `Notifications` gives every public method a
`use_case` span (`tickets.open`, `notifications.escalated`, …) and a
`jenny.usecase.duration` measurement labelled with its outcome: `ok`, `conflict`,
`invalid` and so on. A slow escalation or a spike of refusals shows up per use case,
not as an anonymous `POST`. The REST adapter, the consumer and the task add their own
spans around them, with the request id.

## A metric of the service's own

Tickets opened, by priority:

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="metric" /> }}

`open` adds one after the ticket is stored ([chapter 3](@/tutorials/helpdesk/03-use-cases-and-events.md)).
The label's values come from `Priority::ALL`, a fixed set of four: a label whose values
come from the request (a tenant, a subject) would make one time series per value and
sink the metrics backend. It goes wherever the telemetry backend sends it: with jenny's
`telemetry-prometheus` feature, the management port's `/j/metrics` serves it.

## The management listener

Health, readiness, status and metrics are for the platform's probes and scrapers, never
for the API's clients, so they listen on a port of their own:

{{ <code path="examples/helpdesk/config.yaml" anchor="server" /> }}

With `management` set, the API's port answers `/j/health/ready` with `404`, so no
ingress publishes it by accident; the management port answers it with a check per
backend, `postgres` and `nats` among them. `/j/scopes` and `/j/keys` stay on
the API's port: their callers are its users.

Logs go to stdout, `pretty` here and `json` in production. With jenny's `telemetry`
feature and `telemetry.otlp` configured, traces, logs and metrics go to a collector.

Go deeper: [observability](@/features/observability.md),
[runtime](@/features/runtime.md),
[ADR-026](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-026-observability-day-two.md),
[ADR-020](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-020-management-interface.md).
