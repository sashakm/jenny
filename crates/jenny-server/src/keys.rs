//! Signed API keys in the runtime (ADR-023): the published JWKS, the mint and revoke
//! endpoints, and the `keys mint` and `keys revoke` subcommands.
//!
//! The format, verification, rotation and revocation are described in
//! [`jenny_security::authentication::signed_key`]. The runtime loads the signing keys
//! from `security.signed_keys` at startup and offers them as
//! [`JennyServer::signed_keys`](crate::JennyServer::signed_keys), for the service's
//! [`AuthenticationConfig`](jenny_security::AuthenticationConfig):
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use jenny_server::JennyServer;
//! # use jenny_security::{AuthenticationConfig, Authenticator, CedarAuthorizer};
//! # fn wire(mut server: JennyServer, cedar: CedarAuthorizer) -> anyhow::Result<()> {
//! let mut authentication = AuthenticationConfig::default();
//! if let Some(keys) = server.signed_keys() {
//!     authentication = authentication.with_signed_keys_enabled(keys);
//! }
//! let authentication: Arc<dyn Authenticator> = Arc::new(authentication);
//! server.with_authenticator(authentication.clone()); // the mint endpoint's
//! // Not needed with `security.policies`, whose authorizer is already in place:
//! server.with_authorizer(Arc::new(cedar))?;
//! # Ok(()) }
//! ```
//!
//! ### The JWKS
//!
//! `GET <framework_path>/jwks.json` (the `jwks` group) serves the public half of every
//! configured key, so other services can verify what this one mints.
//!
//! ### Minting over HTTP
//!
//! `POST <framework_path>/keys` (the `keys` group) mints a key for the caller, owned by
//! the caller and carrying the caller's attributes, and its claimed values apart
//! (`attrs.claimed`); what stands when the key is used is the identity schema's
//! `on_api_key` (ADR-024):
//!
//! ```json
//! { "scopes": ["project-1"], "actions": ["GET"], "expires_in": "7d" }
//! ```
//!
//! `scopes` and `actions` are optional; `expires_in` takes `30d`, `12h`, `90m` or
//! seconds, at most `security.signed_keys.max_ttl`. The caller must authenticate with
//! the authenticator given to [`with_authenticator`](crate::JennyServer::with_authenticator),
//! with something other than a signed key or a machine client certificate, and Cedar must
//! permit the action
//! `"mint-key"` on `Service::"<service_name>"`:
//!
//! ```cedar
//! permit (principal in Role::"Admin", action == Action::"mint-key", resource);
//! ```
//!
//! The service's own system principals are refused too. A denial is `403`; while stored
//! scopes are stale Cedar cannot decide, and minting and revoking answer `503` with
//! `Retry-After` (ADR-025). With a Cedar schema, declare
//! what this asks about:
//!
//! ```cedarschema
//! entity Service;
//! action "mint-key" appliesTo { principal: [User], resource: [Service] };
//! ```
//!
//! The answer, `201 Created`, is the only time the key is shown; the log names its id
//! (`jti`) only:
//!
//! ```json
//! { "key": "eyJ…", "id": "6f1c…", "issued_at": 1764400000, "expires_at": 1765004800 }
//! ```
//!
//! The group is served only when signing keys, an authenticator and an authorizer are
//! all there.
//!
//! ### Minting offline
//!
//! The service's own binary mints keys too, with nothing but `security.signed_keys`:
//! no listener, connection, pool or store is opened, and the configuration is read
//! only for `service_name` and that section.
//!
//! ```sh
//! my-notes --config-path config.yaml keys mint --owner ci-bot \
//!   --scope project-1 --action GET --expires 7d --attr 'roles=["Reader"]'
//! ```
//!
//! It prints the key and exits 0; a failure prints why and exits non-zero. An
//! `--attr` value is read as JSON when it is JSON, and as a string otherwise.
//!
//! ### Revoking
//!
//! Without `security.signed_keys.revocation`, a key is revoked only by its expiry, or by
//! retiring the `kid` that signed it. With it, the runtime keeps a revocation list in the
//! chosen store, refreshes every replica's copy every `refresh_interval`, and refuses
//! every signed key once the copy is older than `max_staleness`, unless `on_stale` is
//! `open` (see [`jenny_security::authentication::revocation`]):
//!
//! ```yaml
//! security:
//!   signed_keys:
//!     keys: [ … ]
//!     revocation:
//!       store: postgres        # the table jenny_revoked_keys in persistence.postgres
//!       # store: nats          # the bucket <namespace>-revoked-keys over messaging.nats
//!       # store: memory        # this process only: one replica, or tests
//!       refresh_interval: 30s
//!       max_staleness: 5m
//!       on_stale: closed       # or open
//! ```
//!
//! Readiness reports the list as `revocation-list`: under `closed`, a replica whose list
//! has not loaded or is too stale is not ready.
//!
//! `DELETE <framework_path>/keys/{jti}` (the `keys` group, behind the same
//! authenticator) revokes one key, answering `204 No Content`. Its body is either the
//! key itself, or the key's `exp` (seconds since the Unix epoch), with an optional
//! reason for the store:
//!
//! ```json
//! { "key": "eyJ…" }
//! { "expires_at": 1765004800, "reason": "leaked in a CI log" }
//! ```
//!
//! With the key, its `exp` and owner come from the key, which must have been signed by
//! this service, must not have expired, and must carry the `jti` of the path. Its owner
//! may always revoke it; a machine certificate of the owner's id counts as the owner here
//! (ADR-023 Decisions 5), which grants nothing the key in hand does not. Anyone else,
//! and any request with `expires_at` only, needs
//! Cedar to permit `Action::"revoke-key"` on `Service::"<service_name>"`, and a
//! credential other than a signed key (or another restricted one):
//!
//! ```cedar
//! permit (principal in Role::"Admin", action == Action::"revoke-key", resource);
//! ```
//!
//! With a Cedar schema, declare it beside `mint-key`:
//!
//! ```cedarschema
//! action "revoke-key" appliesTo { principal: [User], resource: [Service] };
//! ```
//!
//! The owner is the caller whose id is the key's `sub`, compared as strings: with
//! several authenticators that may issue the same id, a policy is the safer gate. While
//! a `closed` list is stale every signed key is refused, the one in the
//! `authorization` header too: revoke with another credential then. An `expires_at`
//! that has passed is refused with 422, since there is nothing left to revoke.
//!
//! An `expires_at` past what `max_ttl` allows is cut to it. The route is served only
//! with `revocation` configured.
//!
//! The service's binary revokes a key too, with the store's configuration and no
//! running service. It reads `service_name`, `security.signed_keys.revocation`, and
//! `persistence.postgres` or `messaging.nats` (with `messaging.namespace`), and
//! never the signing keys:
//!
//! ```sh
//! my-notes --config-path config.yaml keys revoke 6f1c… --expires-at 1765004800 \
//!   --reason "leaked in a CI log"
//! ```
//!
//! `--expires-at` takes seconds since the Unix epoch or an RFC 3339 time. Every replica
//! refuses the key from its next refresh on. The subcommand connects to NATS with
//! `messaging.nats` alone: a [`nats_options`](crate::JennyServer::nats_options) hook in
//! the service's code does not run, so credentials only that hook supplies must be in
//! the configuration (or the environment) for it.
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use jenny_core::domain::{CredentialKind, DomainError, Principal, PrincipalKind};
use jenny_core::port::Store;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};
use jenny_rest::security::Authentication;
use jenny_rest::{Path, Problem};
use jenny_security::authentication::revocation::{
    Revocation, RevocationList, RevocationStore, RevokeRequest, RevokedKey, revoke,
};
use jenny_security::authentication::signed_key::{
    LEEWAY_SECONDS, MintError, MintRequest, MintedKey, SignedKeys, SignedKeysConfig, parse_duration,
};

