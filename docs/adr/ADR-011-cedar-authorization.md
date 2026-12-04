# ADR-011: Cedar Authorization

**Status:** Accepted
**Date:** 2026-11-18

## Context

`jenny-security` used to ship its own RBAC: resources were glob patterns over concrete
request paths, roles mapped HTTP methods to those patterns, and `inheritedRoles` merged
one role into another. It had three structural problems that were not fixable by
patching:

- **Globs over paths over-grant.** `glob`'s `*` matches `/`, so `/api/orders/*[0-9]`
  also matched `/api/orders/x/payments/9`, and `/api/orders*` matched
  `/api/orders-admin/users`. Any pattern language over concrete paths has this risk,
  because the path is attacker-chosen text.
- **It failed open on configuration mistakes.** A pattern that did not compile or a
  rule naming an unknown resource was silently dropped, and inheritance was resolved in
  one order-dependent pass, so a role inheriting from an inheriting role could miss
  permissions or keep stale ones.
- **It could only answer the coarse question.** The `Authorizer` port took
  `(principal, action: &str, resource: &str)`, which is enough for "may this caller
  `POST` here", but not for "may this caller archive *this* note". That question was left
  to hand-written domain code with no shared vocabulary.

Writing a better rule language would have meant owning a policy engine. Cedar is one: a
small, analysable language with a Rust implementation, default-deny, `forbid` overriding
`permit`, entity hierarchies, attribute conditions, and schema validation of policies.

## Decision

### The port speaks the principal/action/resource/context shape, not Cedar

```rust,ignore
pub trait Authorizer: Send + Sync + 'static {
    async fn authorize(&self, principal: &Principal, request: &AccessRequest)
        -> Result<(), AuthorizationError>;
}

AccessRequest::new("archive", Resource::new("Note", 42).with_attribute("owner", "u-7"))
    .with_context("reason", "cleanup");
```

`AccessRequest` and `Resource` live in `jenny_core::port::outbound`. A `Resource` has a
kind, an id, parents (`within`) and JSON attributes; the request adds an action and a
context map. Every policy engine has this shape, so the domain can ask without importing
one. Exposing `cedar_policy` types from the port was rejected: it would put an
infrastructure crate into `jenny-core`, which ADR-001 forbids.

### One port for the coarse and the fine-grained question

`jenny-rest`'s `Authorization` layer asks the coarse question for every request and, on
success, attaches the authorizer to the request so that `Ctx` puts it into the
`Context`. A use case asks the fine-grained one after loading the data:

```rust,ignore
cx.authorize(&AccessRequest::new("archive", Resource::new("Note", note.id())
    .with_attribute("owner", note.owner()))).await?;
```

