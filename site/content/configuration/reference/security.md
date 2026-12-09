+++
title = "security"
description = "Signed API keys and their revocation, the key policy, client certificates, Cedar policies and their reload, stored scopes, identity attributes, profiles, userinfo and introspection, and the authenticator your service wires."
weight = 90
+++

With jenny's `security` feature; ignored without it. Each subsection below refuses keys
it does not know, but a misspelt subsection name under `security` is ignored like any
unknown key: a `polices:` starts the service without its authorizer. The examples quote `reference.yaml` a region at a time; its `security`
section is whole on the [reference](@/configuration/reference/_index.md)'s page.

## `security.signed_keys`

Signed API keys (ADR-023): keys the service mints and verifies in memory, each possibly
restricted to scopes and actions. Unset, the service neither mints nor verifies them.
Set, the public keys are served by the `jwks` endpoint group, `POST /j/keys` mints
(the `keys` group), and `<service> keys mint` mints offline.

{{ <code path="site/content/configuration/reference.yaml" anchor="security_signed_keys" /> }}

| Key | Type | Default | |
|---|---|---|---|
| `max_ttl` | duration | `30d` | The longest `exp - iat` a key may have, minted or verified. |
| `min_rsa_bits` | integer | `2048` | The shortest RSA modulus a signing key may have. Below 2048 is a startup error. |
| `keys` | list | `[]` | Every key that verifies. Exactly one without `verify_only` signs; the others are what a rotation leaves behind. |
| `keys[].kid` | string | required | The key id, written into every key it signs. |
| `keys[].path` | path | required | A PEM file: a PKCS#8 private key (Ed25519, P-256, P-384, RSA) or a PKCS#1 RSA key; a public key for a `verify_only` one. A mounted secret: jenny never generates one (`openssl genpkey -algorithm ed25519`). Read at startup; a missing file, or a key the key policy refuses, stops the service naming its `kid`. |
| `keys[].verify_only` | boolean | `false` | Verify with it, never sign. |
| `keys[].algorithm` | string | by the key: `EdDSA`, `ES256`, `ES384`, `PS256` for RSA | The algorithm to sign and verify with. It must fit the key. |
| `revocation` | map | unset | Revoke single keys by `jti`. Unset, a key is revoked by its expiry or by retiring its `kid`. |
| `revocation.store` | `memory` \| `postgres` \| `nats` | required | Where revoked `jti`s live: in the process (one replica; lost on restart), the table `jenny_revoked_keys` (`persistence`), or the bucket `<namespace>-revoked-keys` (`messaging`). |
| `revocation.refresh_interval` | duration | `30s` | How often every replica reloads the list. More than zero. |
| `revocation.max_staleness` | duration | `5m` | How old the last successful load may be before `on_stale` applies. Longer than `refresh_interval`. |
| `revocation.on_stale` | `closed` \| `open` | `closed` | Past `max_staleness`: refuse every signed key, or accept them on the list as it was, with a warning. |

With `revocation`, `DELETE /j/keys/{jti}` and `<service> keys revoke <jti> --expires-at <exp>`
revoke, and readiness fails while the list is stale.

### The key policy

Every key that verifies a token or a signed key passes the same policy, decided on the
key's own parameters: Ed25519; ECDSA on P-256 or P-384; RSA (PS256/384/512,
RS256/384/512) with a modulus of at least `min_rsa_bits`. HMAC (`oct`) keys, DSA and
`none` are always refused, and an algorithm verifies only against a key of its own
family and curve. The one knob is `min_rsa_bits`, here for signing keys and in your
authenticator's `OidcConfig` for an identity provider's keys.

## `security.certificates`

How client certificates authenticate (ADR-023), from `server.tls` or a trusted proxy.
`JennyServer::certificates()` reads it, for `AuthenticationConfig::with_certificates_enabled`:
this section alone enables nothing.

{{ <code path="site/content/configuration/reference.yaml" anchor="security_certificates" /> }}

| Key | Type | Default | |
|---|---|---|---|
| `principal_id` | `uri_san_or_common_name` \| `uri_san` \| `dns_san` \| `email_san` \| `common_name` \| `subject` | `uri_san_or_common_name` | The field that names a machine certificate's principal, which Cedar sees as `Certificate::"<id>"`: the first SAN of that kind, the subject's CN, or the whole subject (RFC 4514). |
| `user_issuers` | list of paths | `[]` | PEM files of CAs whose certificates are users': a certificate that verifies against one is the `User` your `CertificateUsers` resolver names, never a machine. Read once at startup; a file that does not load stops the service. Not reloaded. |

