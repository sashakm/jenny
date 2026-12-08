+++
title = "messaging"
description = "The in-process event bus, the headers events carry, how inbound handlers run and retry, and the NATS connection with its TLS and credentials."
weight = 50
+++

{{ <code path="site/content/configuration/reference.yaml" anchor="messaging" /> }}

## The bus and events

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `messaging.buffer_size` | integer | `64` | `messaging` | How many events the in-process bus buffers before publishers wait. |
| `messaging.namespace` | string | `service_name` | `messaging` | The prefix of every event topic, and of the NATS buckets of key-value stores, leases (`<namespace>-leases`), revocations, scopes and policy links. |
| `messaging.events.headers.caller` | boolean | `false` | `messaging` | Events carry `caller-subject`, and `caller-actor` when someone acted on the subject's behalf. Off by default: a principal id is personal data, kept as long as a stream's retention. |
| `messaging.events.headers.source` | boolean | `false` | `messaging` | Events carry `source-service` and `source-version`. |
| `messaging.events.headers.trace` | boolean | `true` | `messaging` | Events carry `traceparent` and `tracestate`, so the relay and consumers continue the request's trace. Writes nothing without `telemetry-otlp`. |

## `messaging.inbound`: event handlers

How handlers run (`server.handle(…)` on the bus, `MessagingAdapter::on(…)` on
JetStream) and what becomes of a message whose handler fails.

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `principal` | `system` \| `envelope` | `system` | `messaging` | Who a handler runs as: `System[<service_name>/events]`, or the event's caller restored from `caller-subject`. `envelope` needs a NATS connection that required authentication, or the service does not start: unauthenticated caller headers are dropped. |
| `max_deliver` | integer | `5` | `messaging` | How often a JetStream message is delivered before it is given up, and how often a bus handler is called with an event it answers `Unavailable`. At least 1. |
| `backoff` | list of integers, seconds | `[1, 5, 30]` | `messaging` | The delay before each redelivery; the last repeats. Not empty. |
| `dead_letter` | string | unset | `messaging` | A subject a given-up JetStream message is published to, with `dead-letter-reason`, `-subject` and `-deliveries` headers. Unset, it is terminated. |
| `max_in_flight` | integer | `1` | `messaging` | Messages handled at once per JetStream consumer; `1` keeps their order. At least 1. |
| `ack_wait` | integer, seconds | `30` | `messaging` | How long JetStream waits for an ack before redelivering; a running handler sends progress every half of it. At least 2. |
| `subscriptions` | list | `[]` | `messaging` | Overrides for one subject each: `subject` (required, the full subject a handler was bound to, prefix included), and any of `principal`, `max_deliver`, `backoff`, `dead_letter`. A list because keys cannot hold dots. Bus handlers match on their topic pattern and take only `principal` and `max_deliver`. |

Every mistake in this section is reported at once, before anything starts.

## `messaging.nats`: the NATS connection

One connection, shared by the key-value stores, leases, the gateway, JetStream consumers
and the NATS stream source (ADR-031). Without a `url` there is no NATS.

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `url` | string | unset | `messaging` | The servers, comma-separated: `nats://`, `tls://`, `ws://`, `wss://`. `JENNY__MESSAGING__NATS__URL` |
| `refresh_interval` | integer, seconds | `30` | `messaging` | How often the files `tls` and `auth.creds` name are looked at. When they change, the client reconnects with them. At least 1. |
| `tls` | map | unset | `messaging` | TLS on every server, whatever a URL's scheme says. Present, even empty (`tls:` alone), it asks for TLS. |
| `tls.ca` | path | the system's roots | `messaging` | PEM trust anchors for the servers' certificates. |
| `tls.cert`, `tls.key` | paths | unset | `messaging` | A client certificate and its key, PEM, for mutual TLS. Each needs the other. |
| `tls.handshake_first` | boolean | `false` | `messaging` | Start with the TLS handshake, for a server with `handshake_first`. |
| `tls.server_name` | string | unset | `messaging` | The name to verify the servers' certificates against, when the URLs name IP addresses. |
| `auth.creds` | path | unset | `messaging` | A `.creds` file: a user JWT and its NKey seed, read again at each connect. |
| `auth.nkey` | string | unset | `messaging` | An NKey seed (`SU…`). `JENNY__MESSAGING__NATS__AUTH__NKEY` |
| `auth.user`, `auth.password` | strings | unset | `messaging` | A user and password; each needs the other. `JENNY__MESSAGING__NATS__AUTH__PASSWORD` |
| `auth.token` | string | unset | `messaging` | A shared token. `JENNY__MESSAGING__NATS__AUTH__TOKEN` |

`auth` takes at most one of `creds`, `nkey`, `user` with `password`, or `token`: a server
uses only one, and a second one silently ignored would be a bug. Several stop the
service. The NATS connection is opened at startup.

### Caller headers are trusted only from an authenticated NATS

`caller-subject` and `caller-actor` on an inbound event are trusted only when the NATS
server required the service to authenticate, which it then requires of every publisher
too. Restrict who may publish on the subjects a service consumes. See
[events](@/features/events.md).
