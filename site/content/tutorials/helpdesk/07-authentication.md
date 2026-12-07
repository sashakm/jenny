+++
title = "7. People and integrations: JWTs and signed API keys"
description = "People log in with their identity provider's tokens; a CRM gets a signed key held to one tenant and to opening tickets, verified without a lookup and revocable."
weight = 70
+++

Two kinds of callers use the helpdesk. People (agents, admins, operators) log in with
the organisation's identity provider. Systems (a CRM, a monitoring tool) open tickets
on their own, with no one logged in. Both end up as a principal with an id and roles,
and from there on Cedar treats them the same.

## Both, on one authenticator

{{ <code path="examples/helpdesk/main.rs" anchor="authentication" /> }}

People's tokens are access tokens the identity provider signed for this service,
verified against its published keys. The `roles` claim becomes `Role::"…"` parents, so
`principal in Role::"Agent"` in a policy means what it says:

{{ <code path="examples/helpdesk/config.yaml" anchor="applications" /> }}

The authenticator also guards jenny's own `/j/scopes` and `/j/keys`, which the server
serves once it is set.

## Signed keys for integrations

A CRM needs a credential that is not a person's, does not expire with a session, can be
held to less than its owner may do, and can be taken back. jenny's signed API keys are
that: a JWT of its own type, signed with the service's key, carrying an owner, scopes,
actions and an expiry. Verifying one needs no database lookup; revoking one is a row the
replicas re-read:

{{ <code path="examples/helpdesk/config.yaml" anchor="signed_keys" /> }}

An operator mints one with the service's own binary, held to the tenant `acme` and to
`ticket.open`:

```sh
cargo run -p jenny --features server,persistence,messaging,objects,security \
  --example helpdesk -- --config-path examples/helpdesk/config.yaml \
  keys mint --owner crm-bridge --scope acme --action ticket.open \
  --attr 'roles=["Integration"]' --expires 30d
curl -X POST localhost:8000/api/teams/acme.support/tickets -H "authorization: ApiKey $KEY" \
  -H 'content-type: application/json' -d '{"subject": "Payment failed", "priority": "high"}'
```

## Held to its tenant

The key's owner, `crm-bridge`, is a member of `acme` and holds `Integration`, so the
`integrations` policy lets it open and read tickets in that tenant's teams. The key
holds it to less: jenny's own policies, evaluated beside the service's, allow the key
only `ticket.open`, and only on resources inside `acme`. That is why
[chapter 6](@/tutorials/helpdesk/06-scopes-and-policies.md) asks about every ticket
inside its team: a resource in no scope would be outside every key's tenant.

The test mints that key and tries it:

{{ <code path="examples/helpdesk/example_test.rs" anchor="key_restriction" /> }}

A key minted for the same owner without restrictions opens tickets in `globex` and reads
them: what refused the first key was the key. Once the operator revokes it
(`DELETE /j/keys/{jti}`), it answers `401`, and only that key does.

Go deeper: [authentication](@/features/authentication.md),
[identity](@/features/identity.md),
[ADR-023](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-023-credentials-signed-keys-algorithms-mtls.md).
