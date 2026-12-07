+++
title = "Events and the outbox"
description = "Events go with the write that raised them, out to the bus and JetStream, and back in through typed handlers."
weight = 50
+++

Saving and then publishing is two writes, and a crash between them loses the event. In
jenny a domain method returns its events and the use case hands them to the write:
`change(…).raising(&events, cx)`. With a Postgres store and
`persistence.postgres.outbox: true`, the events are committed in the same transaction as
the change, and a relay the runtime runs forwards them in order, at least once, with
`FOR UPDATE SKIP LOCKED` so replicas never forward the same row. The use cases do not
change; any other store publishes right after the write.

Behind the `EventPublisher` port, an in-process bus fans each event out to independent
listeners, and a gateway forwards them to NATS JetStream with the event id as
`Nats-Msg-Id`, so a replay is dropped. Envelopes carry who raised them, from which
service, and the W3C trace context, through the outbox and across services.

```rust
server.handle("my-notes.note.archived", audit::archived)?;       // the in-process bus
let requests = MessagingAdapter::new("note-requests", "notes.requests")?
    .stream("NOTES")
    .on(SubjectBinding::new("archive"), archive_requested);      // a durable consumer
server = server.register_messaging(requests);
```

Handlers get a typed payload and, unless told to restore the caller from the envelope,
run as the service itself (`System[my-notes/events]`), a principal no token can
impersonate. On JetStream a transient failure is retried with backoff, and with a dead
letter subject configured, ends there once retries run out.

## Go deeper

- API docs: [`Events`](https://docs.rs/jenny/latest/jenny/port/struct.Events.html),
  [`jenny-messaging`](https://docs.rs/jenny-messaging/latest/jenny_messaging/),
  [`MessagingAdapter`](https://docs.rs/jenny-messaging/latest/jenny_messaging/struct.MessagingAdapter.html),
  [`JetStreamConsumer`](https://docs.rs/jenny-messaging/latest/jenny_messaging/consumer/struct.JetStreamConsumer.html),
  [`OutboxRelay`](https://docs.rs/jenny-persistence/latest/jenny_persistence/struct.OutboxRelay.html)
- Decisions: [ADR-006 messaging and events](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-006-messaging-and-events.md),
  [ADR-016 raising events and the outbox](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-016-raising-events-and-the-outbox.md),
  [ADR-032 enriching event envelopes](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-032-enriching-event-envelopes.md),
  [ADR-033 system principals](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-033-service-identity-and-system-principals.md)
- Examples: [`postgres`](https://github.com/sashakm/jenny/tree/main/examples/postgres)
  (the outbox), [`helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk)
  (relayed to JetStream, a consumer with dead letters)