use crate::config::{ConfigSource, ServerArgs};

/// The action the mint endpoint asks Cedar about.
pub const MINT_ACTION: &str = "mint-key";
/// The action the revoke endpoint asks Cedar about, unless the caller owns the key.
pub const REVOKE_ACTION: &str = "revoke-key";
/// The entity kind of the resource the mint and revoke endpoints ask about:
/// `Service::"<name>"`.
pub const SERVICE_KIND: &str = "Service";
/// The table `revocation.store: postgres` keeps the revocation list in.
pub const REVOCATION_TABLE: &str = "jenny_revoked_keys";

/// The bucket `revocation.store: nats` keeps the revocation list in, for `namespace`.
pub fn revocation_bucket(namespace: &str) -> String {
    format!("{namespace}-revoked-keys")
}

/// The JWKS at `route`.
pub(crate) fn jwks_router(keys: &SignedKeys, route: &str) -> Router {
    let document = serde_json::to_value(keys.jwks()).expect("a JWK set serialises");
    Router::new().route(
        route,
        get(move || {
            let document = document.clone();
            async move {
                (
                    [(header::CACHE_CONTROL, "public, max-age=300")],
                    Json(document),
                )
            }
        }),
    )
}

#[derive(Clone)]
struct Minting {
    keys: Arc<SignedKeys>,
    authorizer: Arc<dyn Authorizer>,
    service: String,
}