## `security.policies`

Cedar policies (ADR-011, ADR-025). Set, they make the server's authorizer,
`server.policies()`, with the identity attributes below merged into the schema.

{{ <code path="site/content/configuration/reference.yaml" anchor="security_policies" /> }}

| Key | Type | Default | |
|---|---|---|---|
| `files` | list of paths | required | Policy files, or directories of `*.cedar` files. Naming none is a startup error. Every `@id` must be unique across them. |
| `schema` | path | unset | A Cedar schema: policies are validated against it in strict mode. It must not declare `User` or `Certificate` when an identity schema generates them. |
| `entities` | path | unset | Static entities, in Cedar's JSON entity format: a role hierarchy, scopes, … |
| `namespace` | string | unset | The Cedar namespace of jenny's entity types: `Notes` makes `User` `Notes::User`. |
| `reload.enabled` | boolean | `true` | Look at the files again while the service runs. |
| `reload.interval` | duration | `10s` | How often. Polled rather than watched, since a mounted ConfigMap changes by a symlink swap that watchers miss. `0` turns reloading off. |

A set that does not load, parse or validate stops the service at startup. Later, it is
logged at `error` and the previous set stays in force. See
[authorization](@/features/authorization.md).

## `security.scopes`

Stored scopes and memberships (ADR-025): groupings of resources and principals that
nest, added to every request as Cedar entity parents. Needs `security.policies`; with a
schema, `Scope` must be declared `entity Scope in [Scope];` and the principals
`in [Role, Scope]`.

{{ <code path="site/content/configuration/reference.yaml" anchor="security_scopes" /> }}

| Key | Type | Default | |
|---|---|---|---|
| `store` | `memory` \| `postgres` \| `nats` | unset | Where they live: in the process; the tables `jenny_scopes`, `jenny_scope_memberships` and `jenny_policy_links` (`persistence`); or the buckets `<namespace>-scopes`, `-scope-memberships` and `-policy-links` (`messaging`). Unset, the service hands its own stores to `server.with_scopes(…)`; setting both is a startup error. |
| `refresh_interval` | duration | `10s` | How often every replica re-reads them. A replica sees its own writes at once. More than zero. |
| `max_staleness` | duration | `5m` | Past this without a successful read, every request is answered 503 with `Retry-After`, and readiness fails. Longer than `refresh_interval`. |
| `max_links_per_scope` | integer | `100` | How many policy links (delegations) one scope may hold. |

The `scopes` endpoint group serves them. See [authorization](@/features/authorization.md).

## `security.identity`

What a principal carries and where it comes from (ADR-024). See
[identity](@/features/identity.md).

{{ <code path="site/content/configuration/reference.yaml" anchor="security_identity" /> }}

### `attributes`

Unset, every claim of a token lands in the principal, and in Cedar. Set, only these do
(plus `id`), and Cedar's `User` and `Certificate` types are generated from them. A map
from the attribute's name (`id` and `claimed` are reserved) to:

