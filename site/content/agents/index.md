+++
title = "For coding agents"
description = "The rules, the places code goes, recipes for common changes, the commands that verify one, and the mistakes that cost time: for agents building a service with jenny."
+++

This page is for coding agents, and the people directing them, building a service
**with** jenny: a project `cargo jenny new` generated. (Working on jenny itself is
another matter: the repository's `CLAUDE.md` covers it.) It condenses what a person
picks up from the [architecture decisions](https://github.com/sashakm/jenny/tree/main/docs/adr)
into rules to follow. The whole site is also one markdown file,
[`llms-full.txt`](https://sashakm.github.io/jenny/llms-full.txt), with an index at
[`llms.txt`](https://sashakm.github.io/jenny/llms.txt).

A project can carry the short version of this page: `cargo jenny new --agents` (or
`cargo jenny add agents` in an existing project) writes an `AGENTS.md` for its features
and a `CLAUDE.md` that imports it. Neither is written unless asked for.

## The one rule

**Dependencies point inward.** The domain depends on nothing external; infrastructure
depends on the domain, never the reverse. In a generated project, that is a rule per
directory:

| Directory | May use | Never uses |
|---|---|---|
| `src/domain/` | jenny's domain types (`Aggregate`, `DomainError`, `Store`, `Context`), serde, std | `axum`, `sqlx`, NATS, `application/`, `adapter/` |
| `src/application/` | the domain, its ports, `Events`, `Context` | HTTP types, SQL, a concrete store |
| `src/adapter/inbound/` | the use cases, DTOs, jenny's REST and gRPC types | a store directly, business rules |
| `src/adapter/outbound/` | the domain's ports, which it implements, and any infrastructure crate | the use cases, inbound adapters |
| `src/lib.rs` | everything: it is the composition root, `build` | nothing is hidden from it, and nothing else wires |

There is no dependency-injection container and no error-code catalogue: both were
considered and rejected. If something is not wired in `build`, it does not exist.

## Where code goes

| You are adding | It goes in |
|---|---|
| a rule an aggregate keeps (a bound, a state transition, a conflict) | a method of the aggregate, `src/domain/model/<name>.rs` |
| a value with an invariant (a name, an amount, an email) | a value object beside the aggregate: a newtype whose constructor refuses a bad value |
| what happened, for others to react to | an event struct in `src/domain/event/`, returned by the aggregate's method |
| a question no `Store` answers (a graph, a report, a search) | a port of the domain's own in `src/domain/port/`, implemented in `src/adapter/outbound/` |
| a use case | a method of the resource's use-case struct in `src/application/` |
| the format of a request (lengths, required fields) | the DTO, with `#[dto(…)]`, in `src/adapter/inbound/rest/` |
| turning a request into domain types | `TryFrom<Dto> for Command`, beside the DTO |
| a check that depends on the data (an owner, a state) | the use case, with `cx.authorize(…)` after loading |
| who may call which route | a Cedar policy, never Rust |
| a reaction to an event | a handler function, registered in `build` |
| something on a clock | a `Task` in `src/adapter/inbound/`, scheduled in `build` |
| a setting of the service's own | `applications.<name>` in `config.yaml`, a struct in `src/lib.rs` |
| choosing a store, a bus, an object store | `build` in `src/lib.rs`, and nowhere else |

## Recipes

### Add a resource

```sh
cargo jenny add resource order
```

It writes the aggregate, its event, its store port, the use cases, the REST routes (and
in a `grpc` project the gRPC service) and their tests, declares the modules, and prints
the lines to add to `build`. It never edits `src/lib.rs`: paste the printed wiring there,
then run `just test`.

### Add a field and a rule

1. Add the field to the aggregate. Give it `#[serde(default)]` (or an
   `Option`) so aggregates stored before the change still load.
2. If the field has an invariant, make it a value object: a newtype with a `new` that
   returns `DomainResult<Self>`, `#[serde(try_from = "…", into = "…")]` so a stored
   value goes through the same constructor, and the field private.
3. Put the rule in the aggregate's method that changes the field. It returns
   `DomainError::invalid(…)` for bad input, `DomainError::conflict(…)` for a state that
   forbids the change.
4. Carry the field through the command (`src/application/`), the request and response
   DTOs, and the `TryFrom`. A DTO's `#[dto(max_len = …)]` states a bound for clients; the
   value object's constructor is the one that holds.
5. To list, sort or filter by it, add it to the store's `queryable([…])` allowlist in
   `build`.

[Your first service](@/tutorials/first-service.md#7-add-a-field) does exactly this, step by step.

### Raise an event with the write

The aggregate's method returns the event; the use case hands it to the write:

{{ <code path="examples/basic/application/item.rs" from="        let (entity, created) = Item::create(cmd.name);" to="            .await?;" /> }}

For a change, `self.store.change(&id, |a| a.rename(name)).raising(&self.events, cx)`.
Never `change(…).await` followed by `events.publish(…)`: only a write that carries its
events lets a Postgres store with an outbox commit both in one transaction. A method
that changes state without raising an event uses `change(…)` alone.

### Handle an event

A handler is an async function of the event's payload type and a `Context`, returning
`DomainResult<()>`. Register it in `build`:

```rust
let namespace = server.namespace();
server.handle(&format!("{namespace}.order.placed"), on_order_placed)?;
```

It runs as the service's own principal, `System[<service>/events]`. To react to events
from NATS JetStream, durably and with dead letters, use a `MessagingAdapter` (see
[the helpdesk's consumer](@/tutorials/helpdesk/04-consumer.md)). A handler that cannot
answer now returns `DomainError::unavailable(…)`, which is retried; it never sleeps or
retries itself.

### Switch a store to Postgres or NATS key-value

The use cases hold an `Arc` of the store port and cannot tell stores apart, so only
`build` changes. With the `persistence` feature and `persistence.postgres.url` set:

```rust
let items: Arc<ItemStore> = match server.postgres()? {
    Some(postgres) => Arc::new(postgres.documents::<Item>().queryable(ITEM_QUERYABLE)),
    None => Arc::new(Memory::<Item>::new().queryable(ITEM_QUERYABLE)),
};
```

With the `messaging` feature and `messaging.nats.url`, `server.nats()` gives a
`nats.kv::<Item>().queryable(…)` instead. The runtime creates tables and buckets before
it serves. `postgres.table::<A>("name")` maps a table of your own, a column per field
([stores](@/tutorials/helpdesk/02-stores.md)). Keep the `Memory` arm: the tests use it.

### Add a Cedar policy

Authorization is Cedar, configured under `security.policies` (`files`, an optional
`schema`, `reload`; `server.policies()` is the authorizer), and applied after the routes
are mounted:
`rest.layer(Authorization::new(authorizer)).layer(Authentication::required(authenticator))`,
authentication last so that it runs first. The gate asks about the HTTP method on the matched route
template, inside `Resource::"urn:<adapter>:<routes>"` inside `Adapter::"urn:<adapter>"`:

```text
permit (principal in Role::"Writer", action in [Action::"POST", Action::"PUT"],
        resource in Resource::"urn:my-notes:notes");
```

A rule that depends on the data is asked in the use case, once the aggregate is loaded:
`cx.authorize(&AccessRequest::new("archive", Resource::new("Note", note.id())…))`. With
a schema, a new action or attribute must be declared there, or the set does not load.
Compare ids only with `principal is User`. See [authorization](@/features/authorization.md)
and [scopes and policies](@/tutorials/helpdesk/06-scopes-and-policies.md).

### Add a scheduled task

Implement `jenny::task::Task` (with `#[async_trait]`, `async fn execute(&self, cx:
&Context) -> anyhow::Result<()>`) in `src/adapter/inbound/`, calling a use case, and
schedule it in `build`:

```rust
let server = server.schedule(ScheduledTask::new("cancel-unpaid", task, "0 * * * * * *")?);
```

The schedule is a seven-field cron, seconds first. The task runs as
`System[<service>/tasks]`. With more than one replica, set `tasks.lease` so each slot
runs once ([tasks](@/features/tasks.md), [the SLA task](@/tutorials/helpdesk/08-sla-task.md)).

### Add configuration

The runtime reads its own top-level sections; everything under `applications.<name>`
is the service's, passed through untouched. Add the key to `config.yaml`, a field to the
`Config` struct in `src/lib.rs` (with a default), and read it in `build` with
`server.context().app_section("<name>")`. Any value can be overridden by an environment
variable: `JENNY__APPLICATIONS__<NAME>__<KEY>` (set it with `env` when the name has a
dash, which no shell variable may). The [configuration guide](@/configuration/_index.md)
says how configuration is layered and lists every key the runtime reads.

## Before calling a change done

The project's `justfile` holds the checks; run them, and read their output:

| Run | It does |
|---|---|
| `just fmt` | `cargo fmt --all` |
| `just check` | `cargo clippy --all-targets -- -D warnings` and `cargo fmt --all --check` |
| `just test` | `cargo test`: the unit tests, and the end-to-end tests that boot the real `build` |
| `cargo jenny proto` | with `grpc`, after changing a DTO or a gRPC service: rewrites `proto/`, which is committed; `--check` fails on a stale file or a change that breaks clients |

`just` alone runs `check` and `test`; both must pass. The tests run in memory, so they
need no database. To try the service by hand, `just run` serves `http://localhost:8000`;
`just up` starts the development dependencies, and `just run-postgres`, `run-nats` or
`run-objects` run against them, as the project's features have them.

## Mistakes that cost time

- **Publishing after the write.** `change(…).await` then `events.publish(…)` loses the
  event if the process dies between them, and an outbox cannot help. Use `.raising(…)`.
- **A value object with a public field, or a derived `Deserialize`.** Either lets a
  value that breaks the invariant in, the second from storage. Construct through `new`,
  deserialise through `try_from`.
- **SQL built from a client's filter.** A hand-written Postgres port turns a `Criteria`
  into SQL only through `SqlCriteria` with a `Columns` allowlist: identifiers come from
  the list, values are bound parameters. Never format either into a query. Cypher, the
  same: static queries, values through `bind`.
- **Authorizing by path.** Never match request paths in Rust or in a policy: the gate
  asks about the route template inside its resource, and policies name those.
- **Trusting `Memory` to keep a Rust value.** `Memory` stores the JSON a database would,
  so whatever does not round-trip through serde is lost or fails to load, in a unit test
  rather than in staging. A failing load there is a bug in the aggregate, not the store.
- **Layering before mounting.** `rest.layer(…)` wraps only the routes mounted before it:
  mount every route, then layer `Authorization`, then `Authentication`.
- **A second copy of a framework crate.** A direct dependency on `axum`, `utoipa` or
  `sqlx` must be on jenny's major; otherwise its traits stop matching.
- **Editing generated wiring elsewhere.** `add resource` prints its wiring for a reason:
  `build` is the one file that shows the whole graph, so keep it the only one.

## Read next

- [Your first service](@/tutorials/first-service.md): a generated project, a rule and a
  field changed, in fifteen minutes.
- [A multi-tenant helpdesk](@/tutorials/helpdesk/_index.md): Postgres, the outbox,
  JetStream, object storage, scopes, Cedar and signed keys, one chapter each.
- [Configuration](@/configuration/_index.md): what the runtime reads.
- [Features](@/features/_index.md), and the [API docs](https://docs.rs/jenny/latest/jenny/).