/// `POST route`, behind `authenticator`.
pub(crate) fn mint_router(
    keys: Arc<SignedKeys>,
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    service: &str,
    route: &str,
) -> Router {
    Router::new()
        .route(route, post(mint))
        .with_state(Minting {
            keys,
            authorizer,
            service: service.to_string(),
        })
        .layer(Authentication::required(authenticator))
}

/// What a caller asks to mint.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MintBody {
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    actions: Option<Vec<String>>,
    expires_in: Lifetime,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Lifetime {
    Seconds(u64),
    Text(String),
}

impl Lifetime {
    fn duration(&self) -> Result<Duration, String> {
        match self {
            Self::Seconds(seconds) => Ok(Duration::from_secs(*seconds)),
            Self::Text(text) => parse_duration(text),
        }
    }
}

#[derive(Serialize)]
struct Minted<'a> {
    key: &'a str,
    id: &'a str,
    issued_at: u64,
    expires_at: u64,
}

impl<'a> From<&'a MintedKey> for Minted<'a> {
    fn from(minted: &'a MintedKey) -> Self {
        Self {
            key: minted.key(),
            id: minted.id(),
            issued_at: minted.issued_at(),
            expires_at: minted.expires_at(),
        }
    }
}

async fn mint(
    State(minting): State<Minting>,
    Extension(caller): Extension<Principal>,
    body: Bytes,
) -> Response {
    let body: MintBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => return Problem::invalid(format!("invalid mint request: {e}")).into_response(),
    };
    let expires_in = match body.expires_in.duration() {
        Ok(duration) => duration,
        Err(e) => return Problem::invalid(format!("`expires_in`: {e}")).into_response(),
    };
    // Before policies are asked: no policy can let a signed key or a machine
    // certificate mint (ADR-023). A user's certificate mints (Decisions 6).
    if caller
        .credential()
        .is_some_and(|credential| credential.kind() == CredentialKind::SignedKey)
    {
        return Problem::forbidden(MintError::SignedKeyCaller.to_string()).into_response();
    }
    if caller.kind() == PrincipalKind::Certificate {
        return Problem::forbidden(MintError::CertificateCaller.to_string()).into_response();
    }
    let request = AccessRequest::new(
        MINT_ACTION,
        Resource::new(SERVICE_KIND, minting.service.as_str()),
    );
    if let Err(e) = minting.authorizer.authorize(&caller, &request).await {
        return Problem::from(e).into_response();
    }
    match minting
        .keys
        .mint_for(&caller, body.scopes, body.actions, expires_in)
    {
        Ok(minted) => {
            info!(
                jti = minted.id(),
                kid = minting.keys.signing_kid(),
                expires_at = minted.expires_at(),
                "minted a signed key"
            );
            (
                StatusCode::CREATED,
                [(header::CACHE_CONTROL, "no-store")],
                Json(Minted::from(&minted)),
            )
                .into_response()
        }
        Err(
            e @ (MintError::SignedKeyCaller
            | MintError::SystemCaller
            | MintError::CertificateCaller),
        ) => Problem::forbidden(e.to_string()).into_response(),
        Err(e) if e.is_refusal() => Problem::unprocessable(e.to_string()).into_response(),
        Err(e) => {
            warn!("could not mint a signed key: {e}");
            Problem::internal("could not mint the key").into_response()
        }
    }
}

#[derive(Clone)]
struct Revoking {
    keys: Arc<SignedKeys>,
    authorizer: Arc<dyn Authorizer>,
    service: String,
    store: Arc<dyn Store<RevokedKey>>,
    list: Arc<RevocationList>,
}