| Key | Type | Default | |
|---|---|---|---|
| `type` | `string` \| `long` \| `bool` \| `{ set: <type> }` \| `{ record: { <field>: <type> } }` \| `{ entity: <Type> }` | required | Cedar's type. A value of another type is logged at `warn` and the next source tried. |
| `from` | list of sources | `[]` | Tried in order; the first that is present, whose `if` holds and whose value has the type wins. |
| `user_editable` | boolean | `false` | What the user says about themselves, set at `PATCH /j/me/profile`: only ever `principal.claimed.<name>`, never `principal.<name>`. Takes no sources. |
| `cedar` | boolean | `true` | `false` keeps the attribute from Cedar: the principal has it, policies do not. |
| `on_api_key` | `snapshot` \| `reread` | `snapshot` | For a caller with an API key: what the key carries (a signed key's snapshot from minting), or the owner's stored profile read at use, so withdrawing a value reaches keys already minted. `reread` needs a `profile` source or `user_editable`. |

A source is one of:

| Source | |
|---|---|
| `{ claim: <path>, if: <path> }` | A dotted path in the authenticator's claims (`realm_access.roles`), applying only when the optional `if` path holds JSON `true`. |
| `{ profile: <name> }` | The value under the attribute's own name in the principal's stored profile, what an admin or a sync job wrote. Needs `server.with_profiles(…)`. |
| `{ userinfo: <path> }` | A path in the identity provider's `userinfo` answer for the request's bearer token. Needs `userinfo`. |
| `{ certificate: <field> }` | A field of the client certificate the caller authenticated with: `subject`, `issuer`, `serial`, `san_dns`, `san_email`, `san_uri`, `not_before`, `not_after`. |

A declaration that does not load stops the service, naming the attribute.

### `profiles`

| Key | Type | Default | |
|---|---|---|---|
| `cache_ttl` | duration | `60s` | How long a loaded profile is served from the per-principal cache. `0` caches none. |
| `failure_ttl` | duration | `5s` | How long a failed load is remembered, its attributes absent meanwhile. |

### `userinfo`

The identity provider's `userinfo` endpoint, for `{ userinfo: … }` sources. Asked only
for bearer tokens, cached per token until it expires.

| Key | Type | Default | |
|---|---|---|---|
| `url` | URL | required | The endpoint. It is configured, not discovered. |
| `timeout` | duration | `2s` | How long a call may take. More than zero. |
| `failure_ttl` | duration | `5s` | How long a failed call is remembered. |
| `max_cache_ttl` | duration | `1h` | The longest an answer is served, whatever the token's `exp`. |
| `required` | boolean | `false` | A failed call fails authentication (503 with `Retry-After`) rather than leaving its attributes absent. |

### `introspection`

Opaque bearer tokens, authenticated by the identity provider's token introspection (RFC
7662): `server.introspection()` goes to `AuthenticationConfig::with_introspection_enabled`.
An introspected token is held to the same audience rules as a JWT: a token the provider
issued to another client is refused (401, counted as `audience`). Each of the two lists
that is set must match, so with both, both must.

| Key | Type | Default | |
|---|---|---|---|
| `url` | URL | required | The introspection endpoint. |
| `client_id` | string | required | The client this service authenticates to the provider as. |
| `client_secret` | string | unset | Its secret: `JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET`. Exactly one of this and `client_secret_path`. |
| `client_secret_path` | path | unset | A file holding the secret, read at startup, a trailing newline dropped. |
| `valid_audience` | list of strings | unset | The answer's `aud` (a string or an array) must contain one of them. As `OidcConfig`'s. |
| `valid_authorizing_parties` | list of strings | unset | The answer's `azp`, or its `client_id` without one, must be one of them. As `OidcConfig`'s. |
| `skip_audience_validation` | boolean | `false` | Start without either list, accepting a token whatever client it was issued to; a list that is set is still checked. Without it, the service does not start unless one of the lists is set. |
| `timeout`, `failure_ttl`, `max_cache_ttl` | durations | `2s`, `5s`, `1h` | As for `userinfo`. A failed call is always a 503: an opaque token cannot authenticate without it. |

## Your authenticator

The runtime does not read the identity provider's settings: your service builds its
`AuthenticationConfig` in code. A project made by `cargo jenny new --idp …` reads them
from its own section, `applications.<name>.authentication`, into jenny-security's
`OidcConfig`; the kitchen-sink example reads hashed API keys' settings into an
`ApiKeyConfig` the same way. The test loads both from the reference file:

{{ <code path="site/content/configuration/reference.yaml" anchor="authentication" /> }}

`OidcConfig` (JWTs verified against a JWKS):

| Key | Type | Default | |
|---|---|---|---|
| `issuer` | list of URLs | required | Tokens must name one of them as `iss`. A bare origin matches with or without a trailing slash. |
| `jwks_url` | URL | required | Where the signing keys are fetched. |
| `jwks_cache_ttl` | integer, seconds | `1800` | How long the key set is cached. |
| `client_id` | string | unset | This service's client id at the provider. |
| `client_secret` | string | unset | Its secret, where the provider needs one. Set it through the environment. |
| `valid_audience` | list of strings | unset | `aud` must contain one of them. |
| `valid_authorizing_parties` | list of strings | unset | `azp` must be one of them. One of these two lists is required. |
| `skip_issuer_validation` | boolean | `false` | Accept any `iss`. Insecure, and logged as such. |
| `skip_audience_validation` | boolean | `false` | Accept tokens issued to any client of the provider. Must be asked for explicitly. |
| `min_rsa_bits` | integer | `2048` | The key policy's shortest RSA modulus for the provider's keys. |

`ApiKeyConfig` (hashed API keys from a JSON file): `path` (the store file, required),
`static_load` (`false`: watch it for changes) and `refresh_interval` (seconds, default
`5`). See [authentication](@/features/authentication.md).
