# ADR-024: Identity Attributes and Where They Come From

**Status:** Accepted — implemented
**Date:** 2026-11-20 (accepted 2026-11-30)

## Context

A `Principal` is an id and a flat map of JSON attributes, filled by whichever
authenticator recognised the credential: a JWT's claims, an API-key store entry. Cedar
sees them as the principal's attributes, and with a schema only the declared ones
(ADR-011).

What a service can know about a caller depends on how the caller authenticated:

| Credential | What is known |
|---|---|
| API key | what was recorded when an authenticated user created it, and whatever they added since |
| JWT | its claims |
| OIDC / OAuth 2 | the claims, plus `userinfo`, plus token introspection (RFC 7662) for opaque tokens |
| client certificate (ADR-023) | the subject and SANs, plus whatever the issuer will disclose |

Attributes also differ in how far they can be trusted. A signed credential asserted
some, an identity provider returned others over TLS, an admin granted some, and some the
user typed themselves. Today all of them land in the same map, so a policy that reads
`principal.department` cannot tell whether the identity provider said so or the user did.

jenny will not ship an account database. Services still need somewhere to keep what
credentials do not carry, and the implementor decides what that is.

## Decision

### An attribute schema the implementor configures

The schema lives under `security.identity.attributes` (jenny-server's `security`
feature), as `jenny_security::identity::IdentitySchema`. It is opt-in: without it nothing changes, and every claim lands flat in the
principal, as today. With it, only the declared attributes reach the `Principal` and
Cedar, plus `id`.

Each attribute is declared with:

- its type;
- the sources that may supply it (a claim path, a `userinfo` field, an introspection
  field, a certificate field, the stored profile), in order of precedence;
- conditions on a source (`email` only with `email_verified: true`);
- whether the user may set it (`user_editable`);
- whether Cedar sees it;
- for API keys, whether the minted snapshot stands or the profile is re-read
  (`on_api_key`, below).

A sketch:

```yaml
security:
  identity:
    attributes:
      email:
        type: string
        from: [{ claim: email, if: email_verified }, { userinfo: email }]
      cert_emails:
        type: set<string>
        from: [{ certificate: san_email }]
      department:
        type: string
        from: [{ claim: dept }, { profile: department }]
        on_api_key: reread
      display_name:
        type: string
        user_editable: true                 # no sources: only what the user set
      roles:
        type: set<string>
        from: [{ claim: realm_access.roles }]
```

`id` and `claimed` are reserved names. `roles` is not special: a service that uses roles
declares it as `set<string>`, and `Principal::roles()`, and with it the principal's
`Role` memberships in Cedar (ADR-011), come from it alone: today's fallback to a `groups` claim
becomes a source (`from: [{ claim: groups }]`). A service that does not declare it has
principals in no role.

Types are Cedar's (string, long, bool, set, record, entity reference), so the schema
generates the `User` part of the Cedar schema instead of being written twice (below).

### Provenance a policy can see

Attributes from a trusted source appear as `principal.<name>`. The trusted sources are a
credential's claims, introspection, `userinfo`, a client certificate, and the part of a
stored profile an admin or a sync job wrote. What the user set themselves appears only
as `principal.claimed.<name>`, never as `principal.<name>`, even when no trusted source
supplied one, so a policy cannot trust what a user typed by accident. The `Principal`
keeps claimed values in a map of their own, apart from its attributes.

A provenance tag on each attribute was considered. Cedar cannot read metadata about an
attribute, so a separate namespace is the only distinction a policy can actually make.
Letting a claimed value fill `principal.<name>` when no trusted source had one was
considered too, and rejected: a policy would then trust the user exactly when the
identity provider is silent.

### Stored attributes go through the `Profiles` port