/// `DELETE route/{jti}`, behind `authenticator`.
pub(crate) fn revoke_router(
    keys: Arc<SignedKeys>,
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    service: &str,
    route: &str,
    store: Arc<dyn Store<RevokedKey>>,
    list: Arc<RevocationList>,
) -> Router {
    Router::new()
        .route(&format!("{route}/{{jti}}"), delete(revoke_key))
        .with_state(Revoking {
            keys,
            authorizer,
            service: service.to_string(),
            store,
            list,
        })
        .layer(Authentication::required(authenticator))
}

/// What a caller asks to revoke: the key itself, or its `exp`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    reason: Option<String>,
}

async fn revoke_key(
    State(revoking): State<Revoking>,
    Extension(caller): Extension<Principal>,
    Path(jti): Path<String>,
    body: Bytes,
) -> Response {
    let body: RevokeBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => return Problem::invalid(format!("invalid revoke request: {e}")).into_response(),
    };
    let (expires_at, owned) = match (&body.key, body.expires_at) {
        (Some(key), None) => {
            // Not `verify`: revoking works while the list is stale, for a caller who
            // authenticated otherwise than with a signed key (authentication checks it).
            let claims = match revoking.keys.verify_ignoring_revocation(key) {
                Ok(claims) => claims,
                Err(e) => return Problem::unprocessable(format!("`key`: {e}")).into_response(),
            };
            if claims.jti != jti {
                return Problem::unprocessable(format!(
                    "`key` is the key `{}`, not `{jti}`",
                    claims.jti
                ))
                .into_response();
            }
            // A machine certificate of the owner's id too: it holds the key anyway.
            let owned = matches!(
                caller.kind(),
                PrincipalKind::User | PrincipalKind::Certificate
            ) && caller.id() == claims.sub;
            (claims.exp, owned)
        }
        (None, Some(expires_at)) => {
            // No key lives longer than `max_ttl` from now, so no entry needs to either.
            let latest = unix_now() + revoking.keys.max_ttl().as_secs() + LEEWAY_SECONDS;
            (expires_at.min(latest), false)
        }
        _ => {
            return Problem::invalid("give either `key` or `expires_at`, not both or neither")
                .into_response();
        }
    };
    if !owned {
        // Before policies are asked, as for minting: a restricted credential revokes
        // only keys of its own owner, presented in full.
        if caller.credential().is_some_and(|credential| {
            credential.kind() == CredentialKind::SignedKey || credential.is_restricted()
        }) {
            return Problem::forbidden(
                "a signed key may revoke only its owner's keys, presented in full",
            )
            .into_response();
        }
        let request = AccessRequest::new(
            REVOKE_ACTION,
            Resource::new(SERVICE_KIND, revoking.service.as_str()),
        );
        if let Err(e) = revoking.authorizer.authorize(&caller, &request).await {
            return Problem::from(e).into_response();
        }
    }
    let mut request = RevokeRequest::new(&jti, expires_at);
    if let Some(reason) = body.reason {
        request = request.with_reason(reason);
    }
    match revoke(revoking.store.as_ref(), &revoking.list, request).await {
        Ok(Revocation::Expired) => Problem::unprocessable(
            "that `exp` has passed: the key is refused anyway, and nothing was revoked",
        )
        .into_response(),
        Ok(outcome) => {
            info!(
                jti,
                outcome = outcome_name(&outcome),
                "revoked a signed key"
            );
            (
                StatusCode::NO_CONTENT,
                [(header::CACHE_CONTROL, "no-store")],
            )
                .into_response()
        }
        Err(e @ DomainError::Invalid { .. }) => Problem::invalid(e.to_string()).into_response(),
        Err(e) => {
            warn!(jti, "could not revoke a signed key: {e}");
            Problem::internal("could not revoke the key").into_response()
        }
    }
}

