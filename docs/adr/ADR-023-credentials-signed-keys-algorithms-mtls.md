# ADR-023: Credentials — Signed API Keys, Key Algorithms and mTLS

**Status:** Accepted — implemented: the key-algorithm policy, signed API keys, their revocation list, TLS with client certificates, client certificates forwarded by trusted proxies, and users' certificates from listed CAs (#128) (*Not built yet* lists what is left)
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
- **There were no certificates** (before this ADR). The server did not terminate TLS
  at all.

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
records the kind, the `jti`, the scopes and the actions. JWTs, hashed keys and
introspected opaque tokens (ADR-024) set the kind, and their `jti` when they have one.

`CedarAuthorizer` evaluates the two forbids above (`jenny::credential-scopes`, and
`jenny::credential-actions` for `unless { action in context.credential.actions }`) as a
policy set of their own, with a `permit` so that only a forbid decides, without the
service's schema and over the request's entities, with a context holding only
`credential`. So a schema needs no `context.credential`, and no `Scope` beyond the
reference schema's declaration. Principals without a restricted credential skip it.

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
(or any other restricted credential) or a client certificate before asking, and the
service's own system principals, and logs only the `jti`. The subcommand `keys mint --owner --scope --action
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
the files change, because cert-manager rotates them (ADR-027's cert-manager section;
in development, ADR-034's dev PKI). CRLs are supported by rustls'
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

As built (`jenny_server::tls`, `jenny_security::authentication::certificate`):
`server.tls` and `server.management.tls` (each listener its own) take `cert` and `key`
(PEM), an optional `client_ca`, `client_auth: none | optional | required` (default
`none`; the other two need `client_ca`), optional `crls` (PEM or DER, which need
`client_ca`) and `refresh_interval` (seconds, default 10). Unknown keys are refused, so a
typo cannot leave client authentication off. Without the block a listener is plain HTTP,
as before. TLS is rustls with the process's default crypto provider if one is installed,
else aws-lc-rs, preferring the post-quantum X25519MLKEM768 key exchange (reqwest with
`security` and object_store with `objects` bring it anyway; without them it is a new C
build, aws-lc-sys) (until #119 the fallback was ring, whose provider rustls
0.23.48 deprecated for lacking one). TLS 1.2 is the minimum, and ALPN offers `h2` and `http/1.1` (axum's `http2`
feature is on, so h2c works on a plain listener too).

The listener is axum's `serve` over a `Listener` of jenny's own: a task accepts TCP
connections and runs each handshake on its own task with a 10-second timeout, so a slow
client holds up nobody, and hands the finished ones to `serve`; at most 1024 are between
accepting and serving at once. Graceful shutdown is
`serve`'s, the same for TLS as for plain connections, so the drain order (ADR-016,
ADR-020) did not change; dropping the listener aborts the handshakes in progress. A
make-service reads each connection's verified chain (`peer_certificates`) and puts it,
as `jenny_core::domain::ClientCertificate` (the leaf and the intermediates as DER; the
core parses nothing), into every request's extensions. `required` refuses a connection
without a chain that verifies during the handshake; `optional` serves anonymous ones; a
presented chain that does not verify is refused under both. With CRLs, every
certificate of the chain below the trust anchor needs its issuer's CRL (rustls'
defaults: unknown status is refused, and a CRL past `nextUpdate` is still used).

The rustls `ServerConfig` sits behind an `ArcSwap`. A watcher, the NATS credential
watcher's approach (ADR-031), looks at the files' modification time and length every
`refresh_interval` (following symlinks, so a secret mount swapping `..data` counts),
and when they changed loads them again: new connections get the new configuration,
open ones keep theirs. So a CRL reloaded applies to new connections only; a certificate
revoked while its connection is open keeps that connection. A change that does not load (half-written, a key of another
certificate, a CRL that does not parse) keeps the previous configuration and logs one
error per change. At startup, `bind` loads both blocks first, so files that do not load
stop the service naming `server.tls` or `server.management.tls`, before any backend is
connected.

