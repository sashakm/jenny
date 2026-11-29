//! Signed API keys in the runtime (ADR-023): the published JWKS, the mint endpoint and
//! the `keys mint` subcommand.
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
//! the caller and carrying the caller's attributes:
//!
//! ```json
//! { "scopes": ["project-1"], "actions": ["GET"], "expires_in": "7d" }
//! ```
//!
//! `scopes` and `actions` are optional; `expires_in` takes `30d`, `12h`, `90m` or
//! seconds, at most `security.signed_keys.max_ttl`. The caller must authenticate with
//! the authenticator given to [`with_authenticator`](crate::JennyServer::with_authenticator),
//! with something other than a signed key, and Cedar must permit the action
//! `"mint-key"` on `Service::"<service_name>"`:
//!
//! ```cedar
//! permit (principal in Role::"Admin", action == Action::"mint-key", resource);
//! ```
//!
//! The service's own system principals are refused too. With a Cedar schema, declare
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
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use jenny_core::domain::{CredentialKind, Principal};
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};
use jenny_rest::Problem;
use jenny_rest::security::Authentication;
use jenny_security::authentication::signed_key::{
    MintError, MintRequest, MintedKey, SignedKeys, SignedKeysConfig, parse_duration,
};

use crate::config::{ConfigSource, ServerArgs};

/// The action the mint endpoint asks Cedar about.
pub const MINT_ACTION: &str = "mint-key";
/// The entity kind of the resource the mint endpoint asks about: `Service::"<name>"`.
pub const SERVICE_KIND: &str = "Service";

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
    // Before policies are asked: no policy can let a signed key mint (ADR-023).
    if caller
        .credential()
        .is_some_and(|credential| credential.kind() == CredentialKind::SignedKey)
    {
        return Problem::forbidden(MintError::SignedKeyCaller.to_string()).into_response();
    }
    let request = AccessRequest::new(
        MINT_ACTION,
        Resource::new(SERVICE_KIND, minting.service.as_str()),
    );
    if let Err(e) = minting.authorizer.authorize(&caller, &request).await {
        return Problem::forbidden(e.to_string()).into_response();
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
        Err(e @ (MintError::SignedKeyCaller | MintError::SystemCaller)) => {
            Problem::forbidden(e.to_string()).into_response()
        }
        Err(e) if e.is_refusal() => Problem::unprocessable(e.to_string()).into_response(),
        Err(e) => {
            warn!("could not mint a signed key: {e}");
            Problem::internal("could not mint the key").into_response()
        }
    }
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
pub fn run(
    command: &Command,
    args: &ServerArgs,
    service: &jenny_core::Service,
) -> anyhow::Result<String> {
    let Command::Keys(KeysCommand::Mint(mint)) = command;
    let source = ConfigSource::load(args)?;
    let issuer = match source.section::<String>("service_name") {
        Ok(name) if !name.trim().is_empty() => name,
        _ => service.name.clone(),
    };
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
        assert_eq!(mint.actions, ["GET"]);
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
}
