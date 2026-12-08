//! Where a [`CedarAuthorizer`](super::CedarAuthorizer)'s policies come from, so that it
//! can load them again without a restart (ADR-025).
//!
//! A [`PolicySource`] returns Cedar text: policies and templates, an optional schema and
//! optional static entities, as [`PolicyDocuments`]. The authorizer parses and validates
//! them into a snapshot of its own and swaps it in whole, so a source only reads.
//! [`PolicyFiles`] reads them from files, which is what `security.policies` configures in
//! jenny-server. The trait lives here rather than in [`jenny_core::port`] because what it
//! carries is Cedar (ADR-001).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::PolicyError;
use crate::authentication::signed_key::deserialize_duration;

/// How often a reloading authorizer looks at its source, unless configured otherwise.
pub const DEFAULT_RELOAD_INTERVAL: Duration = Duration::from_secs(10);

/// One policy document: Cedar policies and templates, and where they came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyText {
    /// What policies without an `@id` are named after (`<origin>#<n>`), and what an
    /// error names: a file name for [`PolicyFiles`].
    pub origin: String,
    /// The Cedar text.
    pub text: String,
}

impl PolicyText {
    pub fn new(origin: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            text: text.into(),
        }
    }
}

/// What a [`PolicySource`] loaded: everything an authorizer evaluates with, as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyDocuments {
    /// The policy documents, in the order they are loaded. A policy or template `@id`
    /// must be unique across all of them.
    pub policies: Vec<PolicyText>,
    /// A Cedar schema, in Cedar's schema syntax or its JSON form. With one, policies and
    /// templates are validated in strict mode, and requests are checked against it.
    pub schema: Option<String>,
    /// Static entities, in Cedar's JSON entity format.
    pub entities: Option<String>,
}

impl PolicyDocuments {
    pub fn new(policies: impl IntoIterator<Item = PolicyText>) -> Self {
        Self {
            policies: policies.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }

    pub fn with_entities(mut self, entities: impl Into<String>) -> Self {
        self.entities = Some(entities.into());
        self
    }

    /// A short digest of the documents: what a reload logs, and how it tells a change
    /// from none.
    pub fn digest(&self) -> String {
        let mut hash = Sha256::new();
        let mut part = |tag: &str, text: Option<&str>| {
            hash.update(tag.as_bytes());
            match text {
                Some(text) => {
                    hash.update((text.len() as u64).to_be_bytes());
                    hash.update(text.as_bytes());
                }
                None => hash.update([0xff]),
            }
        };
        for policy in &self.policies {
            part("origin", Some(&policy.origin));
            part("policies", Some(&policy.text));
        }
        part("schema", self.schema.as_deref());
        part("entities", self.entities.as_deref());
        hash.finalize()[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// Where a [`CedarAuthorizer`](super::CedarAuthorizer) loads its policies, schema and
/// static entities from, at startup and again on every
/// [refresh](super::CedarAuthorizer::refresh).
///
/// `load` only reads. Parsing and validating are the authorizer's, which keeps the
/// policies it has when what was loaded does not parse or validate, so a source can
/// return whatever it finds.
#[async_trait]
pub trait PolicySource: fmt::Debug + Send + Sync + 'static {
    /// The documents as they are now.
    async fn load(&self) -> Result<PolicyDocuments, PolicyError>;
}

/// [`PolicyDocuments`] are a source of themselves, which never changes.
#[async_trait]
impl PolicySource for PolicyDocuments {
    async fn load(&self) -> Result<PolicyDocuments, PolicyError> {
        Ok(self.clone())
    }
}

/// Policies, a schema and static entities read from files.
///
/// Each policy path is a `.cedar` file, or a directory whose `*.cedar` files are read in
/// file-name order (not recursively). Policies without an `@id` are named after their
/// file (`notes.cedar#0`). A load fails when a file cannot be read, and when the paths
/// name no policy file at all: an empty set would deny everything, which is more likely
/// a mount that went wrong than the intent.
///
/// ```no_run
/// use jenny_security::{CedarAuthorizer, PolicyFiles};
///
/// # async fn wire() -> Result<(), jenny_security::PolicyError> {
/// let authorizer = CedarAuthorizer::from_source(
///     PolicyFiles::new(["policies/"])
///         .with_schema("policies/schema.cedarschema")
///         .with_entities("policies/entities.json"),
/// );
/// authorizer.refresh().await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyFiles {
    policies: Vec<PathBuf>,
    schema: Option<PathBuf>,
    entities: Option<PathBuf>,
}

impl PolicyFiles {
    /// Policies from these files and directories.
    pub fn new(paths: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        Self {
            policies: paths.into_iter().map(Into::into).collect(),
            schema: None,
            entities: None,
        }
    }

    /// A Cedar schema, in Cedar's schema syntax or its JSON form.
    pub fn with_schema(mut self, path: impl Into<PathBuf>) -> Self {
        self.schema = Some(path.into());
        self
    }

    /// Static entities, in Cedar's JSON entity format.
    pub fn with_entities(mut self, path: impl Into<PathBuf>) -> Self {
        self.entities = Some(path.into());
        self
    }

    /// Read every file now, blocking.
    pub fn read(&self) -> Result<PolicyDocuments, PolicyError> {
        let mut policies = Vec::new();
        for path in &self.policies {
            for file in policy_files(path)? {
                let origin = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.display().to_string());
                policies.push(PolicyText::new(origin, read(&file)?));
            }
        }
        if policies.is_empty() {
            return Err(PolicyError::Policies {
                origin: self
                    .policies
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                detail: "no policy files (`*.cedar`) found".to_string(),
            });
        }
        Ok(PolicyDocuments {
            policies,
            schema: self.schema.as_deref().map(read).transpose()?,
            entities: self.entities.as_deref().map(read).transpose()?,
        })
    }
}

#[async_trait]
impl PolicySource for PolicyFiles {
    async fn load(&self) -> Result<PolicyDocuments, PolicyError> {
        let files = self.clone();
        tokio::task::spawn_blocking(move || files.read())
            .await
            .map_err(|e| PolicyError::Policies {
                origin: "policy files".to_string(),
                detail: format!("the read did not finish: {e}"),
            })?
    }
}

/// `path` itself, or the `*.cedar` files in it, in file-name order.
fn policy_files(path: &Path) -> Result<Vec<PathBuf>, PolicyError> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)
        .map_err(|source| io_error(path, source))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|file| file.is_file() && file.extension().is_some_and(|ext| ext == "cedar"))
        .collect();
    files.sort();
    Ok(files)
}

