+++
title = "11. Testing"
description = "Unit tests for the rules, in memory; one end-to-end test that boots the real composition root twice, against real backends, and drives it over HTTP, JetStream and the clock."
weight = 110
+++

The helpdesk is tested at two levels, and the split follows the rings.

## The rules, in memory

The domain has unit tests beside it (`#[cfg(test)] mod tests` in `domain/model/` and
`domain/event.rs`): a subject is trimmed and bounded, a stored blank one does not load,
the first answer stops the SLA clock, an overdue ticket escalates once and an answered
one not at all. They need nothing but the types. The placement of a team has its own
(`application/access.rs`), over jenny's `StoreScopes` on two `Memory` stores: a team is
nested directly in its tenant, a tenant's admin scope is no team, and a ticket is asked
about inside its team, with the tenant and the admins as entities. These run with
`cargo test` in milliseconds.

The use cases are thin by design (ask, change, raise), so the helpdesk tests them where
their ports are real. A service of your own can also hand a use case jenny's `Memory`
store and a `RecordedEvents` publisher, as the generated project of
[Your first service](@/tutorials/first-service.md) does.

## The service, against the real backends

`example_test.rs` boots `build`, the same composition root `main` serves, twice, as two
replicas, and drives them over HTTP, JetStream and the clock. It needs Postgres, NATS
with JetStream and S3, and finds them in the environment:

{{ <code path="examples/helpdesk/example_test.rs" anchor="backends" /> }}

Without them it says it is skipping and passes, so `cargo test` works on a laptop with
nothing running, except under CI, where a missing backend fails it rather than letting
a green run test nothing. `just test-helpdesk` starts all three in containers and runs
it:

```sh
just test-helpdesk
# or, against backends of your own:
cargo test -p jenny --features server,persistence,messaging,objects,security --example helpdesk
```

Each run gets a Postgres schema, a stream, a namespace and a bucket prefix of its own,
and removes them at the end, so runs never see each other's data. The test is its own
identity provider: it signs people's tokens with a throwaway key and serves the JWKS, so
nothing is fetched from the network.

## What it checks

The whole of these chapters, as assertions: the tables `bind` made; scopes created by
an operator and refused to anyone else; tickets opened, listed through the allowlist,
and refused outside it; who sees what
([chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md)); JSON Patch with `If-Match`;
attachments in the bucket; events on the stream with the outbox drained; one notification
per event, even redelivered; the metric; the SLA task on one replica per slot; a key held
to its tenant, then revoked; and the dead letter
([chapter 4](@/tutorials/helpdesk/04-consumer.md)).

Every snippet on these pages is quoted from the example, so when one of those
assertions changes, the page shows the new one; when a quoted region disappears, the
site does not build.

Go deeper: the example's
[`main.rs`](https://github.com/sashakm/jenny/blob/main/examples/helpdesk/main.rs), whose
documentation says how to run it, and its
[`example_test.rs`](https://github.com/sashakm/jenny/blob/main/examples/helpdesk/example_test.rs);
[tooling](@/features/tooling.md).