`Context::authorize` fails closed: no principal is `Unauthenticated`, a denial is
`Forbidden`, an authorizer that cannot decide now is `Unavailable` (#99), and no attached
authorizer is `Internal`, because a use case that asks must
never get "allowed" by omission. Other driving adapters attach one with
`Context::with_authorizer`. The ADR-001 split still holds: data-dependent rules are
asked by the domain. What changed is that they are written as policies, next to the
endpoint rules, instead of as `if` statements.

### The HTTP gate asks about route templates in a URN tree

For `GET /api/orders/2341` on `Routes::new("orders")`, mounted on
`RestAdapter::new("shop")`:

| | |
|---|---|
| action | `Action::"GET"` |
| resource | `Route::"/api/orders/{id}"` in `Resource::"urn:shop:orders"` in `Adapter::"urn:shop"` |
| context | `{ "path": "/api/orders/2341" }` |

The resource is the matched **template** (axum's `MatchedPath`), never the concrete
path, so a rule is an exact match or an `in` over the hierarchy jenny already has: the
URNs from ADR-005. That removes pattern matching from authorization entirely. Using the
concrete path with Cedar's `like` was considered and rejected, because `like`'s `*` also
crosses `/`, which is the original bug.

`Routes` stamps its URN from a layer *inside* any layer applied to the adapter, so the
authorization layer could not see it. `RestAdapter::into_router` therefore installs a
`RouteTable` (template → resource URN) as the outermost layer of the adapter.

A request without a principal is answered 401 rather than 403: "may an unknown caller do
this" has no useful answer, and the client's remedy is to authenticate.

The gRPC gate (ADR-021, Decisions 9) asks the same way about a declared method:
`Action::"/notes.v1.Notes/Get"` on `GrpcService::"notes.v1.Notes"` in the same
`Resource` and `Adapter` URNs, so `resource in Resource::"urn:…"` covers both protocols.
Its entity type and actions are merged into a service's schema by `jenny-server`
(`CedarAuthorizer::add_schema_fragment`).

### `CedarAuthorizer` maps the request onto Cedar entities

| Cedar | Built from |
|---|---|
| `principal` | `User::"<id>"`, or `System::"<service>/<component>"` for the service itself (a system principal, ADR-033), or `Certificate::"<id>"` for a caller that authenticated with a client certificate (ADR-023, Decisions 4), member of `Role::"<r>"` for each of `Principal::roles()`, and with stored scopes of its scopes and every scope above them; attributes are the claims plus `id` |
| `action` | `Action::"<action>"` |
| `resource` | `<kind>::"<id>"`, member of its parents, with its attributes; with stored scopes, its `Scope` parents completed with their stored ancestors |
| `context` | the request's context |

`in_namespace("Shop")` qualifies all of them (`Shop::User`). Static entities (a role
hierarchy, action groups) are loaded with the policies in Cedar's JSON format (once for a
static authorizer, on every reload from a `PolicySource`) and win over a
request-contributed entity with the same uid, which is what replaces `inheritedRoles`:
`Role::"CustomerSupport"` declared in `Role::"Dispatch"` keeps that membership whoever
holds it.

### A schema is optional but changes three things

`with_schema` validates every policy in strict mode at startup, and on every reload, so a misspelled entity
type or attribute fails the deployment instead of silently never matching. From then on
requests, contexts and entities are checked against it, and the principal carries only
the claims the schema declares for its type (`User`, `System` or `Certificate`). Copying every claim would make each request
fail schema conformance on the first undeclared one. A schema is not required, because
a service starting with five policies should not need to write one first.
`docs/data/cedar/http.cedarschema` describes what the HTTP gate sends.

Without a schema, attribute values are converted literally: a JSON object becomes a
record, never an entity reference, and values Cedar has no type for (null, fractions)
are dropped.

### Restricted credentials

A principal whose credential is restricted to scopes or actions, as a scoped signed API
key is (ADR-023), is held to them by a policy set of jenny's own, evaluated before the
service's, without its schema, over the request's entities, with a context holding only
`credential`. A forbid there denies whatever the service's policies say, and a failure to
evaluate it denies too. Principals without a restricted credential are not affected.

### Failures deny

Nothing that cannot be evaluated is allowed. Anything that keeps a request from being
evaluated for good (an unrepresentable id, a request the schema rejects) denies and logs
at `error`; a transient inability to decide (stored scopes or policies that are stale
or not loaded yet) is refused as unavailable instead (503, retry; see the note below),
never allowed. Cedar skips a policy whose evaluation
errors. For a `permit` that only withholds a grant, but a skipped `forbid` grants more
than the policies say, so `CedarAuthorizer` denies whenever a `forbid` errored. Policy
templates are accepted and validated like policies, and match nothing until something
links them (ADR-025).

*Note (#99):* the port's error has two cases since, mirroring `AuthenticationError`:
`AuthorizationError::Denied` (403, `PERMISSION_DENIED`) and
`AuthorizationError::Unavailable { reason, retry_after }` (503 with `Retry-After`,
`UNAVAILABLE`, a delayed redelivery for a JetStream event, and since #122 a retry after
`retry_after` on the in-process bus, up to `max_deliver` calls; through
`DomainError::Unavailable`). Both fail closed; the second only says that asking again
may succeed. `CedarAuthorizer` answers it for what a later load fixes, and nothing
else: stored scopes that are stale or not loaded yet (`retry_after` = their
`refresh_interval`, ADR-025), and a policy source that has not loaded yet (the reload
interval). The failures above are configuration faults that retrying does not fix, so
they stay denials.

### Policies reload without a restart

Since ADR-025 (#44), everything one evaluation needs (the policy set with its templates,
the schema, the static entities, the namespace) is one immutable snapshot that
`CedarAuthorizer` swaps atomically, so a request sees the old set or the new one, never
a mix. Built from a `PolicySource` (`PolicyFiles`, or jenny-server's
`security.policies`), it loads at startup, where a failure stops the service, and then
polls: a changed set that parses and validates replaces the snapshot, one that does not
is logged at `error` and the last good one stays. The builders (`new`, `from_path`,
`with_schema`, `with_entities`) still make a static authorizer that never reloads.

### Stored scopes are entity parents

Since ADR-025 (#45), `CedarAuthorizer::with_scopes` attaches a `Scopes` port, and the
snapshot also holds every stored scope and membership. Each `Scope` among a request's
resource ancestors (from the request or a static entity) gets its stored parents, the
principal becomes a member of its stored scopes, and every scope above them is added, so
`in Scope::"…"` is transitive across the stored hierarchy. Static entities still win on a
uid clash. They are re-read on an interval and after every write in the replica; past
`max_staleness` without a successful read no request is allowed, as nothing that
cannot be evaluated is; since #99 each is answered unavailable (503 with `Retry-After`)
rather than denied (see *Failures deny*).

Since #46, the policy set in a snapshot is the static policies and templates plus every
stored link of a `@delegable` template that is still valid, rebuilt whenever the policies
reload or the scopes and links change. A delegable template must be a `permit` whose
head constrains `resource in ?resource`, so a link can only add a grant within a scope,
and an admin's `forbid` still wins over it.

### The service itself is `System`, not a `User`

A scheduled task or an inbound event handler runs as a system principal (ADR-033). The
principal's kind, not its id, picks the entity type, so `System::"my-notes/tasks"` can be
granted what the cleanup needs and no token, whatever its `sub`, is ever that entity.
System principals hold the roles in `system.roles`; with a schema, `System` must be
declared for them to be authorized.

## Consequences

- No pattern language over attacker-controlled paths remains anywhere in authorization.
- Endpoint rules and data rules are written in one language, reviewed together, and
  validated against one schema.
- Policies are named by their `@id` annotation, or `<file>#<n>`, in logs.
- A service needs to know Cedar. The reference schema and `docs/data/cedar/shop.cedar`
  are the starting point, and `jenny-rest/tests/cedar_test.rs` runs them end to end.
- `jenny-security` depends on `cedar-policy` (MSRV 1.89, below the workspace's 1.94).
- Static entities and policies reload with the files they come from (`security.policies`);
  an authorizer built without a source loads them once.

## Not built yet

- Entity references as resource attributes (`resource.owner == principal`), which would
  need a way to mark an attribute as a reference in the engine-neutral `Resource`.
- Anonymous principals, so a policy could grant an endpoint to unauthenticated callers;
  public routes currently skip the `Authorization` layer instead.