pub(super) fn read(path: &Path) -> Result<String, PolicyError> {
    std::fs::read_to_string(path).map_err(|source| io_error(path, source))
}

fn io_error(path: &Path, source: std::io::Error) -> PolicyError {
    PolicyError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Policy files as configuration: jenny-server's `security.policies`.
///
/// ```yaml
/// security:
///   policies:
///     files: [policies/]                     # .cedar files, or directories of them
///     schema: policies/schema.cedarschema    # optional: strict validation
///     entities: policies/entities.json       # optional: a role hierarchy, …
///     namespace: Shop                        # optional: `Shop::User`, `Shop::Role`, …
///     reload: { enabled: true, interval: 10s }
/// ```
///
/// Reloading is on by default, and polls: files mounted from a Kubernetes ConfigMap
/// change by a symlink swap, which file watchers often miss.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PoliciesConfig {
    /// Policy files, or directories of `*.cedar` files.
    pub files: Vec<PathBuf>,
    /// A Cedar schema.
    #[serde(default)]
    pub schema: Option<PathBuf>,
    /// Static entities, in Cedar's JSON entity format.
    #[serde(default)]
    pub entities: Option<PathBuf>,
    /// The Cedar namespace of jenny's entity types: `Shop` makes `User` `Shop::User`.
    /// See [`CedarAuthorizer::in_namespace`](super::CedarAuthorizer::in_namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub reload: ReloadConfig,
}

impl PoliciesConfig {
    /// An authorizer [built from](super::CedarAuthorizer::from_source) these files, in
    /// the namespace, not loaded yet. Fails when the namespace is not a Cedar name.
    pub fn authorizer(&self) -> Result<super::CedarAuthorizer, PolicyError> {
        let authorizer = super::CedarAuthorizer::from_source(self.source());
        let Some(namespace) = &self.namespace else {
            return Ok(authorizer);
        };
        cedar_policy::EntityTypeName::from_str(&format!("{namespace}::User")).map_err(|e| {
            PolicyError::Policies {
                origin: "security.policies.namespace".to_string(),
                detail: format!("`{namespace}` is not a Cedar namespace: {e}"),
            }
        })?;
        Ok(authorizer.in_namespace(namespace))
    }

    /// The files this configures.
    pub fn source(&self) -> PolicyFiles {
        let mut files = PolicyFiles::new(self.files.iter().cloned());
        if let Some(schema) = &self.schema {
            files = files.with_schema(schema);
        }
        if let Some(entities) = &self.entities {
            files = files.with_entities(entities);
        }
        files
    }
}

/// `security.policies.reload`: whether, and how often, the files are looked at again.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReloadConfig {
    /// Default: `true`.
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Seconds, or `30s`, `5m`… Default: 10 s.
    #[serde(default, deserialize_with = "deserialize_duration")]
    pub interval: Option<Duration>,
}

fn enabled() -> bool {
    true
}

