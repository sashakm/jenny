# The `identity` example

Accounts and reports, for users of a real OIDC provider. A person logs in at Keycloak,
has a profile in this service, and hands an API key to a script. Everything jenny does
with identities is shown in that order: the token and its verification, the attributes
a principal carries and where each comes from, the stored profile, and the signed keys
a user mints and revokes (ADR-011, ADR-023, ADR-024).

```text
domain/            reports, their department, and the port they are kept behind
application/       accounts (who the caller is) and reports (each use case asks Cedar)
adapter/
  inbound/rest     HTTP in
policies/          schema.cedarschema, reports.cedar, accounts.cedar
keycloak/          realm.json: the example's own realm, imported at Keycloak's start
config.yaml        the realm's URLs, the attribute schema, keys, profiles, policies
main.rs            the composition root
example_test.rs    the end-to-end tests, against a real Keycloak
```

The service keeps no accounts: who someone is comes from Keycloak, and what they say
about themselves from jenny's stored profiles. Reports, profiles and the revocation
list are in memory, so they are gone on a restart.

## Start it

Keycloak, with the example's realm imported (development only: every password and
secret in `realm.json` is public):

```sh
docker run -d --rm --name identity-keycloak -p 127.0.0.1:8180:8080 \
  -e KC_BOOTSTRAP_ADMIN_USERNAME=admin -e KC_BOOTSTRAP_ADMIN_PASSWORD=admin \
  -v "$PWD/examples/identity/keycloak:/opt/keycloak/data/import:ro" \
  quay.io/keycloak/keycloak:26.8.2 start-dev --import-realm
```

It is ready when `curl -sf localhost:8180/realms/identity/.well-known/openid-configuration`
answers (half a minute). Then, from the repository's root:

```sh
cargo run --example identity --features server,security -- \
  --config-path examples/identity/config.yaml
```

The realm has two users, `alice` (password `Alice-dev-1`, realm role `admin`,
department `finance`, office Berlin) and `bob` (`Bob-dev-1`, `member`, `engineering`,
Lisbon), and five clients:

| Client | What it is |
|---|---|
| `reports` | this service: the audience its tokens must name, and its secret for introspection |
| `reports-cli` | a client whose access tokens are signed with ES512, which this service cannot read (below) |
| `reports-short-lived` | tokens that live one second, for the test of an expired token |
| `other-service` | another service: its tokens are not for `reports`, and are refused |
| `other-cli` | another client signing with ES512, its tokens for `reports` too, but not one `reports` accepts them from: introspected, and refused |

For a project of your own, `cargo jenny new --idp keycloak` generates the same setup:
a realm in `deploy/dev/keycloak`, Keycloak in `compose.yaml`, `just token` for the
password grant, and `build` reading `applications.<name>.authentication`.

## 1. Log in at the identity provider

A real client sends the user through Keycloak's login page (the authorization code
flow, with PKCE). For a terminal, the realm's clients allow the password grant, which
is for development only:

```sh
token() { curl -s localhost:8180/realms/identity/protocol/openid-connect/token \
  -d grant_type=password -d client_id="${3:-reports}" -d client_secret="${3:-reports}-dev-secret" \
  -d username="$1" -d password="$2" -d scope=openid | jq -r .access_token; }
ALICE=$(token alice Alice-dev-1)
BOB=$(token bob Bob-dev-1)
S=localhost:8000; JSON='content-type: application/json'
```

The service verifies a token against the realm's published keys (`jwks_url`, cached
for 30 minutes), under jenny's key-algorithm policy (ADR-023): the token's `alg` must
fit its key's family and curve, `HS256` and its kin never verify, and RSA keys under
2048 bits are dropped. Then `iss` must be the configured issuer and `aud` must name
`reports` (`valid_audience`). A missing, malformed or expired token is `401`, and so
is one Keycloak issued to another client:

```sh
curl -i $S/api/me                                                    # 401
curl -i $S/api/me -H "authorization: Bearer $(token alice Alice-dev-1 other-service)"   # 401
```

## 2. What the token carries

Alice's access token holds about twenty claims: `sub` (her id in Keycloak), `iss`,
`aud`, `azp`, `realm_access`, `name`, `preferred_username`, and from the realm's
mappers `roles` (her realm roles) and `department` (a user attribute). With
`security.identity.attributes` set (`config.yaml`), only the declared attributes reach
the service's code and Cedar, plus `id`; every other claim is dropped. `GET /api/me`
shows what is left:

```sh
curl $S/api/me -H "authorization: Bearer $ALICE"
# {"id":"<sub>","credential":"jwt",
#  "attributes":{"department":"finance","email":"alice@example.com","office":"Berlin","roles":["admin"]},
#  "claimed":{}}
```

