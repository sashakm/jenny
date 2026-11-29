# ADR-023: Credentials — Signed API Keys, Key Algorithms and mTLS

**Status:** Accepted — the key-algorithm policy, signed API keys and their revocation list are built; TLS is not yet (see *Not built yet*)
**Date:** 2026-11-20 (accepted 2026-11-29)

## Context

`jenny-security` verifies two kinds of credential: JWTs against a JWKS
(`JwtAuthContextConfig`), and API keys looked up by their SHA-256 in a store that is
loaded from a file and re-read when it changes (`ApiKeyAuthContextConfig`). Three
things are missing:

- **API keys depend on their store.** Every request looks its key up. With the store in
  a database, authentication becomes exactly as available as that database. A key that
  carries its own proof verifies against a public key held in memory.
- **There was no algorithm policy** (before this ADR). `verify_token` accepted any key the JWKS serves, with
  the algorithm the token's header names, unless the JWK declared one.
  `DecodingKey::from_jwk` accepts symmetric `oct` keys, so a JWKS containing one turned a
  published document into a shared secret. RSA moduli were not checked. `jsonwebtoken` 12
  itself refuses `none`, has no DSA, and refuses an algorithm from another key family.
  It offers HS256/384/512, RS256/384/512, PS256/384/512, ES256, ES384 and EdDSA
  (Ed25519).
- **There are no certificates.** The server does not terminate TLS at all.

## Decision

### One algorithm policy, for what jenny mints and what it verifies

| Family | Accepted | Refused |
|---|---|---|
| EdDSA | Ed25519 | other curves |
| ECDSA | P-256 (ES256), P-384 (ES384) | other curves |
| RSA | PS256/384/512, RS256/384/512, modulus ≥ 2048 bits | shorter moduli |
| HMAC | — | `oct` keys in a fetched JWKS |
| DSA, `none` | — | always |

The policy is applied when a JWKS is loaded and when a token is verified. A key outside
it is dropped with a warning, so one bad key in an issuer's set does not take
authentication down. A token's `alg` must be in the policy and match its key.

**2048 bits for RSA**, because NIST SP 800-57 accepts 2048-bit RSA through 2030. The big
identity providers commonly sign with keys of that size: Google, Microsoft Entra ID, and
Keycloak's default realm keys, for instance. A higher floor would refuse their tokens.
`min_rsa_bits` can be raised, and the default is revisited before 2030. The keys jenny
mints default to Ed25519.

As built (`jenny_security::authentication::policy`): `KeyPolicy` decides on the key's
own parameters (`kty`, `crv`, the coordinates' and the modulus' lengths), never on an
`alg` alone, and answers two questions, *may this JWK verify anything* (`check_key`) and
*may this algorithm verify with this JWK* (`check_algorithm`), so the signing keys of
signed API keys reuse it. A JWK that declares an `alg` must declare one of its own
family, and is held to it. `JwksCache` parses each fetched key on its own and drops
every key that does not parse or that the policy refuses, with one warning naming its
`kid` and the reason (an encryption key, `use: enc`, only at debug level: Keycloak
publishes one in every realm); `verify_token` checks the token's `alg` against its key before the
signature, whether or not the key declares one. `OidcConfig::min_rsa_bits` raises the
floor; a value below 2048 fails `auth_context_config()`.

### Signed API keys

A signed key is a token minted by the service. It is a JWS under a signing key's `kid`,
carrying:

- the key's own id (`jti`);
- its owner;
- when it was issued and when it expires;
- its scopes (below);
- a snapshot of the owner's attributes at minting (ADR-024).

Verifying it takes a public key in memory and no lookup, so authentication works
without a key store, or through an outage of one. Hashed keys stay: they are simpler, and
can be revoked at once.

### A key carries its scopes

Implementors and operators will want keys that can do less than their owner can: one
for a CI job that may only publish to one project, one for a dashboard that may only
read. Every store is optional, so the restriction has to travel in the key itself.

A key lists the scopes it is good for (ADR-025), and optionally the actions. What it
may do is what its owner may do, within those scopes. `CedarAuthorizer` enforces this
with a `forbid` of its own, which no policy of the service's can override:

```cedar
forbid (principal, action, resource)
when { context.credential has scopes }
unless { resource in context.credential.scopes };
```

The scopes are entity references, and `in` follows the resource's parents, which the
request supplies. So a scoped key works without a store of scopes, too. Letting a holder
narrow a key further, offline, is what Biscuit tokens do; that stays open (below).

