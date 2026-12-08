# jenny-security

Authentication and Cedar authorization for the jenny framework.

`jenny-security` is part of [jenny](https://github.com/sashakm/jenny), a pragmatic hexagonal webservice framework for Rust. It is a **driven adapter**: it implements the core's `Authenticator` and `Authorizer` ports.

Services depend on the [`jenny`](https://crates.io/crates/jenny) facade, not on this crate directly: enable the `security` feature and use it as `jenny::security`.

```toml
[dependencies]
jenny = { version = "0.1", features = ["security"] }
```

## What it holds

- `AuthenticationConfig`: JWTs against a JWKS, hashed and signed API keys (`signed_key::SignedKeys`, with a revocation list), client certificates, and opaque tokens through introspection
- `KeyPolicy`, the key-algorithm policy every key passes
- `CedarAuthorizer`: Cedar policies from a `PolicySource` such as `PolicyFiles`, reloaded atomically, with stored scopes and delegated templates
- `identity`: the identity attribute schema (`IdentitySchema`, `IdentityAuthenticator`); `profiles`: stored profiles

## Learn more

- [API documentation](https://docs.rs/jenny) of the facade
- [The website](https://sashakm.github.io/jenny), with tutorials and the configuration guide
- [The repository](https://github.com/sashakm/jenny)
- [ADR-011](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-011-cedar-authorization.md): Cedar authorization
- [ADR-023](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-023-credentials-signed-keys-algorithms-mtls.md): credentials, signed keys, algorithms and mTLS
- [ADR-024](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-024-identity-attributes.md): identity attributes
- [ADR-025](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-025-scopes-and-delegated-policies.md): scopes and delegated policies

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/sashakm/jenny/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/sashakm/jenny/blob/main/LICENSE-MIT), at your option.
