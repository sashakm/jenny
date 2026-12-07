+++
title = "10. Configuration and running against the backends"
description = "One composition root that reads top to bottom, a config file that holds no secrets, and the commands that start Postgres, NATS and S3 and lay out a tenant."
weight = 100
+++

Every piece of the previous chapters meets in one function, `build` in `main.rs`, and
in one file, `config.yaml`.

## The composition root

`build` reads like the dependency graph: who is calling, the driven adapters, the use
cases over them, and what drives those. There is no container: what is not wired here
does not exist.

{{ <code path="examples/helpdesk/main.rs" anchor="composition" /> }}

Every backend `build` needs is required with a message naming the key to set, so a
missing URL stops the service at start, not at its first request. At the end, the REST
adapter accepts JSON Patch before its routes are mounted and is layered with
authentication after: an axum layer wraps only what was mounted before it.

## Configuration

`config.yaml` holds everything that is the same on every machine, and the service's own
section, `applications.helpdesk`, which the runtime passes through untouched. What
carries credentials or differs per machine, the backends' URLs, comes from the
environment: any key can be set as `JENNY__<SECTION>__<KEY>` (some also as flags), which wins
over the file. That is what a Kubernetes Secret or a `.env` file sets.

## Running it

Start the backends. The stream and the bucket are infrastructure, which jenny never
creates:

```sh
docker run -d --name helpdesk-pg -e POSTGRES_PASSWORD=helpdesk -p 5432:5432 postgres:18
docker run -d --name helpdesk-nats -p 4222:4222 nats:2-alpine -js
nats stream add HELPDESK --subjects 'HELPDESK.>' --defaults   # the NATS CLI
docker run -d --name helpdesk-s3 -p 9000:9000 \
  -e RUSTFS_ACCESS_KEY=helpdesk -e RUSTFS_SECRET_KEY=helpdesk-secret rustfs/rustfs:1.0.6
curl --aws-sigv4 aws:amz:us-east-1:s3 --user helpdesk:helpdesk-secret \
  -X PUT http://localhost:9000/helpdesk
```

Then the service, from the repository's root, with an OIDC provider at the issuer
`applications.helpdesk.authentication` names, issuing tokens for the audience
`helpdesk` with a `roles` claim:

```sh
export JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:helpdesk@localhost:5432/postgres
export JENNY__MESSAGING__NATS__URL=nats://localhost:4222
export JENNY__OBJECTS__URL=s3://helpdesk AWS_ENDPOINT=http://localhost:9000 \
  AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
  AWS_ACCESS_KEY_ID=helpdesk AWS_SECRET_ACCESS_KEY=helpdesk-secret
cargo run -p jenny \
  --features server,persistence,messaging,objects,security,telemetry-prometheus \
  --example helpdesk -- --config-path examples/helpdesk/config.yaml
```

`bind` runs the agents' migration, creates jenny's tables, loads the policies and the
scopes, and only then serves.

## Laying out a tenant

An operator (a token whose `roles` hold `Operator`) creates the tenant, a team, its
admin scope, and who is a member of which:

```sh
for scope in '{"id": "acme", "parents": []}' \
    '{"id": "acme.support", "parents": ["acme"]}' \
    '{"id": "acme.admins", "parents": ["acme"]}'; do
  curl -X POST localhost:8000/j/scopes -H "authorization: Bearer $OPERATOR" \
    -H 'content-type: application/json' -d "$scope"
done
curl -X PUT localhost:8000/j/scopes/acme.admins/members/carol \
  -H "authorization: Bearer $OPERATOR"
curl -X PUT localhost:8000/j/scopes/acme.support/members/alice \
  -H "authorization: Bearer $OPERATOR"
```

From then on, alice (with `roles: ["Agent"]` in her token) opens and works tickets in
`acme.support`, carol administers all of `acme`, and the operator reads no ticket at
all. No restart, no policy change, no deploy.

Go deeper: [runtime](@/features/runtime.md), [tooling](@/features/tooling.md),
[ADR-007](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-007-server-runtime.md),
[ADR-029](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-029-clustered-deployments.md).