As built (`jenny_security::authentication::signed_key`): a signed key is a compact JWS
whose header carries `kid` and `typ: "jenny-key+jwt"`, with the claims `jti`, `sub`
(the owner), `iss` (the service name), `iat`, `exp` (required), optional `nbf`,
`scopes` (`Scope` entity ids), `actions` (action names) and `attrs` (the owner's
`Principal` attributes at minting). It travels as `Authorization: ApiKey <jws>`;
`Credentials` did not change. `AuthenticationConfig::with_signed_keys_enabled` verifies
an `ApiKey` whose header has that `typ` (read without parsing `alg`, so `none` counts)
against `SignedKeys` in memory: a known `kid`, the `alg` the key was configured with
and the `KeyPolicy` allows, the signature, `iss`, `exp`, `nbf`, and `exp - iat` within
`max_ttl`, with a minute of leeway. One that fails is refused and never tried as a
hashed key; any other `ApiKey` goes to the hashed store. As a bearer token it is
refused outright, by its `typ`: a JWT verifier trusting the service's JWKS would
otherwise accept it without its scopes. The principal is the owner with the `attrs`, and a
`CredentialDescriptor` (a plain, unserialised field of `Principal` in `jenny-core`)
records the kind, the `jti`, the scopes and the actions. JWTs and hashed keys set the
kind, and their `jti` when they have one.

`CedarAuthorizer` evaluates the two forbids above (`jenny::credential-scopes`, and
`jenny::credential-actions` for `unless { action in context.credential.actions }`) as a
policy set of their own, with a `permit` so that only a forbid decides, without the
service's schema and over the request's entities, with a context holding only
`credential`. So a schema needs no `context.credential`, and declares `Scope` only if
its entities name it as a parent. Principals without a restricted credential skip it.

### Minting, rotation and revocation

Signing keys come from configuration (a PEM, through a secret). They are never generated
at startup, because two replicas would generate different ones. The public keys are
published as a JWKS, so other services can verify what this one mints.

Keys are minted by a use case behind an authenticated endpoint, and by a subcommand of
the service's own binary (`notes keys mint --owner … --scope … --expires …`). The
subcommand needs only the signing key, so an operator can mint a key with no store and
no running service.

A signed key is good until it expires unless something says otherwise:

- **Without a store**, revocation is expiry, plus retiring a signing key's `kid`, which
  revokes every key it signed. Expiries should be short, and rotation routine: an old
  `kid` is accepted until the last key it signed has expired.
- **With a store** (Postgres or NATS KV, through a `Store`), there is also a revocation
  list of `jti`s, cached in every replica and refreshed on an interval. A configured
  bound says how stale that cache may get, and whether to fail open or closed beyond it.