fn outcome_name(outcome: &Revocation) -> &'static str {
    match outcome {
        Revocation::Recorded(_) => "recorded",
        Revocation::AlreadyRevoked(_) => "already_revoked",
        _ => "expired",
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// What the service's binary can do instead of serving.
#[derive(Clone, Debug, clap::Subcommand)]
pub enum Command {
    /// Signed API keys (ADR-023).
    #[command(subcommand)]
    Keys(KeysCommand),
}

/// `keys …`.
#[derive(Clone, Debug, clap::Subcommand)]
pub enum KeysCommand {
    /// Mint a signed API key with the configured signing key and print it.
    Mint(MintArgs),
    /// Put a signed key on the revocation list, through the configured store.
    Revoke(RevokeArgs),
}

/// `keys revoke …`.
#[derive(Clone, Debug, clap::Args)]
pub struct RevokeArgs {
    /// The key's id, its `jti`.
    pub jti: String,
    /// The key's `exp`: seconds since the Unix epoch, or an RFC 3339 time. The entry is
    /// kept until then.
    #[arg(long, value_parser = parse_timestamp)]
    pub expires_at: u64,
    /// Why, stored with the entry.
    #[arg(long)]
    pub reason: Option<String>,
}

fn parse_timestamp(text: &str) -> Result<u64, String> {
    if let Ok(seconds) = text.trim().parse::<u64>() {
        return Ok(seconds);
    }
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .map_err(|_| format!("`{text}` is not a time: seconds since the Unix epoch, or RFC 3339"))
        .and_then(|time| {
            u64::try_from(time.timestamp()).map_err(|_| format!("`{text}` is before 1970"))
        })
}

/// `keys mint …`.
#[derive(Clone, Debug, clap::Args)]
pub struct MintArgs {
    /// The key's owner: the principal it authenticates as.
    #[arg(long)]
    pub owner: String,
    /// A `Scope` entity id the key is good for; repeat for more. None: unscoped.
    #[arg(long = "scope", value_name = "ID")]
    pub scopes: Vec<String>,
    /// An action the key is good for; repeat for more. None: every action.
    #[arg(long = "action", value_name = "NAME")]
    pub actions: Vec<String>,
    /// How long the key lives: `30d`, `12h`, `90m` or seconds, at most `max_ttl`.
    #[arg(long, value_parser = parse_duration)]
    pub expires: Duration,
    /// An attribute of the owner, `key=value`; the value is JSON if it parses as JSON,
    /// else a string. Repeat for more.
    #[arg(long = "attr", value_name = "KEY=VALUE", value_parser = parse_attribute)]
    pub attributes: Vec<(String, Value)>,
}

fn parse_attribute(text: &str) -> Result<(String, Value), String> {
    let (key, value) = text
        .split_once('=')
        .filter(|(key, _)| !key.trim().is_empty())
        .ok_or_else(|| format!("`{text}` is not `key=value`"))?;
    let value = serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()));
    Ok((key.trim().to_string(), value))
}

/// Run `command` with the configuration `args` names, for `service` unless
/// `service_name` says otherwise, and return what to print.
///
/// Reads `service_name` and `security.signed_keys` only, and opens nothing:
/// [`JennyServer::from_args`](crate::JennyServer::from_args) calls it before anything
/// else, prints the result and exits.
///
/// `keys revoke` reads `security.signed_keys.revocation` and its store's section
/// instead, and connects to that store on a runtime of its own.
pub fn run(
    command: &Command,
    args: &ServerArgs,
    service: &jenny_core::Service,
) -> anyhow::Result<String> {
    let source = ConfigSource::load(args)?;
    let service_name = match source.section::<String>("service_name") {
        Ok(name) if !name.trim().is_empty() => name,
        _ => service.name.clone(),
    };
    match command {
        Command::Keys(KeysCommand::Mint(mint)) => run_mint(mint, &source, service_name),
        Command::Keys(KeysCommand::Revoke(revoke)) => {
            let (revoke, source) = (revoke.clone(), source.clone());
            // On a thread and runtime of its own: `main` may already be inside one.
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(run_revoke(&revoke, &source, &service_name))
            })
            .join()
            .map_err(|_| anyhow::anyhow!("`keys revoke` panicked"))?
        }
    }
}

fn run_mint(mint: &MintArgs, source: &ConfigSource, issuer: String) -> anyhow::Result<String> {
    if !source.has_section("security.signed_keys") {
        anyhow::bail!("`security.signed_keys` is not configured: there is no key to sign with");
    }
    let config: SignedKeysConfig = source
        .section("security.signed_keys")
        .map_err(|e| anyhow::anyhow!("invalid `security.signed_keys`: {e}"))?;
    let keys = config
        .load(issuer)
        .map_err(|e| anyhow::anyhow!("invalid `security.signed_keys`: {e}"))?;
    let mut request = MintRequest::new(&mint.owner, mint.expires)
        .with_attributes(mint.attributes.iter().cloned());
    if !mint.scopes.is_empty() {
        request = request.with_scopes(mint.scopes.iter().cloned());
    }
    if !mint.actions.is_empty() {
        request = request.with_actions(mint.actions.iter().cloned());
    }
    let minted = keys.mint(&request)?;
    Ok(minted.key().to_string())
}

