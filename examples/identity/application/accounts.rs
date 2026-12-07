//! Who the caller is, as the service sees them: what `GET /api/me` answers.
//!
//! This is the only place the example shows a principal's attributes back, so that the
//! walkthrough (README, steps 2 and 3) can show what a token turned into. A service
//! rarely needs it: its use cases ask Cedar, which reads the same attributes.

use std::collections::BTreeMap;

use jenny::{Context, DomainResult, use_cases};
use serde_json::Value;

/// A caller as jenny resolved them (ADR-024).
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// The principal's id: the identity provider's `sub`, or a key's owner.
    pub id: String,
    /// What it authenticated with: `jwt`, `opaque_token`, `signed_key`, …
    pub credential: Option<String>,
    /// The actions a restricted key is held to; `None` for any other credential.
    pub actions: Option<Vec<String>>,
    /// Trusted attributes: `principal.<name>` to Cedar.
    pub attributes: BTreeMap<String, Value>,
    /// What the caller said about themselves: `principal.claimed.<name>` to Cedar.
    pub claimed: BTreeMap<String, Value>,
}

/// The account use case. No state: everything comes with the request's principal.
#[derive(Clone, Default)]
pub struct Accounts;

#[use_cases]
impl Accounts {
    pub fn new() -> Self {
        Self
    }

    /// The caller, as the authenticator resolved them. Asks Cedar nothing: everyone may
    /// see what the service knows about themselves, and nothing about anyone else.
    pub async fn me(&self, cx: &Context) -> DomainResult<Account> {
        let principal = cx.require_principal()?;
        let credential = principal.credential();
        Ok(Account {
            id: principal.id().to_string(),
            credential: credential.map(|c| c.kind().to_string()),
            actions: credential.and_then(|c| c.actions()).map(<[String]>::to_vec),
            attributes: principal
                .attributes()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            claimed: principal
                .claimed()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use jenny::{DomainError, Principal};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn the_caller_sees_trusted_and_claimed_values_apart() {
        let principal = Principal::builder("u-1")
            .with_attribute("department", json!("finance"))
            .with_claimed("display_name", json!("Alice"))
            .build();
        let me = Accounts::new()
            .me(&Context::new().with_principal(principal))
            .await
            .unwrap();
        assert_eq!(me.id, "u-1");
        assert_eq!(me.attributes["department"], json!("finance"));
        assert_eq!(me.claimed["display_name"], json!("Alice"));
        assert!(!me.attributes.contains_key("display_name"));
    }

    #[tokio::test]
    async fn no_caller_is_unauthenticated() {
        let outcome = Accounts::new().me(&Context::new()).await;
        assert!(matches!(outcome, Err(DomainError::Unauthenticated { .. })));
    }
}
