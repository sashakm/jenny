+++
title = "Authorization"
description = "Cedar policies at the gate and in the use case, reloaded live, with stored scopes and delegation."
weight = 80
+++

The `Authorizer` port asks one question: *may this principal do this action on this
resource?* jenny answers it with [Cedar](https://www.cedarpolicy.com) policies. The
gate asks about the matched route template inside its resource, never a path pattern,
for every REST request and gRPC call. A rule that depends on the data is asked by the
use case once the aggregate is loaded, so it holds on every transport.

```text
permit (principal in Role::"Dispatch", action in Action::"read",
        resource in Resource::"urn:shop:orders");

permit (principal is User, action == Action::"archive", resource is Note)
  when { resource.owner == principal.id };
```

```rust
cx.authorize(&AccessRequest::new("archive",
    Resource::new("Note", note.id()).with_attribute("owner", note.owner()))).await?;
```

Policies are validated against a schema at startup and reloaded while the service runs;
a set that does not load leaves the last good one in place. **Scopes** group resources
and principals in a stored tree (tenants, departments, teams) that Cedar sees as entity
parents. **Delegation** lets an admin mark a template `@delegable`, and a delegate link
it within their scope without writing Cedar or granting more than it says. Nothing that
cannot be evaluated is ever allowed.

## Go deeper

- API docs: [`CedarAuthorizer`](https://docs.rs/jenny-security/latest/jenny_security/struct.CedarAuthorizer.html),
  [`Authorizer`](https://docs.rs/jenny/latest/jenny/port/outbound/trait.Authorizer.html),
  [`jenny::scopes`](https://docs.rs/jenny/latest/jenny/scopes/index.html),
  [`jenny::delegation`](https://docs.rs/jenny/latest/jenny/delegation/index.html)
- Decisions: [ADR-011 Cedar authorization](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-011-cedar-authorization.md),
  [ADR-025 scopes and delegated policies](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-025-scopes-and-delegated-policies.md)
- Example: [`scoped-policies`](https://github.com/sashakm/jenny/tree/main/examples/scoped-policies),
  whose README is the guide to scopes, memberships and delegation