Each attribute comes from the first of its sources that has a value:

| Attribute | Source | Why |
|---|---|---|
| `roles` | `{ claim: roles }` | Cedar's `Role` memberships (`principal in Role::"admin"`) come from it alone |
| `department` | `{ claim: department }` | trusted: a Keycloak user attribute only its admins may edit (`realm.json`'s user profile) |
| `email` | `{ claim: email, if: email_verified }` | only when Keycloak says it verified it |
| `office` | `{ userinfo: office }` | not in the token at all: Keycloak's `userinfo` endpoint answers it, asked with the request's token and cached until the token expires (at most `max_cache_ttl`, 1 h) |
| `display_name`, `timezone` | `user_editable` | what the user says about themselves (step 4) |

`userinfo` is asked only for bearer tokens, never for an API key: a key's request
needs nothing from Keycloak.

## 3. Trusted and claimed attributes

An attribute from a trusted source (the token, `userinfo`, introspection, a profile an
admin wrote) is `principal.<name>` to Cedar. What the user typed is only ever
`principal.claimed.<name>`, never `principal.<name>`, even when no trusted source has
one. A name is one or the other: a `user_editable` attribute takes no sources, so a
user can never fill in a trusted one.

`policies/reports.cedar` decides on the trusted one: a department reads and files its
own reports, and admins read every department's.

```cedar
permit (principal, action in [Action::"read-report", Action::"list-reports"], resource)
when { principal has department && principal.department == resource.department };
```

```sh
curl -i -X POST $S/api/departments/finance/reports -H "authorization: Bearer $ALICE" \
  -H "$JSON" -d '{"title": "Q3 travel costs"}'               # 403 until step 4: no display name yet
curl -i $S/api/departments/finance/reports -H "authorization: Bearer $BOB"   # 403: engineering
curl -i -X PATCH $S/j/me/profile -H "authorization: Bearer $BOB" -H "$JSON" \
  -d '{"department": "finance"}'                                             # 422: not his to set
```

`policies/schema.cedarschema` declares no `User`: jenny generates it from the
attribute schema, with each attribute optional and the `user_editable` ones in a
`claimed` record (`CedarAuthorizer::with_identity_schema`, which `security.policies`
applies). A policy that read `principal.claimed.department` would fail validation,
since no such claimed attribute exists. And a key that carries `department` only as a
claimed value does not satisfy the policy (the test shows it).

## 4. The profile

jenny stores what a user sets about themselves (`server.with_profiles`, here in
memory; `postgres.documents::<Profile>()` or `nats.kv::<Profile>()` keep them) and
serves it at `GET` and `PATCH /j/me/profile`, the `profile` endpoint group. Cedar is
asked `read-own-profile` and `write-own-profile` on `Profile::"<caller's id>"`
(`policies/accounts.cedar`). Only `user_editable` names may be written; anything else
is `422`.

A report is signed with its author's display name, and `signed-reports` forbids filing
without one: a claimed value can be relied on for that, because requiring it grants
nothing anyone could not claim.

```sh
curl -X PATCH $S/j/me/profile -H "authorization: Bearer $ALICE" -H "$JSON" \
  -d '{"display_name": "Alice", "timezone": "Europe/Berlin"}'     # 200, ETag "1"
ID=$(curl -s -X POST $S/api/departments/finance/reports -H "authorization: Bearer $ALICE" \
  -H "$JSON" -d '{"title": "Q3 travel costs"}' | jq -r .id)        # 201, "author_name": "Alice"
curl $S/api/me -H "authorization: Bearer $ALICE"                  # "claimed":{"display_name":"Alice",…}
```

Profiles are cached per principal for `security.identity.profiles.cache_ttl` (60 s
here). A write through this replica is seen by it at once; a write by another replica,
or by a sync job writing the store directly, within `cache_ttl`.

## 5. A key for a script

Alice wants a script to fetch reports without her password and without a token that
expires in five minutes. Logged in through Keycloak, she mints a signed API key at
`POST /j/keys` (the `keys` endpoint group; `minting` in `policies/accounts.cedar` lets
admins), restricted to the one action the script needs:

```sh
MINTED=$(curl -s -X POST $S/j/keys -H "authorization: Bearer $ALICE" -H "$JSON" \
  -d '{"actions": ["read-report"], "expires_in": "7d"}')
KEY=$(echo "$MINTED" | jq -r .key)

curl $S/api/reports/$ID -H "authorization: ApiKey $KEY"                     # 200
curl -i $S/api/departments/finance/reports -H "authorization: ApiKey $KEY"  # 403: not read-report
curl -i -X POST $S/j/keys -H "authorization: ApiKey $KEY" -H "$JSON" \
  -d '{"expires_in": "1h"}'                                                  # 403: a key never mints a key
curl -i -X POST $S/j/keys -H "authorization: Bearer $BOB" -H "$JSON" \
  -d '{"expires_in": "1h"}'                                                  # 403: bob is no admin
```

The key is a JWS this service signed (`typ: jenny-key+jwt`), owned by Alice and
carrying a snapshot of her resolved attributes, claimed values kept apart. It is
verified in memory against `security.signed_keys`: Keycloak is not asked, and the
script works while Keycloak is down. Other services verify it with the public key at
`GET /j/jwks.json`.

Per attribute, `on_api_key` says whether the snapshot stands (`snapshot`, the default)
or the owner's stored profile is read when the key is used (`reread`). `display_name`
is `reread`: filing needs one, and a user who clears theirs should stop their keys
filing too, not only themselves. Everything else keeps the snapshot, so a key whose
attributes are all snapshots verifies without any store.

A script that runs without any user, such as a nightly export, gets its key from the
operator, who holds the signing key, with the service's own binary:

```sh
cargo run -q --example identity --features server,security -- \
  --config-path examples/identity/config.yaml \
  keys mint --owner report-bot --action read-report --expires 7d --attr department=finance
```

Its `--attr` values are what the operator vouches for, read by the `claim` sources.
For keys a service looks up rather than verifies, revocable by deleting a line,
jenny also takes hashed API keys from a file (`AuthenticationConfig::with_api_key_enabled`).

## 6. Revoking it

With `security.signed_keys.revocation`, a key is revoked by its `jti` (`id` in the
mint answer). Alice revokes it with her token; whoever presents the key in full may
always revoke it, and `revoking` in `policies/accounts.cedar` lets admins revoke by
`jti` and `expires_at` alone:

```sh
curl -i -X DELETE $S/j/keys/$(echo "$MINTED" | jq -r .id) -H "authorization: Bearer $ALICE" \
  -H "$JSON" -d "{\"expires_at\": $(echo "$MINTED" | jq .expires_at)}"     # 204
curl -i $S/api/reports/$ID -H "authorization: ApiKey $KEY"                 # 401
```

`store: memory` keeps the list in this process. With `postgres` or `nats` every
replica re-reads it every `refresh_interval` (30 s here) and refuses the key from then
on; past `max_staleness` without a successful read it refuses every signed key.

## Opaque tokens: introspection

Some providers issue opaque (reference) tokens, which only the provider can read; a
service also introspects when it must see a token revoked at the provider at once,
rather than at its `exp`. With `security.identity.introspection` set, a bearer token
whose header is not a JWS is posted to the provider's introspection endpoint (RFC
7662), with this service's client id and secret, and the answer acts as the token's
claims. Answers are cached until the token's `exp`, at most `max_cache_ttl`.

