# ADR-025: Resource Scopes and Delegated Policies

**Status:** Accepted — implemented: policy reload (#44), scopes and memberships (#45), delegation through templates (#46) and merging scopes (#47); free-form delegated policies are deferred
**Date:** 2026-11-20 (accepted 2026-12-01)

## Context

Users want to organise themselves, admins want policies finer than roles, and API keys
should be restricted to part of what their owner may do (ADR-023). Both point
to scopes: groupings of resources and principals that can be nested (a team inside a
department), associated (one resource in several), and merged. Delegation follows from
them. A user holding a role in a scope may contribute a Cedar policy or attribute
configuration (ADR-024) that applies within it.

What existed when this ADR was written (ADR-011; #44 has since made policies, templates
and static entities reload, and templates load):

- Cedar entities come from the request: the resource with its parents, and the principal
  with its roles.
- Static entities, such as a role hierarchy, are loaded once at startup.
- Policies are read from files at startup and never reloaded.
- Policy templates are refused at load, because nothing links them.

## Decision

### Scopes are Cedar entities with parents

A scope is a `Scope::"<id>"` entity whose parents are the scopes enclosing it. A resource
or principal belongs to a scope by having it as a parent. Cedar's `in` is transitive, so
`resource in Scope::"acme"` covers everything nested under `acme`. An entity may have
several parents, so a scope can be associated with more than one; the hierarchy must
stay acyclic, and the store refuses a cycle. A root scope, one without parents, is a
tenant; there is no separate tenant concept.

Scopes and memberships are aggregates on jenny's stores, behind a `Scopes` port. As
built (#45): `Scope` and `Membership` in `jenny_core::domain::scope`, `Scopes` and
`StoreScopes` in `jenny_core::port`, the `ScopeAdmin` use cases in `jenny_core::scopes`,
the snapshot in `CedarAuthorizer::with_scopes`, and `security.scopes` with the `scopes`
endpoint group in jenny-server. Three details were settled while building it:

- A membership is keyed by the principal's kind as well as its id (`user.<id>`,
  `system.<id>`, `certificate.<id>`, or `user=<hex>`, `system=<hex>`, `certificate=<hex>`
  where the id is not key-safe), so no user id can claim a system principal's
  memberships (ADR-033), and any principal id is a NATS key. A machine certificate is
  the member `certificate.<id>`, never the user of its id (`Member::of` reads the
  principal's kind, `PrincipalKind::Certificate` since #128; ADR-023 Decisions 5, #125),
  while a user's certificate from a listed CA is the member `user.<id>` (Decisions 6).
- Adding or removing a parent asks `"update-scope"` on that parent as well as on the
  scope: it moves the scope's members into or out of the parent, and its resources out
  from under the parent's `forbid`s. Reading a scope asks `"read-scope"`.
- `scope.deleted` goes with the deletion through `Store::remove_raising` (ADR-016).

Two things were listed as needed first:

- entities and policies that reload without a restart, which ADR-011 listed as not built;
  this series built it first (#44);
- per-request entity slicing (loading the ancestors of this request's principal and
  resource). It is not a prerequisite: each replica holds every scope and membership in
  an in-memory snapshot, and slicing comes when there are too many to hold.

Scoped API keys (ADR-023) keep working without a store of scopes: a key names its
scopes, and the request (or a static entity) supplies the resource's parents. With a
store, the snapshot completes those parents with their stored ancestors.

Merging scope A into B re-parents A's members and children onto B, removes A, and
raises an event. The policies that named A would then match nothing, and rewriting them
was rejected: re-pointing a policy or link from A to B could grant A's grantees B's
resources. So the merge is refused while anything names A. "The union of A's and B's
policies" is never what a merge means, as it could grant B's members what only A's had.
A scoped key (ADR-023) that names A then covers only resources that still name A
themselves; it never covers more than before. Resources say which scope they are in
(`Resource::within`), so data that names A is the service's to migrate, for example on
the merge's event.

As built (#47): `ScopeAdmin::merge` in `jenny_core::scopes`, asking `"merge-scope"` on
both scopes, the `ScopesMerged` event (`scope.merged`), the `ScopePolicies` port that
`CedarAuthorizer` implements from Cedar's entity literals (`Policy::entity_literals`, a
template through a throwaway link, and a link's slot values; never the text), and
`POST <framework_path>/scopes/{id}/merge`. Details settled while building it:

- Each child's re-parenting and each membership's move is a versioned save raising its
  own `scope.parent_*` or `scope.member_*` event; A is removed last, with
  `scope.merged`, through `Store::remove_raising` (which #45 added). So the merge event
  goes with the write that completes the merge, once, however often an interrupted
  merge is run again; its lists hold what that run moved.
- A concurrent write to what a merge moves, or to A, fails it with a conflict, and so
  does a child, member or link that joined A before the merge's last check, which also
  repeats the policy refusals. Running it again completes it. As with deleting a scope,
  a child or member added to A between that check and the removal is left in a scope
  that no longer exists.
- The policies checked are those in force in the merging replica's authorizer. The
  rule reads which scopes a policy names, not whether a reference is negated, so a
  `permit … unless { resource in Scope::"P" }` with P above A can grant A's subtree
  once it leaves P, and a `forbid … unless { … in Scope::"B" }` on an ancestor stops
  covering it. Telling the two apart would need the polarity of each reference; it is
  not built, and the rustdoc says to review such policies before a merge.
- Without the `ScopePolicies` port, `merge` does not run, rather than skip the policy
  checks.

### Delegation through Cedar templates

A Cedar template has slots, `?principal` and `?resource`. An admin writes the template,
saying what may be granted. A delegate links it, saying to whom and on which scope.
Linking needs no Cedar knowledge and cannot grant more than the template does. jenny
accepts templates (since #44) and keeps the links as `PolicyLink`
aggregates on a store. Only a `permit` annotated `@delegable` whose head constrains
`resource in ?resource` can be linked by a delegate.

As built (#46): `PolicyLink` in `jenny_core::domain::policy_link`, `PolicyLinks`,
`StorePolicyLinks` and `DelegableTemplates` in `jenny_core::port`, the `Delegation` use
cases in `jenny_core::delegation`, the delegable check and the linking in
`CedarAuthorizer` (`with_policy_links`), and the link routes under
`<framework_path>/scopes/{id}/links` in jenny-server. Details settled while building it:

- The check is on Cedar's head constraints. `resource is T in ?resource` counts as
  `resource in ?resource`, since it only narrows further. `@delegable` takes no value,
  and a static policy annotated with it fails the load too.
- A link's `?principal` is a user, a system principal, a client certificate
  (`Certificate::"<id>"`, #125) or a scope (every member of it). A link records the
  member that created it, by kind: a certificate is never recorded as the user of its id.
  `@description`, if present, is shown to delegates with the template's text.
- A link's id (`link-<hex>`) is its Cedar policy id. Links are read with the scopes, in
  the same refresh, so one stale bound covers both.
- A scope that a link names (as its scope, `?resource` or `?principal`) cannot be
  deleted (`ScopeAdmin::with_policy_links`): left behind, the link would grant again in
  a scope created later with the same id.
- `max_links_per_scope` is read before the write, so concurrent links can exceed it by a
  few; it bounds the snapshot's size, not access.
- Besides the reasons in *Decisions* 5, a link is also left out when its `?resource` is
  no longer nested in its scope, when the slot it fills no longer matches the template,
  and, with a schema, when it does not validate. Each link is checked on its own and
  logged once at `warn`.

### Free-form policies are deferred

A delegate's own Cedar policy is not built in this series. If a use case needs what a
template cannot express, it gets its own planning, and would be accepted only if all of
these hold:

1. It parses and validates in strict mode against the schema.
2. Its head constrains the resource to the delegate's scope (`resource in
   Scope::"theirs"`). Cedar exposes a policy's head constraints, so this is a syntactic
   check. Its `when` conditions can only narrow what the head allows, never widen it.
3. Its principals are limited too, as links' grantees are by default (*Decisions*, 5).
4. It stays within limits on size and number.

Admins' `forbid` policies are the ceiling. In Cedar a `forbid` overrides any `permit`, so
no delegated policy or linked template reaches past them. Every addition, change and
removal raises an event, so there is an audit trail.

### Where policies live

Policies, templates, the schema and static entities come from a `PolicySource` in
`jenny-security` (files, `PolicyFiles`, as today); it lives there rather than in
`jenny_core::port` because it carries Cedar text (ADR-001). Links come from a store. The
authorizer swaps its snapshot (policy set, schema, entities, scopes) atomically when they
change. A set that fails validation is not applied, and the last good one stays, as the
API-key store does with a file it cannot read.

### Templates first, free-form policies last

Delegated free-form Cedar is the riskiest item on the roadmap, because policies are code
and a mistake in one grants access. Templates cover most delegation with almost none of
that risk. So scopes and templates are built first, and free-form policies only when a
use case needs what a template cannot express.

## Decisions

The questions this ADR left open, as answered on acceptance:

1. **What is built.** Policies that reload without a restart (#44), scopes and
   memberships (#45), delegation through Cedar templates (#46), and merging scopes
   (#47). Free-form delegated Cedar policies are not built. They wait for a use case that
   a template cannot express, and get their own planning then.
2. **Tenancy.** A root scope (one without parents) is a tenant. There is no separate
   tenant concept, and this series isolates tenants only as far as the policies say.
3. **Delegation is authorized by Cedar.** jenny has no built-in notion of "holds a role
   in a scope". Linking, unlinking and listing links are Cedar actions on the scope:
   `Action::"link-policy"`, `"unlink-policy"` and `"read-policy-links"` on
   `Scope::"<id>"`. The service's policies say who may do them. Managing scopes,
   members and merges are Cedar actions on the scope too (#45, #47).
4. **Templates.** Admins write templates in the policy files. A template can be
   delegated only if it is a `permit`, carries the `@delegable` annotation, and
   constrains its head with `resource in ?resource`. A delegable template that breaks
   these rules fails the load. Templates without `@delegable` can only be linked by the
   service's own code (not built: #46 links only delegable templates, and the
   authorizer leaves out a stored link to any other).
5. **Grantees.** A link's `?resource` is the delegate's scope or one nested in it. By
   default its `?principal` must be a member of that scope (directly or through a nested
   scope), or a scope nested in it. A scope configured with `open_grants: true` lets
   delegates grant to any principal. A link whose principal has stopped being a member
   is no longer applied (it is dropped when the policy set is rebuilt).
6. **Who reads what.** A delegate who may `"read-policy-links"` on a scope sees that
   scope's links and the text of the delegable templates. Never the admins' other
   policies, including their `forbid`s, so a delegate does not learn what is guarded.
7. **Merging.** Merging A into B re-parents A's members and child scopes onto B, removes
   A and raises an event. It is refused while any link names A, while any policy or
   template in the policy files names `Scope::"A"`, and when B is nested inside A. It
   is also refused while a `forbid` names an ancestor of A that is neither B nor an
   ancestor of B: A's subtree (its child scopes, and resources that still name A) leaves
   A's former ancestors, and that `forbid` would silently stop covering it. `permit`s on
   those ancestors do not block a merge, since losing them only takes access away.
   Nothing is rewritten automatically, because re-pointing a link from A to B could
   grant access to B's resources.
8. **Storage and freshness.** Scopes, memberships and links are aggregates on a `Store`
   (Memory, Postgres or NATS KV). Each replica holds a full in-memory snapshot. The
   snapshot is swapped atomically after a write in that replica, and re-read on
   `refresh_interval` (default 10 s). Past `max_staleness` (default 5 min, the name
   ADR-023's revocation list uses) without a successful refresh, no authorization
   allows anything and readiness reports the snapshot as stale. Failing closed is required, because dropping scope data would also stop
   admins' `forbid … resource in Scope::…` policies from matching. Unlike ADR-023's
   revocation list (`on_stale`), it is not configurable.
   *Note (#99):* as first built, such a request was a 403, final to a client and
   indistinguishable from a refusal in the access logs. It is now
   `AuthorizationError::Unavailable` with the `refresh_interval` as `retry_after`: 503
   with `Retry-After` over HTTP (the `Authorization` layer, use cases through `Problem`,
   jenny-server's `keys`, `profile` and `scopes` endpoints), `UNAVAILABLE` over gRPC, a
   JetStream delivery nak'd with that delay and never dead-lettered for it (its delivery
   count still grows, ADR-006; a bus handler is retried since #122, up to
   `max_deliver` calls), and a
   scheduled run recorded with the outcome `unavailable`. It is still counted in
   `jenny.authz.denials` as `jenny::scopes-stale` (ADR-026), since nothing was allowed.
   Before the first successful load the same holds.
9. **Policy reload.** Policy files, the schema and static entities reload without a
   restart. A set that does not parse or validate is not applied, and the last good set
   stays (it is logged at `error`). At startup, a set that does not load is still a
   startup error.

## Consequences

- Policy reload and a store of scopes and links become part of authorization.
- The in-memory snapshot limits how many scopes, memberships and links a service can
  hold; per-request entity slicing lifts that limit later.
- Scoped API keys (ADR-023) use scopes as entities without needing them stored: a key
  names its scopes, and the request supplies the resource's parents.
- Authorization depends on stored data, so its availability is the store's (cached, and
  failing closed past `max_staleness`, as ADR-023's revocation list does by default).
- Merging a scope takes preparation: an admin removes the links and edits the policy
  files that name it first, and nests B under the ancestors whose `forbid`s A relies
  on.
- Resources keep their own `within`, so a service migrates its data that names a merged
  scope A (for example on its `ScopesMerged` event). Until then they are outside B, but
  the merge refusal above keeps every `forbid` that covered them in force.

## Not built yet

- Free-form delegated Cedar policies, within the bounds above (*Free-form policies are
  deferred*).
- Per-request entity slicing.
- Delegated attribute configuration (ADR-024).
- Delegated profile writes within a scope (ADR-024, #40).
- Tenant isolation beyond what the policies say.
- An admin API for reading or writing the policy files.