`Credentials::Certificate(ClientCertificate)` is never serialised or deserialised: it
means "the transport verified this". `jenny-rest`'s `Authentication` layer uses it only
when the request has no `Authorization` header: a header always wins, and a malformed one
is still refused rather than falling back to the certificate
(`credentials_from_request`). Since #18 the lifting is `jenny_core::credentials::lift`,
protocol-neutral code with no `http` types that REST's `credentials_from_request` and
gRPC both call, with `ForwardedClientCertificates` and the header constants beside it
(ADR-021 Decisions, 8).
`AuthenticationConfig::with_certificates_enabled(
CertificateAuthConfig)` turns it into a principal: the id from `principal_id`
(`uri_san_or_common_name`, the default, so a SPIFFE id; or `uri_san`, `dns_san`,
`email_san`, `common_name`, `subject`), refused without one; the attributes `subject`
and `issuer` (RFC 4514), `san_dns`, `san_email`, `san_uri` (lists), `serial` (hex
bytes joined by colons) and `not_before`, `not_after` (Unix seconds), whose names ADR-024
may refine; and a `CredentialDescriptor` of kind `certificate` with id `<issuer>/<serial>`.
The leaf is read with `x509-cert`, on the `der` 0.8 jsonwebtoken's keys already bring;
its signature is not checked again, but its validity period is, on every request, so a
connection that outlives its leaf's `notAfter` is refused (`expired`). In Cedar the
principal is an entity of its own type, `Certificate::"<id>"`, never `User::"<id>"`
(Decisions, 4, #69). An
authenticator without certificates enabled refuses one like any unknown credential:
behind `Authentication::optional` too, a connection presenting a certificate and no
header gets 401.

Forwarded certificates, as built (`server.forwarded_client_cert`,
`jenny_core::credentials::ForwardedClientCertificates`, re-exported by `jenny_rest::security`): `enabled` (default `false`),
`format: xfcc | nginx` (default `xfcc`), `header` (default `x-forwarded-client-cert`
or `ssl-client-cert` by format) and `trusted_proxies` (IPs or CIDRs; enabled with none,
an entry that parses as neither, or a bad header name stops `bind` before any backend;
unknown keys are refused). `jenny-server` puts the connection's peer address into every
request as axum's `ConnectInfo<SocketAddr>` on both listeners (plain and TLS), and the
built `ForwardedClientCertificates` as an extension on the API listener, and on gRPC's own listener (`server.grpc.address`,
ADR-021), never on the management listener. The
peer is the TCP connection's, never `X-Forwarded-For` or `Forwarded`; an IPv4-mapped
IPv6 peer counts as its IPv4 address. `credentials_from_request` checks the header
first, before the `Authorization` header: from a peer outside `trusted_proxies`, or
without the extension (disabled, the management listener, a router of your own; then
both default names count), it fails the request with 401 (`jenny.auth.failures`
reason `untrusted_proxy`) and a `warn!` naming the peer, behind
`Authentication::optional` too; it is never ignored. From a trusted proxy, XFCC is
read as RFC 9110 joins repeated lines, elements split on commas and pairs on
semicolons outside double quotes, and the last element's one `Cert` (quoted or not),
URL-decoded, must be exactly one PEM certificate; `By`, `Hash`, `Chain`, `Subject`,
`URI` and `DNS` are not read. The nginx format is one header holding the URL-encoded
PEM. Anything else is malformed and 401 (reason `malformed`), never anonymous. The
leaf becomes `ClientCertificate::forwarded(leaf, [], proxy)`, so
`ClientCertificate::forwarded_by` tells it from a handshake's, and is authenticated
exactly like one, adding the principal attribute `forwarded_by` (the proxy's IP). The attribute is
informational: a JWT's extra claims become attributes too, so a token can carry one of
that name, and code tells a forwarded certificate apart by
`ClientCertificate::forwarded_by` (a policy would need it declared in a schema, as
`CedarAuthorizer` drops undeclared attributes). An XFCC whose last element has no `Cert`
(Istio's default details) is malformed. `trusted_proxies` entries that are IPv4-mapped
IPv6 ranges are kept as IPv4, and `header` may not be `authorization`, `cookie`, `host`,
`x-forwarded-for` or `forwarded`. An `Authorization` header still wins over
it. From a trusted proxy, the certificate of the proxy's own TLS connection (mTLS
between proxy and service) is never used: it names the proxy, not the caller, so a
request it forwards without the header is anonymous.

The forwarded chain is not verified again: the proxy verified it against its own CA,
and `trusted_proxies` is the security boundary. A proxy must replace whatever header
the caller sent (Envoy's `SANITIZE_SET`), and one that forwards certificates it did not
verify (nginx's `optional_no_ca`) makes them trusted. Re-verifying against a
`client_ca` of the service's own was optional in the plan and is not built: rustls'
client verifier works inside a handshake, and the proxy is already trusted to verify.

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
4. **A certificate's principal is a Cedar entity of its own type** (#69, amending the
   certificate section as first built). The principal's id comes from a field of the
   certificate, so `CN=admin` was the principal `admin`, the same `User::"admin"` a JWT
   whose `sub` is `admin` became, and Cedar could not tell them apart: every
   `principal == User::"…"` policy could be satisfied by any CA in `client_ca`, and
   every certificate grant by any token issuer. `CedarAuthorizer` now picks the entity
   type from the principal's kind: `Certificate::"<id>"` for a machine certificate
   (`PrincipalKind::Certificate`), `System` for a system principal, `User` for every
   other caller. This is ADR-033's answer for system principals, for the same reason:
   no token can forge a type. As first built, `PrincipalKind` stayed `User | System`
   and the type was read off the credential's kind (`CredentialKind::Certificate`);
   #128 appended `PrincipalKind::Certificate`, so that a certificate a listed CA issued
   to a person can be a `User` (Decisions 6), and the credential's kind now says only
   how the caller authenticated. The kind is never serialised, so a principal restored
   from an event or a record is a `User` (except an event's `Certificate[<id>]`
   subject, since Decisions 5).
   - Like a user, it is a member of `Role::"<name>"` for each of its roles; its
     attributes are its own plus `id`. With a schema, `Certificate` must be declared
     (`docs/data/cedar/http.cedarschema` does, with the certificate's fields, and lists
     it in the HTTP actions' `principal`), only its declared attributes are kept, and
     without the declaration a certificate caller is denied. The actions jenny
     generates (gRPC methods, ADR-021; `subscribe`, ADR-022) list `Certificate` too,
     so a schema used with them declares it. With identity attributes (ADR-024),
     `Certificate` is generated beside `User` with the same attributes but no
     `claimed`, and a certificate principal is shown to Cedar through the identity
     schema like a user, without claimed values.
   - **Minting refuses a machine certificate** (`MintError::CertificateCaller`, 403,
     before Cedar is asked): the key would be owned by the same id and authenticate
     as `User::"<id>"`, which is the forgery this closes.
   - Rejected: a prefix in the id (`cert:admin`): a token whose `sub` is `cert:admin`
     collides again, unless no issuer can produce one. Exposing only the credential's
     kind as an attribute: the two would still share a namespace, and every
     `principal == User::"…"` policy would need a guard its author could forget.
     Exposing the kind to Cedar for the other credentials (JWT, API key) is a separate,
     additive change.
5. **A machine certificate shares nothing with the user of its id outside Cedar
   either** (#125, completing 4). Decision 4 separated them in policies only: a
   certificate `CN=admin` was still the user `admin` wherever jenny keyed state or
   identity on the bare id. Every place now keys on the principal's kind, as Cedar
   does (`Principal::is_certificate`: `PrincipalKind::Certificate`; as #125 built it,
   a `User` whose descriptor was a `CredentialKind::Certificate`, until #128):
   - **Scope memberships** (ADR-025): `MemberKind::Certificate`, keyed
     `certificate.<id>` (or `certificate=<hex>`), beside `user.` and `system.`.
     `Member::of` picks it from the principal's kind, so `Certificate::"admin"` is in the
     scopes `Member::certificate("admin")` is in, never those of `Member::user("admin")`.
     The scopes endpoint takes `?kind=certificate`, and a policy link's grantee may be
     `{"kind": "certificate", "id": …}`, filling `?principal` with
     `Certificate::"<id>"`. A link a certificate creates records it as its creator.
   - **Stored profiles** (ADR-024): a certificate has none. The profile stored under its
     id is the same-id user's, so `read_own`/`update_own` (`GET`/`PATCH …/me/profile`)
     refuse it with 403 before Cedar is asked, as they refuse signed keys and the
     service, and identity resolution neither loads that profile for it nor applies
     `profile` sources or `user_editable` values: its attributes come from its
     `certificate` sources (and claims of its own). Profiles of its own, keyed by kind,
     were not built: nothing asked for them yet.
   - **`caller-subject`** (ADR-022, ADR-032): `Principal::subject` is
     `Certificate[<id>]`, beside `User[<id>]` and `System[<id>]`, so a consumer never
     reads a certificate's events as the user's. An inbound handler with the `envelope`
     principal policy restores such a subject as the certificate `<id>`
     (`EventCaller::certificate`): a `PrincipalKind::Certificate` principal (built by
     `PrincipalBuilder::build_certificate`, without a credential since #128), so Cedar,
     memberships and profiles treat it as the certificate. The kind is otherwise never
     deserialised; this one comes from a header the transport is trusted for, and
     carries nothing else: no credential, roles or profile, and a machine certificate
     mints no keys. Every subject is tagged with its kind
     and the id is written as it is, so the kind comes from the tag alone (#127): a
     user whose id is literally `Certificate[admin]` (a token's `sub`, an introspected
     subject, a key's owner) is `User[Certificate[admin]]` and restored as that user,
     and one whose id begins with `System[` is never the service. `envelope` refuses
     any other subject (untagged, an unknown tag, an empty id) as `Forbidden` before
     the handler runs. Rejected: tagging only user ids that look tagged and keeping
     the rest bare, which would keep an untagged form valid and a prefix rule every
     future kind must respect, for a compatibility an unreleased framework does not
     need; and refusing such ids at authentication, a check every authenticator would
     have to repeat, which would lock out legitimate users.
   - **Stream limits** (ADR-022): `max_per_principal` counts a principal's open
     streams under its member key, so a certificate's streams never use up the same-id
     user's slots, nor the other way round.
   - Revoking a key as its owner by presenting it in full (`DELETE …/keys` with the
     key in the body) is unchanged: whoever holds the full key can already use it, so
     revoking it gives them nothing more.
   - Rejected: prefixing certificate ids (`cert:admin`), as in 4, for the same
     reasons.

6. **A certificate a listed CA issued is a user's** (#128). Organisations with an
   internal CA issue certificates *to people*, as one more credential of a user they
   know; Decisions 4 and 5 made every certificate a machine. The operator lists those
   CAs (`CertificateAuthConfig::with_user_issuer`, or `security.certificates.user_issuers`:
   PEM files of one or more CA certificates, read once at startup by
   `JennyServer::certificates`, a missing, unreadable or empty file stopping it), and the
   service attaches a resolver, `CertificateUsers` (`jenny_security::authentication::
   certificate`, beside `PolicySource`, since its input is that module's parsed
   `CertificateFields`), with `CertificateAuthConfig::with_users` in `main`.
   - A presented certificate (from the handshake or a trusted proxy) whose leaf
     verifies, with the intermediates it came with, against one of the listed CAs as
     trust anchors (`rustls-webpki`, rustls' own, on its aws-lc-rs algorithms;
     client-auth usage, the current time) is a user's. The resolver is asked and
     answers a `CertificateUser` (an id; `#[non_exhaustive]`, to carry more later). The
     principal is that `User`: `User::"<id>"` in Cedar, the member `user.<id>`, their
     profile and `profile` sources (and the `certificate` sources, ADR-024),
     `caller-subject: User[<id>]`, and it mints keys like a user with a token (the key
     is theirs). It keeps the certificate's attributes, and its credential is the same
     `Certificate` one (`<issuer>/<serial>`, the leaf's expiry): a certificate is a
     certificate, and the principal's kind says who it is.
   - The resolver's `None` refuses the certificate (401, reason `other`, a `warn!` with
     no personal data); it never falls back to a machine certificate, since listing a
     CA says its certificates are people's. Its error refuses it as unavailable (503):
     `DomainError::Unavailable`'s `retry_after`, else 5 s, since the resolver's store is
     the problem, not the credential. With listed CAs and no resolver, such a
     certificate is refused (401, naming the missing resolver): `JennyServer` cannot see
     whether one was attached, so the mistake fails closed rather than at startup.
   - A certificate that does not verify against a listed CA is a machine certificate,
     exactly as in Decisions 4 and 5. That includes a people CA's leaf whose chain does
     not verify: with a root listed and its intermediate not sent (a proxy that forwards
     the leaf alone, a client that leaves it out), or an extended key usage without
     `clientAuth`. Such a leaf is named by `principal_id`, so its subject could match a
     machine's id; list the CA that issues the leaves, or make sure the intermediates
     are sent. Refusing a leaf whose issuer *name* matches a listed CA was considered and
     left out: the issue's rule is that only verification decides, and a same-name
     issuer of another key stays a machine certificate.
   - For a forwarded certificate the proxy may send no intermediates, so list the CA
     that issues the leaves (any CA certificate can be an anchor). CRLs and OCSP are not
     checked against the listed CAs beyond what the handshake applies, and the files
     are not reloaded while the service runs.
   - Rejected: matching the leaf's issuer name against the listed CAs, which any other
     CA in `client_ca` could pass by issuing a sub-CA of the same name; a new
     `CredentialKind` or a flag on `CredentialDescriptor` (a certificate is a
     certificate; the principal's kind says who it is), which also reverses #125's "no
     new `PrincipalKind`", made when every certificate was a machine; and configuring
     the field-to-user mapping in YAML (an email SAN as `sub`, say), which would assume
     how services identify their users. The resolver returns an id only: attributes
     come from the identity schema and the profile, as for any user.

A key's scopes are `Scope::"…"` entity references, enforced by the `forbid` above. Without
a store of scopes, a resource is in a scope only as the request or a static entity says;
with stored scopes (ADR-025, `security.scopes`), its `Scope` parents are completed with
their stored ancestors, so a key's scope also covers resources in scopes nested in it. The attribute snapshot copies the owner's
`Principal` attributes as they are at minting, and its claimed values apart
(`attrs.claimed`); ADR-024's `on_api_key` decides, per attribute, whether it stands.

## Consequences

- Refusing `oct` keys from a fetched JWKS and checking RSA sizes is a hardening that
  stands on its own, and landed first, before the rest (1/5).
- The runtime gains TLS configuration and certificate reloading (4/5).
- Behind an ingress or a mesh, `server.forwarded_client_cert.trusted_proxies` is the
  security boundary: a forwarded certificate is not verified again (5/5).
- Minting needs a signing key in every deployment that mints, and a rotation procedure.
- Scoped keys need ADR-025's scopes as entities, though not a store for them.

## Not built yet

- Letting a machine certificate mint keys that keep the `Certificate` type.
- Reloading `security.certificates.user_issuers` while the service runs: the files are
  read once, at startup.
- Push-based invalidation of the revocation list (`LISTEN/NOTIFY`, a KV watch): every
  replica polls.
- Re-verifying a forwarded certificate's chain against a `client_ca` of the
  service's own; the proxy's verification is trusted.
- OCSP stapling and automatic certificates (ACME): certificates come from files, which
  cert-manager or an operator rotates.
