+++
title = "6. Tenants and teams: scopes and Cedar policies"
description = "Tenants and teams are stored scopes, a ticket is asked about inside its team, and a handful of policies over memberships decide who sees what."
weight = 60
+++

"An agent reads the tickets of their teams, a tenant admin everything in the tenant,
nobody across tenants." That sentence is the helpdesk's whole security model, and it is
the part most often built badly: as `WHERE tenant_id = ?` sprinkled through queries,
or as path patterns in a gateway. The helpdesk keeps no org chart and matches no paths.

## Tenants and teams are scopes

A tenant is a root scope (`acme`), a team a scope nested in it (`acme.support`), and
people are members of scopes. A tenant's admins are the members of one more scope,
`acme.admins`. Operators create them at runtime through jenny's `/j/scopes` endpoints;
they are stored in Postgres beside the tickets ([chapter 2](@/tutorials/helpdesk/02-stores.md)).

To Cedar, a member of a scope is `in` it, and in every scope above it: an agent of
`acme.support` is `in Scope::"acme"` too. The schema says so:

{{ <code path="examples/helpdesk/policies/schema.cedarschema" anchor="principals" /> }}

## The one line not to forget

Every use case asks Cedar about its resource *inside its team's scope*. This is the
function that builds that resource:

{{ <code path="examples/helpdesk/application/access.rs" anchor="resource" /> }}

`within(Scope team)` puts the ticket in its team, and jenny adds the tenant above it from
the stored scopes. The attributes name the team, the tenant and the admin scope as
entities, so a policy can say "the caller is in *this* ticket's tenant" without naming
one. They are read from the stored scopes on every request, never from the request, so
nobody borrows another team's rights by naming it.

{{ <code path="examples/helpdesk/application/access.rs" anchor="authorize" /> }}

For an existing ticket, the team is the one the store says. A ticket is found before it
is authorized, so an id that names no ticket answers `404` to anyone, and one that does
answers `403` to whom it is not for.

## The policies

{{ <code path="examples/helpdesk/policies/helpdesk.cedar" anchor="policies" /> }}

No policy names a tenant or a team, so one created at runtime is covered at once. The
`forbid` is the ceiling: whatever a `permit` grants or a token's roles say, nobody
reaches across tenants. Being an admin is a membership the operator grants per tenant,
not a role a token carries: an agent whose identity provider says `TenantAdmin` is no
admin of anything.

The test walks through it, person by person:

{{ <code path="examples/helpdesk/example_test.rs" anchor="who_sees_what" /> }}

## Why there is no route gate

jenny's REST adapter can ask Cedar about every route before the handler runs. The
helpdesk does not use that: the route template (`/api/tickets/{id}`) is in no team, and
a key held to a tenant ([chapter 7](@/tutorials/helpdesk/07-authentication.md)) would
be refused on every route. The use cases ask about the ticket itself, and the adapter
hands them the authorizer to ask with. Authentication still guards every route.

## Loaded, validated, reloaded

The policies are files, validated against the schema in strict mode, so a policy that
names an undeclared action or attribute does not load. They are looked at again every
ten seconds, and the last good set is kept when a new one does not load. Scopes are
re-read on an interval; past `max_staleness`, nothing is allowed (`503` with
`Retry-After`) rather than something stale:

{{ <code path="examples/helpdesk/config.yaml" anchor="policies" /> }}

Go deeper: [authorization](@/features/authorization.md),
[ADR-011](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-011-cedar-authorization.md),
[ADR-025](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-025-scopes-and-delegated-policies.md).