Keycloak's access tokens are JWTs, so this realm makes one client's opaque to the
service: `reports-cli` signs with ES512, which the service's JWT library cannot read.
To it those tokens are opaque, and Keycloak vouches for them:

```sh
CLI=$(token bob Bob-dev-1 reports-cli)
curl $S/api/me -H "authorization: Bearer $CLI"
# {"id":"<sub>","credential":"opaque_token","attributes":{"department":"engineering",…}}
```

jenny holds the answer to the same rules as a JWT: `active`, an `exp` that has not
passed, a `sub`, an `aud` naming `reports` (`valid_audience` under `introspection`), and
an `azp` (else `client_id`) among `valid_authorizing_parties`, here `reports` and
`reports-cli`. Keycloak 26 already answers `active: false` to `reports` for a token
whose `aud` does not name it, but many providers answer for any live token of theirs,
whichever client asks. `other-cli`'s tokens name `reports` as their audience, so
Keycloak vouches for them, yet `reports` does not accept that client:

```sh
OTHER=$(token bob Bob-dev-1 other-cli)
curl -i $S/api/me -H "authorization: Bearer $OTHER"   # 401, counted as `audience`
```

Without `valid_audience` or `valid_authorizing_parties` the service does not start,
unless `skip_audience_validation: true` accepts any client's tokens explicitly.

## Test it

```sh
just test-identity
```

The recipe starts Keycloak (the same pinned image as the scaffold's compose file) on a
free port with this realm imported, waits for it, and runs
`cargo test -p jenny --example identity --features server,security` with
`JENNY_TEST_KEYCLOAK_ISSUER` set. The tests fetch real tokens with the password grant
and go through every step above. Without that variable they print "skipping" and pass,
except under `CI`. One test waits a minute: jenny allows 60 s of clock skew past a
token's `exp`.