As built (`jenny-server`, feature `security`, which the facade's `security` turns on):
`security.signed_keys` lists `keys` (`kid`, `path` to a PEM, `verify_only`, an optional
`algorithm`, defaulting to EdDSA, ES256/ES384 by curve, or PS256), `max_ttl` (default
30 days) and `min_rsa_bits`. Exactly one key signs, every key verifies, each passes the
`KeyPolicy`, and a `verify_only` key may be a public PEM. A key that is missing,
unreadable or refused stops `from_config`, naming its `kid`. `JennyServer::signed_keys`
hands them to the service's `AuthenticationConfig`. The endpoint groups `jwks`
(`GET <framework_path>/jwks.json`) and `keys` (`POST <framework_path>/keys`, and with
`revocation` `DELETE <framework_path>/keys/{jti}`) stay on the
API listener even with a management one. Minting needs `with_authenticator` and
`with_authorizer`; without them the `keys` group is not served, with a warning. It
mints for the caller as owner with the caller's attributes, after Cedar permits
`Action::"mint-key"` on `Service::"<service_name>"`, refuses callers with a signed key
(or any other restricted credential) before asking, and the service's own system
principals, and logs only the `jti`. The subcommand `keys mint --owner --scope --action
--expires --attr` runs in `from_parsed_args` before telemetry and every backend, reads
only `service_name` and `security.signed_keys`, prints the key and exits 0.

Rotation: add the new `kid` as `verify_only`, make it the signer and mark the old one
`verify_only`, wait out the last `exp` the old one signed (at most `max_ttl`), then
remove it.

Revocation, as built (`jenny_security::authentication::revocation`, served by
`jenny-server`): `security.signed_keys.revocation` names a `store` (`memory`,
`postgres` for the table `jenny_revoked_keys` in `persistence.postgres`, or `nats` for
the bucket `<namespace>-revoked-keys` over `messaging.nats`), a `refresh_interval`
(default 30 s), a `max_staleness` (default 5 min, longer than the interval) and
`on_stale: closed | open` (default `closed`). An entry is a `RevokedKey` aggregate
(`jti`, `revoked_at`, `expires_at` = the key's `exp`, optional `reason`) stored through
`Store<RevokedKey>` (ADR-012), so `jenny-security` names no backend. Every replica holds
a `RevocationList`: the revoked `jti`s in memory, reloaded with a full, paged listing
every `refresh_interval` (polling, as watching a bucket is not built, ADR-017), entries
past `expires_at` pruned by whichever replica sees them first. `SignedKeys::verify`
checks it with no I/O. Past `max_staleness`, and before the first successful load,
`closed` refuses every signed key with its own error (`jenny.auth.failures` reason
`revocation_stale`, a revoked key's is `revoked`) and one `warn!` per stale spell, and
readiness reports `revocation-list` as down; `open` accepts and warns. What a replica
has seen and that has not expired stays on its list, whatever a later listing says: a
revocation is never undone.

A key is revoked by `DELETE <framework_path>/keys/{jti}` (the `keys` group, behind the
mint endpoint's authenticator) or `keys revoke <jti> --expires-at <ts> [--reason …]`,
which reads only `service_name`, `security.signed_keys.revocation` and its store's
section (and `messaging.namespace` for `nats`), connects to the store and exits. Nothing is recorded at minting, so the
endpoint's body is either the key itself (`{"key": …}`: verified, ignoring the list, its
`jti` must be the path's, and its `exp` and owner come from it) or the key's `exp`
(`{"expires_at": …}`, cut to `max_ttl` plus the minute of leeway from now, and
refused with 422 once past). The owner of a key presented in full
may always revoke it; anyone else needs a credential other than a signed key (or
another restricted one) and Cedar's permit for `Action::"revoke-key"` on
`Service::"<service_name>"`. A `memory` store is revoked into over HTTP only.

Alternatives considered:

- **PASETO v4.public**: Ed25519 only, so no algorithm choice at all. JWS was preferred
  because the JWKS machinery and the policy exist anyway.
- **Biscuit**: a holder can derive a narrower key offline, without asking the service.
  It is attractive once keys are passed down a chain of tools, and heavier. Kept open.
- **HTTP Message Signatures (RFC 9421)**: the client keeps a private key and signs each
  request. Strongest, and it needs a signing library in every client. Later, if at all.

### mTLS

The server learns to terminate TLS (rustls): `server.tls.cert`, `key`, and `client_ca`,
with `client_auth: required | optional`. A verified chain becomes a new
`Credentials::Certificate`, and its subject, SANs (DNS, email, URI, so SPIFFE ids),
issuer, serial and validity become attributes (ADR-024). Certificates are reloaded when
the files change, because cert-manager rotates them. CRLs are supported by rustls'
client verifier, and short-lived certificates make revocation matter less.

TLS often ends at the ingress or the mesh instead, which forwards the client certificate
in a header (`x-forwarded-client-cert` from Envoy and Istio, `ssl-client-cert` from
ingress-nginx). That header can only be trusted from that hop, so it is off by default;
when on, it is accepted only from configured proxy addresses and refused from anyone
else (Decisions, 1).

TLS also gives gRPC its ALPN (ADR-021) and the management listener a way to require
client certificates (ADR-020).

This section is about callers presenting certificates to the service. The service
presenting its own certificate to NATS is the other direction, and is covered by ADR-031.

## Decisions

The questions this ADR left open, as answered on acceptance:

1. **A forwarded client-certificate header is supported**, off by default, and trusted
   only from configured proxy addresses; from any other peer it is refused. TLS
   passthrough to the service works too, through the server's own mTLS.
2. **Past the revocation cache's stale bound, the default is fail closed**: a signed key
   is refused while the list cannot be refreshed. It is configurable, for deployments
   that prefer availability.
3. **A scoped key may not mint keys.** Minting needs a credential other than a signed
   key, so a leaked key cannot multiply itself. Narrowing a key offline stays with
   Biscuit, and open.

Until ADR-024 and ADR-025 are built, a key's scopes are `Scope::"…"` entity references,
enforced by the `forbid` above without a store of scopes, and the attribute snapshot
copies the owner's `Principal` attributes as they are at minting, without provenance.

## Consequences

- Refusing `oct` keys from a fetched JWKS and checking RSA sizes is a hardening that
  stands on its own, and landed first, before the rest (1/5).
- The runtime gains TLS configuration and certificate reloading.
- Minting needs a signing key in every deployment that mints, and a rotation procedure.
- Scoped keys need ADR-025's scopes as entities, though not a store for them.

## Not built yet

- Push-based invalidation of the revocation list (`LISTEN/NOTIFY`, a KV watch): every
  replica polls.
- TLS and mTLS termination, `Credentials::Certificate`, certificate reloading (4/5).
- Forwarded client certificates from configured proxies (5/5).