async fn run_revoke(
    args: &RevokeArgs,
    source: &ConfigSource,
    service_name: &str,
) -> anyhow::Result<String> {
    if !source.has_section("security.signed_keys.revocation") {
        anyhow::bail!(
            "`security.signed_keys.revocation` is not configured: without a store, a key is \
             revoked by its expiry or by retiring its `kid`"
        );
    }
    let config: jenny_security::authentication::revocation::RevocationConfig = source
        .section("security.signed_keys.revocation")
        .map_err(|e| anyhow::anyhow!("invalid `security.signed_keys.revocation`: {e}"))?;
    let settings = config
        .settings()
        .map_err(|e| anyhow::anyhow!("invalid `security.signed_keys.revocation`: {e}"))?;
    // Only to call the use case: this process refreshes nothing.
    let list = RevocationList::new(settings);
    let mut request = RevokeRequest::new(&args.jti, args.expires_at);
    if let Some(reason) = &args.reason {
        request = request.with_reason(reason);
    }
    let outcome = match config.store {
        RevocationStore::Memory => anyhow::bail!(
            "`revocation.store: memory` lives inside the running service: revoke over HTTP \
             (`DELETE <framework_path>/keys/{{jti}}`), or use a postgres or nats store"
        ),
        RevocationStore::Postgres => revoke_in_postgres(source, &list, request).await?,
        RevocationStore::Nats => revoke_in_nats(source, service_name, &list, request).await?,
    };
    Ok(match outcome {
        Revocation::Recorded(entry) => format!(
            "revoked `{}` until {}; every replica refuses it from its next refresh",
            entry.jti, entry.expires_at
        ),
        Revocation::AlreadyRevoked(entry) => {
            format!(
                "`{}` was revoked already, until {}",
                entry.jti, entry.expires_at
            )
        }
        _ => format!("`{}` has expired already: nothing to revoke", args.jti),
    })
}

#[cfg(feature = "persistence")]
async fn revoke_in_postgres(
    source: &ConfigSource,
    list: &RevocationList,
    request: RevokeRequest,
) -> anyhow::Result<Revocation> {
    let config: jenny_persistence::PostgresConfig = if source.has_section("persistence.postgres") {
        source
            .section("persistence.postgres")
            .map_err(|e| anyhow::anyhow!("invalid `persistence.postgres`: {e}"))?
    } else {
        Default::default()
    };
    anyhow::ensure!(
        config.url.is_some(),
        "`revocation.store: postgres` needs `persistence.postgres.url` \
         (JENNY__PERSISTENCE__POSTGRES__URL)"
    );
    let postgres = jenny_persistence::Postgres::connect_lazy(&config)?;
    let store = postgres.documents_in::<RevokedKey>(REVOCATION_TABLE);
    let result = async {
        postgres
            .prepare()
            .await
            .map_err(|e| e.context("preparing the Postgres schema"))?;
        Ok(revoke(&store, list, request).await?)
    }
    .await;
    postgres.close().await;
    result
}

#[cfg(not(feature = "persistence"))]
async fn revoke_in_postgres(
    _: &ConfigSource,
    _: &RevocationList,
    _: RevokeRequest,
) -> anyhow::Result<Revocation> {
    anyhow::bail!("`revocation.store: postgres` needs jenny's `persistence` feature")
}

#[cfg(feature = "messaging")]
async fn revoke_in_nats(
    source: &ConfigSource,
    service_name: &str,
    list: &RevocationList,
    request: RevokeRequest,
) -> anyhow::Result<Revocation> {
    let config: jenny_messaging::NatsConnectionConfig = if source.has_section("messaging.nats") {
        source
            .section("messaging.nats")
            .map_err(|e| anyhow::anyhow!("invalid `messaging.nats`: {e}"))?
    } else {
        Default::default()
    };
    anyhow::ensure!(
        config.url.is_some(),
        "`revocation.store: nats` needs `messaging.nats.url` (JENNY__MESSAGING__NATS__URL)"
    );
    let namespace = source
        .section::<String>("messaging.namespace")
        .ok()
        .filter(|namespace| !namespace.trim().is_empty())
        .unwrap_or_else(|| service_name.to_string());
    let nats = jenny_messaging::kv::Nats::new(config, namespace.clone());
    let store = nats.kv_in::<RevokedKey>(&revocation_bucket(&namespace));
    let result = async {
        nats.prepare()
            .await
            .map_err(|e| e.context("preparing the NATS connection (`messaging.nats`)"))?;
        Ok(revoke(&store, list, request).await?)
    }
    .await;
    nats.close().await;
    result
}

