+++
title = "Authentication"
description = "JWTs from your identity provider, hashed and signed API keys, client certificates, and TLS that reloads itself."
weight = 70
+++

Verifying a credential is a driven adapter behind the `Authenticator` port; extracting it
is the inbound adapter's job, the same way for REST and gRPC. Whatever authenticated a
request, the use case sees one `Principal`.

- **JWTs** are verified against the identity provider's JWKS. Only one key-algorithm
  policy ever verifies a token: EdDSA, ECDSA on P-256 and P-384, RSA of 2048 bits and
  up; HMAC, DSA and `none` never. Opaque tokens can go through introspection, held to
  the same audience rules as JWTs.
- **Hashed API keys** are looked up by their hash.
- **Signed API keys** are minted by the service itself and verify in memory with no
  lookup at all. They can be held to scopes and actions, are revoked by id into a store
  every replica reads, and their public keys are published as a JWKS.
- **Client certificates**, from the service's own TLS listener or forwarded by a
  trusted proxy, authenticate a machine, or a person when their CA is listed.

```yaml
server:
  tls:
    cert: /etc/tls/tls.crt          # reloaded when cert-manager rotates it
    key: /etc/tls/tls.key
    client_ca: /etc/tls/ca.crt
    client_auth: optional           # none | optional | required
```

```sh
my-notes keys mint --owner ci-bot --scope project-1 --action GET --expires 7d
```

## Go deeper

- API docs: [`jenny-security`](https://docs.rs/jenny-security/latest/jenny_security/),
  [`AuthenticationConfig`](https://docs.rs/jenny-security/latest/jenny_security/struct.AuthenticationConfig.html),
  [`signed_key`](https://docs.rs/jenny-security/latest/jenny_security/signed_key/index.html),
  [`certificate`](https://docs.rs/jenny-security/latest/jenny_security/certificate/index.html),
  [`Authenticator`](https://docs.rs/jenny/latest/jenny/port/outbound/trait.Authenticator.html)
- Decision: [ADR-023 credentials, signed keys, algorithms and mTLS](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-023-credentials-signed-keys-algorithms-mtls.md)
- Examples: [`identity`](https://github.com/sashakm/jenny/tree/main/examples/identity)
  (Keycloak tokens, signed keys),
  [`helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk)
  (people's JWTs beside integrations' keys)
