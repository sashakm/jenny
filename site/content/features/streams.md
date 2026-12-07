+++
title = "Event streams and live resources"
description = "Server-Sent Events, WebSocket and gRPC streams of a resource's or a scope's events, authorized like everything else."
weight = 55
+++

Clients that want to know when something changes should not have to poll. With the
`streams` feature a route streams events as Server-Sent Events; with `websocket` the
client can talk back; with `grpc` the same stream is a server-streaming method.

A stream declares the event kinds it carries and what they are about: one resource, a
scope, or explicitly everything. Nothing the client sends adds a kind. Opening one passes
the gate like any `GET`, then a Cedar check on its own action, `subscribe`, which no
route grant covers.

```rust
let feed = server.feed()?;                          // the stream hub
Routes::new("notes")
    .events("/notes/{id}/events", EventStream::of(["note.updated", "note.archived"])
        .for_resource("id", load_note)              // the use case's read: 404, scopes
        .feed(feed.clone()))
    .events("/notes/events", EventStream::of(["note.created"]).within_scope().feed(feed))
```

A *live resource* is one aggregate's changes as JSON Patches from the version a client
read: `Routes::changes` serves them, and a client applies each to its copy. Streams
send heartbeats, have limits per instance and per principal, end at the credential's
expiry and at shutdown, and with a NATS source see every replica's events.

## Go deeper

- API docs: [`jenny::streams`](https://docs.rs/jenny/latest/jenny/streams/index.html),
  [`EventStream`](https://docs.rs/jenny/latest/jenny/streams/struct.EventStream.html),
  [`LiveResource`](https://docs.rs/jenny/latest/jenny/streams/struct.LiveResource.html),
  [`StreamHub`](https://docs.rs/jenny-messaging/latest/jenny_messaging/struct.StreamHub.html)
- Decision: [ADR-022 streaming over SSE, WebSocket and gRPC](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-022-streaming-sse-and-websocket.md)
- Example: [`streaming`](https://github.com/sashakm/jenny/tree/main/examples/streaming),
  a live board over all three transports on two replicas