#[cfg(not(feature = "messaging"))]
async fn revoke_in_nats(
    _: &ConfigSource,
    _: &str,
    _: &RevocationList,
    _: RevokeRequest,
) -> anyhow::Result<Revocation> {
    anyhow::bail!("`revocation.store: nats` needs jenny's `messaging` feature")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn attributes_are_json_when_they_parse_and_strings_otherwise() {
        assert_eq!(
            parse_attribute(r#"roles=["A","B"]"#),
            Ok(("roles".into(), serde_json::json!(["A", "B"])))
        );
        assert_eq!(
            parse_attribute("tenant=acme"),
            Ok(("tenant".into(), Value::String("acme".into())))
        );
        assert_eq!(
            parse_attribute("level=3"),
            Ok(("level".into(), serde_json::json!(3)))
        );
        assert_eq!(
            parse_attribute("url=a=b"),
            Ok(("url".into(), Value::String("a=b".into())))
        );
        assert!(parse_attribute("novalue").is_err());
        assert!(parse_attribute("=x").is_err());
    }

    #[test]
    fn the_subcommand_parses_around_the_global_flags() {
        let args = ServerArgs::try_parse_from([
            "svc",
            "keys",
            "mint",
            "--owner",
            "ci",
            "--scope",
            "p-1",
            "--scope",
            "p-2",
            "--action",
            "GET",
            // A gRPC method, by its full path (ADR-021).
            "--action",
            "/notes.v1.Notes/Get",
            "--expires",
            "7d",
            "--attr",
            "tenant=acme",
            "--config-path",
            "x.yaml",
        ])
        .unwrap();
        assert_eq!(args.config_path.as_deref(), Some("x.yaml"));
        let Some(Command::Keys(KeysCommand::Mint(mint))) = args.command else {
            panic!("no mint command");
        };
        assert_eq!(mint.owner, "ci");
        assert_eq!(mint.scopes, ["p-1", "p-2"]);
        assert_eq!(mint.actions, ["GET", "/notes.v1.Notes/Get"]);
        assert_eq!(mint.expires, Duration::from_secs(7 * 86400));

        assert!(ServerArgs::try_parse_from(["svc", "keys", "mint", "--owner", "ci"]).is_err());
        assert!(
            ServerArgs::try_parse_from([
                "svc",
                "keys",
                "mint",
                "--owner",
                "ci",
                "--expires",
                "soon"
            ])
            .is_err()
        );
        assert!(
            ServerArgs::try_parse_from(["svc"])
                .unwrap()
                .command
                .is_none()
        );
    }

    #[test]
    fn revoke_parses_a_jti_and_a_time_in_either_form() {
        let parse = |at: &str| {
            let args = ServerArgs::try_parse_from([
                "svc",
                "keys",
                "revoke",
                "j-1",
                "--expires-at",
                at,
                "--reason",
                "leaked",
            ])?;
            let Some(Command::Keys(KeysCommand::Revoke(revoke))) = args.command else {
                panic!("no revoke command");
            };
            Ok::<_, clap::Error>(revoke)
        };
        let revoke = parse("1765004800").unwrap();
        assert_eq!(revoke.jti, "j-1");
        assert_eq!(revoke.expires_at, 1_765_004_800);
        assert_eq!(revoke.reason.as_deref(), Some("leaked"));
        assert_eq!(
            parse("2025-12-06T07:06:40Z").unwrap().expires_at,
            1_765_004_800
        );
        assert_eq!(
            parse("2025-12-06T08:06:40+01:00").unwrap().expires_at,
            1_765_004_800
        );
        assert!(parse("tomorrow").is_err());
        assert!(parse("1969-12-31T00:00:00Z").is_err());
        assert!(
            ServerArgs::try_parse_from(["svc", "keys", "revoke", "j-1"]).is_err(),
            "--expires-at is required"
        );
    }
}
