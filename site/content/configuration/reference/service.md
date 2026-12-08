+++
title = "service_name, service_version, system"
description = "Who the service is, which names its topics, buckets, consumers and system principals, and the roles it holds when it acts on its own."
weight = 10
+++

{{ <code path="site/content/configuration/reference.yaml" anchor="service" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `service_name` | string | the package name `jenny::service!()` read | — | Who the service is. Names event topics and the NATS buckets and consumers (through `messaging.namespace`), the system principals, `/health/status`, and telemetry's `service.name`. Empty is a startup error. `JENNY__SERVICE_NAME` |
| `service_version` | string | the package version | — | Reported by `/health/status` and as telemetry's `service.version`. `JENNY__SERVICE_VERSION` |
| `system.roles` | list of strings | `[]` | — | The roles every system principal holds, for policies written against roles. |

## Names that follow from `service_name`

Change `service_name` and these change with it, so do it before data exists:

- **System principals.** Scheduled tasks run as `System[<service_name>/tasks]` and event
  handlers as `System[<service_name>/events]`; Cedar sees `System::"notes/tasks"`.
  `system.roles` gives them roles, or a policy names them directly.
- **The namespace** (`messaging.namespace`, unless set): event topics, and the NATS
  buckets of key-value stores, leases (`<namespace>-leases`), revocations, scopes and
  policy links.
- **Signed API keys**: their issuer is the service's name, so keys minted under another
  name do not verify.
- **Telemetry**, unless `telemetry.service_name` renames it there only.

Set `service_name` explicitly in production: otherwise renaming the package renames the
service, and everything above with it.
