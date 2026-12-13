//! Driven adapters for the security ports.
//!
//! The ports themselves — [`Authenticator`] and [`Authorizer`] — are owned by the
//! core, because the application needs to *ask* those questions without caring how
//! they are answered. This crate supplies the answering machinery:
//!
//! | Port | Implementation here |
//! |---|---|
//! | [`Authenticator`] | [`AuthenticationConfig`] — OIDC/JWT verification against a JWKS, hashed API-key lookup, [signed API keys](authentication::signed_key) verified in memory, and [client certificates](authentication::certificate) the TLS handshake verified |
//! | [`Authorizer`] | [`CedarAuthorizer`] — [Cedar](https://www.cedarpolicy.com) policies, optionally validated against a schema, loaded from a [`PolicySource`] such as [`PolicyFiles`] and reloaded, swapped atomically, with stored scopes and memberships as entity parents ([`with_scopes`](CedarAuthorizer::with_scopes), [`ScopesCheck`], ADR-025) and delegable templates linked within a scope ([`with_policy_links`](CedarAuthorizer::with_policy_links)) |
//!
//! An [identity attribute schema](identity) (ADR-024, opt-in) says which attributes a
//! principal carries and where each comes from: [`IdentityAuthenticator`] wraps any
//! authenticator with one, and [`CedarAuthorizer::with_identity_schema`] generates Cedar's
//! `User` and `Certificate` types from it. Attributes a credential does not carry come from a principal's
//! stored [profile](profiles), cached per principal, which users and admins write
//! through the [`UserProfiles`] use cases, and from the identity provider's
//! [`userinfo`] endpoint. A client certificate's fields are sources too, and
//! `on_api_key` decides per attribute whether an API key's snapshot stands or its
//! owner's profile is read again. Opaque bearer tokens authenticate through the provider's
//! [token introspection](authentication::introspection); both calls have a timeout, a
//! per-token cache and failure caching ([`remote`]).
//!
//! Tokens verify only with the keys and algorithms of one [`KeyPolicy`](authentication::policy::KeyPolicy) (ADR-023):
//! Ed25519, P-256 and P-384, and RSA with a modulus of at least 2048 bits. Symmetric
//! `oct` keys, other curves, DSA and `none` are refused; a refused key is dropped from
//! the fetched key set with a warning, and a token's `alg` must fit its key. The same
//! policy checks the service's own signing keys, which mint
//! [signed API keys](authentication::signed_key): keys that verify with no lookup and
//! can be restricted to scopes and actions, and with a store, revoked one by one through
//! a [revocation list](authentication::revocation) held in memory.
//!
//! Nothing in here knows about HTTP. Lifting credentials off a request is the inbound
//! adapter's job — `jenny-rest` does it for HTTP — and this crate takes the
//! [`Credentials`] that produced and decides whether they are real.
//!
//! [`Authenticator`]: jenny_core::port::outbound::Authenticator
//! [`Authorizer`]: jenny_core::port::outbound::Authorizer
//! [`Credentials`]: jenny_core::domain::Credentials

#![forbid(unsafe_code)]

pub mod authentication;
pub mod authorization;
/// Fuzz targets: one function per parser or verifier on the authentication path, and
/// per Cedar input jenny builds, asserting its invariants by panicking (ADR-036).
/// Compiled only for this crate's tests and under `cargo-fuzz`'s `--cfg fuzzing`,
/// never into a normal build.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
pub mod identity;
pub mod profiles;
pub mod remote;
pub mod userinfo;

#[doc(inline)]
pub use authentication::certificate::{CertificateUser, CertificateUsers};
#[doc(inline)]
pub use authentication::introspection::{Introspection, IntrospectionConfig};
#[doc(inline)]
pub use authentication::*;
#[doc(inline)]
pub use authorization::*;
#[doc(inline)]
pub use identity::{IdentityAuthenticator, IdentitySchema, IdentitySchemaError};
#[doc(inline)]
pub use profiles::{CachedProfiles, ProfilesConfig, UserProfiles};
#[doc(inline)]
pub use userinfo::{Userinfo, UserinfoConfig};

// Re-exported so that wiring code needs one `use jenny_security::…` rather than two.
pub use jenny_core::domain::{
    AuthenticationError, AuthorizationError, ClientCertificate, CredentialDescriptor,
    CredentialKind, Credentials, Principal, PrincipalBuilder,
};
pub use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};

mod utils;