impl Default for ReloadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: None,
        }
    }
}

impl ReloadConfig {
    /// The interval, with the default filled in. `None` when reloading is off, or the
    /// interval is zero.
    pub fn interval(&self) -> Option<Duration> {
        let interval = self.interval.unwrap_or(DEFAULT_RELOAD_INTERVAL);
        (self.enabled && !interval.is_zero()).then_some(interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_changes_with_any_document_and_only_then() {
        let base = PolicyDocuments::new([PolicyText::new(
            "a.cedar",
            "permit (principal, action, resource);",
        )]);
        assert_eq!(base.digest(), base.clone().digest());
        assert_eq!(base.digest().len(), 12);
        let variants = [
            PolicyDocuments::new([PolicyText::new(
                "b.cedar",
                "permit (principal, action, resource);",
            )]),
            base.clone().with_schema(""),
            base.clone().with_entities("[]"),
            PolicyDocuments::new([
                PolicyText::new("a.cedar", "permit (principal, action, resource);"),
                PolicyText::new("b.cedar", ""),
            ]),
        ];
        for variant in variants {
            assert_ne!(base.digest(), variant.digest(), "{variant:?}");
        }
    }

    #[test]
    fn files_read_directories_in_order_and_refuse_an_empty_set() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.cedar"), "b").unwrap();
        std::fs::write(dir.path().join("a.cedar"), "a").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a policy").unwrap();
        std::fs::write(dir.path().join("entities.json"), "[]").unwrap();
        let extra = dir.path().join("extra.policy");
        std::fs::write(&extra, "c").unwrap();

        let read = PolicyFiles::new([dir.path().to_path_buf(), extra])
            .with_entities(dir.path().join("entities.json"))
            .read()
            .unwrap();
        let origins: Vec<_> = read.policies.iter().map(|p| p.origin.as_str()).collect();
        assert_eq!(origins, ["a.cedar", "b.cedar", "extra.policy"]);
        assert_eq!(read.entities.as_deref(), Some("[]"));
        assert_eq!(read.schema, None);

        let empty = tempfile::tempdir().unwrap();
        let err = PolicyFiles::new([empty.path()]).read().unwrap_err();
        assert!(err.to_string().contains("no policy files"), "{err}");
        let err = PolicyFiles::new([dir.path().join("missing.cedar")])
            .read()
            .unwrap_err();
        assert!(matches!(err, PolicyError::Io { .. }), "{err}");
    }

    #[test]
    fn reload_is_on_by_default_and_polls() {
        let config: PoliciesConfig = serde_json::from_value(serde_json::json!({
            "files": ["policies/"]
        }))
        .unwrap();
        assert_eq!(config.reload.interval(), Some(DEFAULT_RELOAD_INTERVAL));

        let config: PoliciesConfig = serde_json::from_value(serde_json::json!({
            "files": ["a.cedar"], "schema": "s", "entities": "e",
            "reload": { "interval": "2m" }
        }))
        .unwrap();
        assert_eq!(config.reload.interval(), Some(Duration::from_secs(120)));
        assert_eq!(
            config.source(),
            PolicyFiles::new(["a.cedar"])
                .with_schema("s")
                .with_entities("e")
        );

        assert_eq!(config.namespace, None);

        let off: ReloadConfig =
            serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap();
        assert_eq!(off.interval(), None);
        assert!(
            serde_json::from_value::<PoliciesConfig>(serde_json::json!({ "file": [] })).is_err()
        );
    }

    #[tokio::test]
    async fn the_namespace_qualifies_what_the_files_name_and_must_be_a_cedar_name() {
        use jenny_core::domain::Principal;
        use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p.cedar");
        std::fs::write(
            &file,
            r#"permit (principal in Shop::Role::"Staff", action == Shop::Action::"GET", resource);"#,
        )
        .unwrap();
        let config = |namespace: Option<&str>| PoliciesConfig {
            files: vec![file.clone()],
            namespace: namespace.map(Into::into),
            ..PoliciesConfig::default()
        };
        let staff = Principal::builder("u-1")
            .with_attribute("roles", ["Staff"])
            .build();
        let request = AccessRequest::new("GET", Resource::new("Note", 1));

        let namespaced = config(Some("Shop")).authorizer().unwrap();
        namespaced.refresh().await.unwrap();
        assert!(namespaced.authorize(&staff, &request).await.is_ok());

        let plain = config(None).authorizer().unwrap();
        plain.refresh().await.unwrap();
        assert!(plain.authorize(&staff, &request).await.is_err());

        for bad in ["1Shop", "Shop::", "a b"] {
            let err = config(Some(bad)).authorizer().unwrap_err();
            assert!(
                err.to_string().contains("security.policies.namespace"),
                "{bad}: {err}"
            );
        }
    }
}