`Profiles` in `jenny_core::port` loads and saves a `Profile`, a principal's stored
attributes, versioned like any aggregate (ADR-012). A `Profile` has two maps:
`attributes`, written by admins and sync jobs, and `claimed`, written by the user. jenny
ships the port, the schema, the merge, and an implementation over any `Store<Profile>`,
so Memory, Postgres or NATS KV can keep profiles. An external directory (LDAP, SCIM, an
identity provider's admin API) is an adapter the implementor writes. There are no user
tables, no sign-up flow and no passwords.

### Resolution per request

authenticate → attributes from the credential → enrich from the configured sources →
check against the schema → `Principal`.

- `userinfo` and introspection results are cached per token until it expires.
- Profiles are cached per principal for a configured time.
- A source fetched over the network (`userinfo`, introspection) has a timeout. An
  attribute that cannot be fetched is absent, so a policy that needs it denies, unless
  the source is `required`, which fails authentication instead (Decisions, 7).
  Nothing serves a stale value past its cache time: serving the last known value while
  the provider is down was considered and rejected, because it keeps granting what the
  provider has since withdrawn.

A `Bearer` credential that is not a JWS is an opaque token. With introspection
configured it is introspected, and the introspection response acts as the token's
claims; without, it is refused, as today.

A signed API key's snapshot (ADR-023) is what its owner's attributes were at minting. Per
attribute, the implementor chooses whether the stored profile is re-read when the key is
used, or the snapshot from minting stands. `snapshot` is the default because it keeps a
signed key verifiable without any store, which is why ADR-023 has signed keys; `reread`
is for attributes whose withdrawal must reach keys already minted. A hashed API key has no snapshot: its store
entry's attributes are the credential's, like a token's claims.

### The Cedar schema

With an attribute schema, jenny generates Cedar's `User` entity type from it, in the
authorizer's namespace when it has one (`in_namespace`, so `Shop::User`):
`User in [Role]`, with `id: String`, an optional attribute for each one Cedar sees, and
an optional `claimed` record of the `user_editable` ones Cedar sees. A service schema
that also declares `User` in that namespace is refused at startup, so the two cannot
disagree (since #69 `Certificate` too, see *As built for certificates and API keys*). ADR-011's
rule still holds: with a schema, the principal carries only what `User` declares. System
principals (ADR-033) are not resolved through the attribute schema; the service's own
schema declares `System`, as today. Neither are principals restored from event headers
(ADR-032): they carry an id and `act` only, and `RestoredCaller` stays their marker.

## Decisions

The questions this ADR left open, as answered on acceptance:

1. **Opt-in.** Without `security.identity.attributes` nothing changes: every claim lands
   flat in the principal, as today. With it, only declared attributes reach the
   `Principal` and Cedar (plus `id`). `roles` is not special: a service that uses roles
   declares it (`set<string>`).
2. **Configuration** lives under `security.identity` (jenny-server's `security`
   feature). `id` and `claimed` are reserved attribute names.
3. **Provenance.** An attribute the user may set (`user_editable: true`) appears, as the
   user set it, only as `principal.claimed.<name>`, never under `principal.<name>`, even
   when no trusted source supplied one. Trusted sources (claims, introspection,
   `userinfo`, certificate, admin-written profile) appear as `principal.<name>`.
   `Principal` keeps claimed values in a separate map.
4. **The port is `Profiles`**, over a `Profile` aggregate with two maps: `attributes`
   (written by admins and sync jobs) and `claimed` (written by the user). jenny ships an
   implementation over any `Store<Profile>` (Memory, Postgres, NATS KV).
5. **Who writes profiles.**
   - The user writes their own `user_editable` attributes, into `claimed`, through
     `GET` and `PATCH <framework_path>/me/profile`, which Cedar gates with the actions
     `"read-own-profile"` and `"write-own-profile"` on `Profile::"<id>"`. Its endpoint
     group stays on the API listener even with a management one (ADR-020), as ADR-023's
     `jwks` and `keys` do, because end users call it.
   - Admins write `attributes` through a use case gated by `"write-profile"` on
     `Profile::"<target>"`.
   - Sync jobs use the port directly.
   - Delegated writes within a scope wait for ADR-025.

   A service schema that authorizes these declares `Profile` and the three actions, as
   it declares `Service` for minting keys (ADR-023).
6. **SCIM is out of scope.** It would be an adapter on the `Profiles` port, possibly
   under its own ADR.
7. **A slow or unavailable identity provider.** Each outbound source (`userinfo`,
   introspection) has a timeout (default 2 s). A failure makes that source's attributes
   absent, so a policy that needs one denies. Failures are cached for `failure_ttl`
   (default 5 s), so a provider that is down is not asked on every request. Nothing is
   served past its cache time. A source that is `required: true` fails authentication
   with 503 instead. Introspection is always required, since without it an opaque token
   cannot authenticate.
8. **Opaque tokens.** A `Bearer` credential that is not a JWS is introspected (RFC 7662)
   when introspection is configured, and refused as today otherwise. The introspection
   response acts as the token's claims.
9. **API keys.** Per attribute, `on_api_key: snapshot | reread` (default `snapshot`). A
   minted key's snapshot keeps claimed values separate, so minting never turns a claimed
   value into a trusted one.
10. **Cedar schema.** The attribute schema generates the `User` entity type (`in
    [Role]`, `id: String`, an optional attribute for each one Cedar can see, an optional
    `claimed` record). A service schema that also declares `User` is refused. (Since
    #69 it generates `Certificate` too; see *As built for certificates and API keys*.)

These keep ADR-023's signed-key snapshot (its `attrs`: the caller's `Principal` when
minted over HTTP, the operator's `--attr` values from `keys mint`) and its certificate
attributes as sources, and leave delegation to ADR-025.

## Consequences

- Policies can rely on where an attribute came from.
- Authentication may make outbound calls, which needs caching, timeouts and metrics
  (ADR-026).
- The attribute schema becomes the one place that says what a principal can carry, and
  with it the `User` part of the Cedar schema is generated rather than written.
- A service that turns the schema on must declare every claim its code or policies
  read, `roles` included; an undeclared one disappears.
- An identity provider that is down denies policies needing its attributes, and fails
  authentication only for a `required` `userinfo` and for opaque tokens.

## As built for stored profiles (#40)

- `Profile` (`jenny_core::domain`), `Profiles` and `StoreProfiles` (`jenny_core::port`).
  `Profiles::save` takes the version the profile was read at, `None` for a new one,
  and a lost race is `Stale`.
- A `{ profile: <name> }` source names its own attribute (`department: { from: [{
  profile: department }] }`), so the key an admin writes is the key it reads; another
  name is refused when the schema loads. A `user_editable` attribute takes no sources:
  its value is `Profile.claimed[<name>]`.
- `jenny_security::profiles`: `CachedProfiles` (per principal id, `cache_ttl` 60 s and
  `failure_ttl` 5 s under `security.identity.profiles`; a write through it drops the
  entry) and the `UserProfiles` use cases `read_own`, `update_own` and `update`.
  `update_own` writes only `user_editable` names; `update` takes the declared attributes
  that are not `user_editable` into `attributes` and those that are into `claimed`.
- `JennyServer::with_profiles`, before `identity_authenticator`; a schema that reads
  profiles without it stops the service at startup. The `profile` endpoint group serves
  `GET`/`PATCH <framework_path>/me/profile` when an authenticator and an authorizer are
  given too: the caller's `user_editable` values only, with `ETag`/`If-Match`, `422` for
  a name or value the schema refuses. Admins call `JennyServer::user_profiles` from
  routes of their own.

## As built for `userinfo` and introspection (#41)

- `required` is a setting of the `userinfo` section, not of a source: introspection is
  always required, and `userinfo` is the only outbound source that can be optional.
  Introspection has no source syntax of its own: its answer is the token's claims, read
  by `claim` sources.
- Configuration under `security.identity`: `userinfo: { url, timeout: 2s, failure_ttl:
  5s, max_cache_ttl: 1h, required: false }` and `introspection: { url, client_id,
  client_secret | client_secret_path, timeout: 2s, failure_ttl: 5s, max_cache_ttl: 1h }`.
  The client secret is a value (best set as
  `JENNY__SECURITY__IDENTITY__INTROSPECTION__CLIENT_SECRET`) or a mounted file read at
  startup; `Debug` redacts it and nothing logs it. A schema with a `userinfo` source and
  no `userinfo` section stops the service at startup.
- `{ userinfo: <dotted path> }` is a source like `claim`, without `if`.
  `IdentityAuthenticator::with_userinfo` calls the endpoint with the request's bearer
  token (a JWT or an introspected opaque token), only when the schema has a `userinfo`
  source, never for API keys, signed keys or certificates, and never for system
  principals. An answer whose `sub` is not the principal's id is discarded with a
  `warn` (OIDC Core 5.3.2): its attributes are absent, even with `required: true`, since
  asking again would not help.
- Introspection lives in `AuthenticationConfig::with_introspection_enabled`
  (`JennyServer::introspection` hands over the configured one), where a `Bearer`
  credential is verified: `Credentials` is unchanged, and one whose header does not
  decode as a JWS is introspected (a form `POST` of `token`, HTTP Basic client
  authentication with the id and secret form-encoded, RFC 6749 §2.3.1). `active: true`
  with a `sub` makes a principal named by `sub` whose attributes are the answer's
  fields, so `claim` sources read them; its credential kind is the new
  `CredentialKind::OpaqueToken` (`opaque_token`). `active: false`, an `exp` that has
  passed, or no `sub` is a 401 (`jenny.auth.failures` reason `inactive`). A token whose
  header decodes as a JWS (`jsonwebtoken::decode_header`) is never introspected, whether
  or not JWTs are enabled; one whose header does not (an unknown `alg`, a JWE) counts as
  opaque, exactly as the definition above says.
- *Since #137* an introspected token is held to the same audience rules as a JWT
  (`OidcConfig`): `introspection` takes `valid_audience` (the answer's `aud`, a string
  or an array, must contain one) and `valid_authorizing_parties` (its `azp`, else its
  `client_id`, must be one), each checked when set, so a provider that omits `aud` can
  be held to authorizing parties alone. Many providers answer `active: true` for any
  live token of theirs to any confidential client that asks (Keycloak 26 answers only
  when the asking client is in the token's `aud`), so without either list
  the configuration is refused at startup unless `skip_audience_validation: true` says
  so (breaking for existing configurations). A refused answer is a 401, counted in
  `jenny.auth.failures` as `audience`, and cached like any other answer until its `exp`.
  `iss` is not checked: the provider is configured and answers for itself.
- Both endpoints are read through `jenny_security::remote`: only `application/json`
  answers that are JSON objects; no redirects followed; one timeout over the whole call;
  a cache per SHA-256 of the token until the token's `exp` (a JWT's `expiration`, the
  introspection answer's `exp`), capped by `max_cache_ttl` and counted from when the
  call began; concurrent misses for one token share one call (a call whose caller gives
  up is made by the next one); failures (timeout, connection error, a non-2xx status, a
  body that does not parse or is not JSON) are cached for `failure_ttl` from when they
  failed. Above 4096 entries expired ones are swept, and above 65 536 live ones every
  answered entry is dropped, so attacker-chosen tokens cannot grow it without bound.
- Failure: a failed `userinfo` makes its attributes absent; with `required: true`, and
  always for introspection, authentication fails with
  `AuthenticationError::Unavailable { retry_after: failure_ttl }`, which jenny-rest
  answers with a 503 `Problem` (`urn:jenny:problem:unavailable`, its detail logged, not
  sent) and `Retry-After` in whole seconds; both are counted in `jenny.auth.failures` as
  `unavailable`. `AuthenticationError`
  became an enum for this (`Unauthenticated`, `Unavailable`; breaking).
  `From<AuthenticationError> for DomainError` made an unavailable one `Internal`, since
  it says nothing about the caller. *Since #122* it makes it `DomainError::Unavailable`
  with the same `retry_after` instead (ADR-003): a use case's own authentication call is
  then a 503 with `Retry-After`, not a 500.
- Each call is recorded as `jenny.identity.source.duration` (ADR-026), labelled
  `jenny.source` (`introspection`, `userinfo`) and `outcome` (`ok`, `timeout`, `error`).
- The scaffold's commented configuration shows both sections, and with `--idp` its
  `build` enables introspection when it is configured.

## As built for certificates and API keys (#42)

- `{ certificate: <field> }` names one of the fields #28 reads from a verified client
  certificate: `subject`, `issuer`, `serial`, `san_dns`, `san_email`, `san_uri`,
  `not_before`, `not_after` (`identity::CERTIFICATE_FIELDS`); another is refused when the
  schema loads, as is an `if`. It applies only to a principal whose credential's kind is
  `certificate`, so a token's claim of the same name is never read as one. Since #128 that
  is a machine certificate or a user's (ADR-023, Decisions 6): a user who authenticated
  with a certificate a listed CA issued gets its `certificate` sources as well as their
  profile and `profile` sources, each attribute from its first source with a value. A list field
  fills a `set` attribute whole, and any other type with its first entry; an empty list
  is absent.
- Since #69 a machine certificate's principal is `Certificate::"<id>"` in Cedar, never a `User`
  (ADR-023, Decisions 4). `IdentitySchema::cedar_schema` generates `Certificate` beside
  `User`, with the same attributes but no `claimed` (a user sets claimed values in a
  stored profile, which a certificate's id does not own), and `CedarAuthorizer` shows a
  certificate principal through the schema as it shows a user, without claimed values.
  A service schema that declares `Certificate` is refused, as one declaring `User` is.
- Since #125 a machine certificate reads no stored profile at all (ADR-023, Decisions 5;
  by `PrincipalKind::Certificate` since #128, so a user's certificate does):
  the profile under its id is the same-id user's, so `IdentityAuthenticator` does not
  load it, `profile` sources and `user_editable` attributes do not apply to it, and
  `read_own`/`update_own` refuse it (403). Its attributes come from its `certificate`
  sources.
- `on_api_key: snapshot | reread` (default `snapshot`) applies to principals whose
  credential's kind is `api_key` or `signed_key` (#26's descriptor's kind, plus the
  `resolved` flag below; nothing marks where a single attribute came from):
  - A **signed key** minted over HTTP by a caller the schema resolved holds the
    caller's *resolved* attributes, not its raw claims, and says so:
    `IdentityAuthenticator` marks the principals it resolves
    (`CredentialDescriptor::with_resolved_attributes`, a flag in jenny-core, the only
    change there), `mint_for` then writes the claim `resolved: true`, and verification
    restores the flag. A caller that was not resolved (no schema, an unwrapped
    authenticator) mints raw values, unmarked. Under `snapshot`, the value such a snapshot
    carries under the attribute's own name stands; failing that, `claim` sources read
    the snapshot. A key of raw values, an operator's `keys mint --attr`, is not marked,
    and only its `claim` sources read it, `if` included, so `--attr email=…` with
    `email_verified: false` does not make an `email`.
    No `profile`, `userinfo` or `certificate` source is read, and the profile is loaded
    for a signed key only when the schema has a `reread` attribute
    (`IdentitySchema::rereads`), so a key whose attributes are all snapshots still
    verifies without any store.
  - A **hashed key**'s stored record acts as a token's claims do, as *Resolution per
    request* says: under `snapshot` every source but `userinfo` is read, in order, as
    for a token (`userinfo` and `certificate` aside), and its record carries no claimed
    values.
  - `reread` ignores what the key carries for that attribute and reads its `profile`
    sources only, for the key's owner at use (a `user_editable` one: the profile's
    claimed value). A profile that cannot be loaded leaves it absent. `reread` on an
    attribute with no `profile` source that is not `user_editable` is refused when the
    schema loads, since no key could ever carry it.
  - `userinfo` is never asked for an API key.
- Minting keeps provenance: `SignedKeys::mint_for` copies the caller's claimed values
  into `attrs.claimed`, and `SignedKeyClaims::into_principal` restores an `attrs.claimed`
  object as `Principal::claimed`, never as attributes, the same shape `Principal`'s serde
  uses. A caller's attribute named `claimed` is not copied. A `claimed` that is not an
  object stays an attribute, as it always was.

## Not built yet

- Invalidating the profile cache across replicas: a write is seen at once by the
  replica that made it, and by the others within `cache_ttl`.
- Profiles are loaded once per principal and request while their entry is missing or
  expired; concurrent misses for the same principal are not coalesced into one load.
- `update`'s refusals are `Invalid`, which the generic `Problem` mapping answers with
  400; only the `/me/profile` endpoint answers them with 422.
- Resolution happens in `IdentityAuthenticator`, which the service wraps around each
  authenticator (`JennyServer::identity_authenticator`). `CedarAuthorizer` reads
  declared attributes by name and type only, so a principal from an unwrapped
  authenticator reaches policies with its raw claims.
- `Principal::roles()` still falls back to a `groups` attribute when there is no
  `roles`. Under a schema that only matters when a service declares an attribute named
  `groups`; declare `{ claim: groups }` as a source of `roles` instead.
- SCIM provisioning (an adapter on `Profiles`), and listing or searching profiles.
- OIDC discovery of the `userinfo` and introspection URLs: they are configured.
- A signed (`application/jwt`) `userinfo` answer: only JSON is read, and a signed one is
  a failure.
- Invalidating the `userinfo` and introspection caches across replicas or on logout: an
  answer stands until the token's `exp`, at most `max_cache_ttl`.
- Delegated profile writes within a scope (ADR-025).
- Events raised by profile changes.
- A per-attribute provenance accessor in Rust: code sees attributes and claimed values
  as two maps.
