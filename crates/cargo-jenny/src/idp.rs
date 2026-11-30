//! Dev identity providers (ADR-034): one per project, in compose.yaml, pre-seeded with
//! clients and the users alice and bob, so a token can be fetched on the first `up`.
//!
//! `new --idp` renders them with the rest of the project. `add idp` adds the same text
//! to a project that exists: the compose services are appended under `services:`, the
//! configuration under the service's own section of config.yaml, the `token` recipe to
//! the justfile, all by editing text. A YAML round-trip would drop the comments, which
//! are the documentation, so a file that does not have the expected shape is an error
//! that says what to add by hand.

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

use crate::names::ProjectNames;
use crate::template::{Bindings, render};

macro_rules! project_template {
    ($name:literal) => {
        include_str!(concat!("../templates/project/", $name))
    };
}

/// An identity provider a project can run in development.
///
/// Janssen, which ADR-034 names too, is not here: its image installs itself from the
/// internet on its first start, which is neither headless nor reliable enough for a
/// dev environment's one-shot setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Idp {
    Keycloak,
    Zitadel,
    Dex,
}

impl Idp {
    pub const ALL: [Idp; 3] = [Idp::Keycloak, Idp::Zitadel, Idp::Dex];

    pub fn name(self) -> &'static str {
        match self {
            Idp::Keycloak => "keycloak",
            Idp::Zitadel => "zitadel",
            Idp::Dex => "dex",
        }
    }

    /// The compose services it adds, the first one being the provider itself.
    pub fn services(self) -> &'static [&'static str] {
        match self {
            Idp::Keycloak => &["keycloak"],
            Idp::Zitadel => &["zitadel", "zitadel-db", "zitadel-init", "zitadel-setup"],
            Idp::Dex => &["dex"],
        }
    }

    /// The service that brings up everything else it needs, for the dev container.
    pub fn entry_service(self) -> &'static str {
        match self {
            Idp::Zitadel => "zitadel-setup",
            other => other.name(),
        }
    }

    /// What tokens name as `iss`: the provider as a browser on the host reaches it.
    pub fn issuer(self, project: &ProjectNames) -> String {
        match self {
            Idp::Keycloak => format!("http://localhost:8180/realms/{}", project.kebab),
            Idp::Zitadel => "http://localhost:8280".to_string(),
            Idp::Dex => "http://localhost:5556/dex".to_string(),
        }
    }

    /// Where the key set is, from inside compose (`in_compose`) or from the host.
    pub fn jwks_url(self, project: &ProjectNames, in_compose: bool) -> String {
        let base = match (self, in_compose) {
            (Idp::Keycloak, true) => "http://keycloak:8080",
            (Idp::Keycloak, false) => "http://localhost:8180",
            (Idp::Zitadel, true) => "http://zitadel:8080",
            (Idp::Zitadel, false) => "http://localhost:8280",
            (Idp::Dex, true) => "http://dex:5556",
            (Idp::Dex, false) => "http://localhost:5556",
        };
        match self {
            Idp::Keycloak => format!(
                "{base}/realms/{}/protocol/openid-connect/certs",
                project.kebab
            ),
            Idp::Zitadel => format!("{base}/oauth/v2/keys"),
            Idp::Dex => format!("{base}/dex/keys"),
        }
    }

    /// The variable that points a service on the host at the host's key set.
    pub fn jwks_env(project: &ProjectNames) -> String {
        format!(
            "JENNY__APPLICATIONS__{}__AUTHENTICATION__JWKS_URL",
            project.kebab.to_uppercase()
        )
    }

    /// The files compose.yaml mounts: (path in the project, template).
    fn seed_files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Idp::Keycloak => &[(
                "deploy/dev/keycloak/realm.json",
                project_template!("idp_keycloak_realm.json.tmpl"),
            )],
            Idp::Zitadel => &[
                (
                    "deploy/dev/zitadel/init.sh",
                    project_template!("idp_zitadel_init.sh.tmpl"),
                ),
                (
                    "deploy/dev/zitadel/setup.sh",
                    project_template!("idp_zitadel_setup.sh.tmpl"),
                ),
                (
                    "deploy/dev/zitadel/token.sh",
                    project_template!("idp_zitadel_token.sh.tmpl"),
                ),
            ],
            Idp::Dex => &[(
                "deploy/dev/dex/config.yaml",
                project_template!("idp_dex_config.yaml.tmpl"),
            )],
        }
    }

    fn compose_template(self) -> &'static str {
        match self {
            Idp::Keycloak => project_template!("idp_compose_keycloak.yaml.tmpl"),
            Idp::Zitadel => project_template!("idp_compose_zitadel.yaml.tmpl"),
            Idp::Dex => project_template!("idp_compose_dex.yaml.tmpl"),
        }
    }
}

/// Every binding the project templates read about the identity provider, `None` included:
/// a template names `{{idp_no_proxy}}` and `{{host_run}}` whether or not there is one.
pub fn bind(bindings: Bindings, project: &ProjectNames, idp: Option<Idp>) -> Result<Bindings> {
    let mut bindings = bindings.flag("idp", idp.is_some());
    for each in Idp::ALL {
        bindings = bindings.flag(&format!("idp_{}", each.name()), idp == Some(each));
    }
    let Some(idp) = idp else {
        return Ok(bindings.set("idp_no_proxy", "").set("host_run", ""));
    };
    // The seeds name clients after the project, beside `other-service`; Keycloak keeps
    // its own administration in the realm `master`.
    if project.kebab == "other-service" || (idp == Idp::Keycloak && project.kebab == "master") {
        bail!(
            "a project named `{}` collides with what the dev identity provider seeds; \
             choose another name",
            project.kebab
        );
    }
    let bindings = bindings
        .set("idp_name", idp.name())
        .set("idp_entry", idp.entry_service())
        .set("idp_issuer", idp.issuer(project))
        .set("idp_jwks_url", idp.jwks_url(project, true))
        .set("idp_host_jwks_url", idp.jwks_url(project, false))
        .set("idp_env", Idp::jwks_env(project))
        .set("idp_no_proxy", format!(",{}", idp.name()))
        .set("host_run", format!("{} ", host_run(project, idp)));
    let compose = render(idp.compose_template(), &bindings)?;
    let config = render(project_template!("idp_config.yaml.tmpl"), &bindings)?;
    let just = render(project_template!("idp_justfile.tmpl"), &bindings)?;
    Ok(bindings
        .set("idp_compose", compose.trim_end())
        .set("idp_config", config.trim_end())
        .set("idp_just", just.trim_end()))
}

/// The prefix of a host run's command: the key set from localhost. `env`, because a
/// project name with a dash is no shell variable name.
fn host_run(project: &ProjectNames, idp: Idp) -> String {
    format!(
        "env '{}={}'",
        Idp::jwks_env(project),
        idp.jwks_url(project, false)
    )
}

/// The provider's seed files, rendered: (path in the project, contents).
///
/// They are templates for the project's name only. One that needs a literal `{{` (a Go
/// template in a provider's config) would have to be added verbatim instead: the
/// renderer refuses an unknown variable.
pub fn seed_files(idp: Idp, bindings: &Bindings) -> Result<Vec<(&'static str, String)>> {
    idp.seed_files()
        .iter()
        .map(|(path, source)| Ok((*path, render(source, bindings)?)))
        .collect()
}

/// The identity provider a compose.yaml already runs, by the names of its services.
pub fn existing(compose: &str) -> Option<Idp> {
    let services = top_level_block(compose, "services")?;
    let names: Vec<&str> = compose.lines().collect::<Vec<_>>()[services.0..services.1]
        .iter()
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|rest| !rest.starts_with([' ', '#']))
        // `dex:`, `dex: {}`, `dex:  # …`
        .filter_map(|rest| rest.split_once(':').map(|(name, _)| name.trim()))
        .collect();
    Idp::ALL
        .into_iter()
        .find(|idp| idp.services().iter().any(|service| names.contains(service)))
}

/// The lines of a top-level YAML key's block: `(index of the first line after the key,
/// index of the next top-level key's leading comments)`. `None` without the key, or
/// with a value on its own line (`services: {}`).
fn top_level_block(text: &str, key: &str) -> Option<(usize, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let header = format!("{key}:");
    let start = lines.iter().position(|line| {
        line.strip_prefix(&header)
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    })? + 1;
    let next_key = lines[start..]
        .iter()
        .position(|line| !line.is_empty() && !line.starts_with([' ', '#']))
        .map_or(lines.len(), |offset| start + offset);
    // Blank lines and column-0 comments just above the next key belong to it.
    let mut end = next_key;
    while end > start && (lines[end - 1].trim().is_empty() || lines[end - 1].starts_with('#')) {
        end -= 1;
    }
    Some((start, end))
}

/// `compose` with `fragment` (services indented by two spaces) appended to its
/// `services:` block, after a blank line.
pub fn insert_compose_services(compose: &str, fragment: &str) -> Result<String> {
    let (_, end) = top_level_block(compose, "services").context(
        "compose.yaml has no top-level `services:` block to add the identity provider to",
    )?;
    let mut lines: Vec<&str> = compose.lines().collect();
    let mut insert = vec![""];
    insert.extend(fragment.lines());
    lines.splice(end..end, insert);
    Ok(format!("{}\n", lines.join("\n")))
}

/// `config` with `block` (indented by four spaces) appended to `applications.<project>`.
/// `Ok(None)` when that section already has an `authentication:`.
pub fn insert_config_block(
    config: &str,
    project: &ProjectNames,
    block: &str,
) -> Result<Option<String>> {
    let missing = || {
        format!(
            "config.yaml has no `applications:` with a `  {}:` under it",
            project.kebab
        )
    };
    let (start, end) = top_level_block(config, "applications").with_context(missing)?;
    let lines: Vec<&str> = config.lines().collect();
    let own = format!("  {}:", project.kebab);
    let section = lines[start..end]
        .iter()
        .position(|line| line.trim_end() == own)
        .with_context(missing)?
        + start
        + 1;
    // The section runs while lines are indented deeper than its key (or blank).
    let mut section_end = lines[section..end]
        .iter()
        .position(|line| !line.trim().is_empty() && !line.starts_with("    "))
        .map_or(end, |offset| section + offset);
    if lines[section..section_end]
        .iter()
        .any(|line| line.trim_end() == "    authentication:")
    {
        return Ok(None);
    }
    while section_end > section && lines[section_end - 1].trim().is_empty() {
        section_end -= 1;
    }
    let mut lines = lines;
    lines.splice(section_end..section_end, block.lines());
    Ok(Some(format!("{}\n", lines.join("\n"))))
}

/// `compose` with the provider's host added to the `NO_PROXY` and `no_proxy` lists of
/// the `app` service, and no other's. `None` when it has no such line, or the lists
/// already have the host.
pub fn add_no_proxy(compose: &str, idp: Idp) -> Option<String> {
    let mut changed = false;
    let mut in_app = false;
    let lines: Vec<String> = compose
        .lines()
        .map(|line| {
            // A service's name is indented by two spaces; its lines by more.
            if let Some(rest) = line.strip_prefix("  ")
                && !rest.is_empty()
                && !rest.starts_with([' ', '#'])
            {
                in_app = rest.trim_end() == "app:";
            } else if !line.is_empty() && !line.starts_with([' ', '#']) {
                in_app = false;
            }
            let trimmed = line.trim_start();
            let is_list = trimmed.starts_with("NO_PROXY: ") || trimmed.starts_with("no_proxy: ");
            if in_app && is_list && !line.split([',', ' ']).any(|host| host == idp.name()) {
                changed = true;
                format!("{line},{}", idp.name())
            } else {
                line.to_string()
            }
        })
        .collect();
    changed.then(|| format!("{}\n", lines.join("\n")))
}

/// Whether a justfile has a recipe of that name.
pub fn has_recipe(justfile: &str, name: &str) -> bool {
    justfile.lines().any(|line| {
        line.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with([':', ' ']))
    })
}

/// The `[dependencies]` line naming jenny, when its features lack `security`.
pub fn jenny_line_without_security(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .find(|line| line.starts_with("jenny ="))
        .filter(|line| !line.contains("\"security\""))
}

/// What `add idp` prints for `src/lib.rs`, as `add resource` prints its wiring.
pub fn wiring(project: &ProjectNames) -> String {
    let kebab = &project.kebab;
    format!(
        "    use jenny::rest::security::Authentication;\n\
         \x20   use jenny::security::AuthenticationConfig;\n\
         \x20   use jenny::security::authentication::jwt::OidcConfig;\n\
         \n\
         \x20   // In `build`, before the REST adapter:\n\
         \x20   let oidc: OidcConfig = server.context().app_section(\"{kebab}.authentication\")?;\n\
         \x20   // With `security.identity.attributes`, only the declared attributes reach a principal.\n\
         \x20   // Profile sources and user_editable attributes need `server.with_profiles(…)` first.\n\
         \x20   let authenticator = server.identity_authenticator(\n\
         \x20       Arc::new(AuthenticationConfig::default().with_jwt_enabled(oidc.auth_context_config()?)),\n\
         \x20   );\n\
         \n\
         \x20   // After the last `.mount(…)`: every route mounted so far takes a token.\n\
         \x20   let rest = rest.layer(Authentication::required(authenticator));"
    )
}

/// Refuse a second provider, naming the one there is.
pub fn ensure_compatible(existing: Option<Idp>, wanted: Idp) -> Result<()> {
    match existing {
        Some(other) if other != wanted => bail!(
            "this project already has an identity provider, `{}` (compose.yaml); a \
             project runs one. Remove its services, deploy/dev/{} and the \
             `authentication:` section of config.yaml first to switch",
            other.name(),
            other.name()
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> ProjectNames {
        ProjectNames::parse("my-notes").unwrap()
    }

    #[test]
    fn issuers_and_key_sets_differ_between_the_host_and_compose() {
        let p = project();
        assert_eq!(
            Idp::Keycloak.issuer(&p),
            "http://localhost:8180/realms/my-notes"
        );
        assert_eq!(
            Idp::Keycloak.jwks_url(&p, true),
            "http://keycloak:8080/realms/my-notes/protocol/openid-connect/certs"
        );
        assert_eq!(
            Idp::Dex.jwks_url(&p, false),
            "http://localhost:5556/dex/keys"
        );
        assert_eq!(
            Idp::Zitadel.jwks_url(&p, true),
            "http://zitadel:8080/oauth/v2/keys"
        );
        assert_eq!(
            Idp::jwks_env(&p),
            "JENNY__APPLICATIONS__MY-NOTES__AUTHENTICATION__JWKS_URL"
        );
    }

    #[test]
    fn an_existing_provider_is_found_by_its_service() {
        let compose =
            "services:\n  app:\n    image: x\n\n  dex:\n    image: y\n\nvolumes:\n  dex:\n";
        assert_eq!(existing(compose), Some(Idp::Dex));
        assert_eq!(existing("services:\n  app:\n    image: x\n"), None);
        assert_eq!(existing("services:\n  dex: {}\n"), Some(Idp::Dex));
        assert_eq!(
            existing("services:\n  keycloak:  # ours\n    image: x\n"),
            Some(Idp::Keycloak)
        );
        // A volume of the same name is not a service.
        assert_eq!(
            existing("services:\n  app: {}\nvolumes:\n  keycloak:\n"),
            None
        );
    }

    #[test]
    fn services_are_appended_before_the_next_top_level_key_and_its_comments() {
        let compose = "# The dev environment.\nservices:\n  app:\n    image: x\n\n# Named volumes.\nvolumes:\n  data:\n";
        let updated = insert_compose_services(compose, "  dex:\n    image: y").unwrap();
        assert_eq!(
            updated,
            "# The dev environment.\nservices:\n  app:\n    image: x\n\n  dex:\n    image: y\n\n# Named volumes.\nvolumes:\n  data:\n"
        );
        // At the end of the file too.
        let updated =
            insert_compose_services("services:\n  app:\n    image: x\n", "  dex: {}").unwrap();
        assert_eq!(updated, "services:\n  app:\n    image: x\n\n  dex: {}\n");
    }

    #[test]
    fn a_compose_file_of_another_shape_is_refused() {
        for compose in ["services: {}\n", "version: '3'\n", "x:\n  services:\n"] {
            let err = insert_compose_services(compose, "  dex: {}").unwrap_err();
            assert!(err.to_string().contains("services:"), "{err}");
        }
    }

    #[test]
    fn the_config_block_goes_at_the_end_of_the_service_section_once() {
        let config = "server:\n  address: x\n\napplications:\n  my-notes:\n    greeting: hi\n\n# objects:\n#   url: s3://x\n";
        let block = "    authentication:\n      issuer: [http://localhost:5556/dex]";
        let updated = insert_config_block(config, &project(), block)
            .unwrap()
            .unwrap();
        assert_eq!(
            updated,
            "server:\n  address: x\n\napplications:\n  my-notes:\n    greeting: hi\n    authentication:\n      issuer: [http://localhost:5556/dex]\n\n# objects:\n#   url: s3://x\n"
        );
        assert_eq!(
            insert_config_block(&updated, &project(), block).unwrap(),
            None,
            "idempotent"
        );
        let err = insert_config_block("applications:\n  other:\n    x: 1\n", &project(), block)
            .unwrap_err();
        assert!(err.to_string().contains("my-notes"), "{err}");
    }

    #[test]
    fn the_provider_joins_the_apps_no_proxy_lists_once() {
        let compose = "services:\n  app:\n    environment:\n      NO_PROXY: localhost,nats\n      \
                       no_proxy: localhost,nats\n\n  certs:\n    environment:\n      NO_PROXY: step-ca\n";
        let updated = add_no_proxy(compose, Idp::Keycloak).unwrap();
        assert_eq!(
            updated,
            "services:\n  app:\n    environment:\n      NO_PROXY: localhost,nats,keycloak\n      \
             no_proxy: localhost,nats,keycloak\n\n  certs:\n    environment:\n      NO_PROXY: step-ca\n",
            "the app's lists, and no other service's"
        );
        assert_eq!(add_no_proxy(&updated, Idp::Keycloak), None);
    }

    #[test]
    fn a_project_named_like_a_seeded_client_is_refused() {
        let named = |name: &str, idp: Idp| {
            bind(
                Bindings::new(),
                &ProjectNames::parse(name).unwrap(),
                Some(idp),
            )
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
        };
        assert!(named("other-service", Idp::Dex).contains("collides"));
        assert!(named("master", Idp::Keycloak).contains("collides"));
        // Dex has no realm `master`: whatever else fails here, it is not a collision.
        assert!(!named("master", Idp::Dex).contains("collides"));
    }

    #[test]
    fn a_second_provider_is_refused_by_name() {
        ensure_compatible(None, Idp::Dex).unwrap();
        ensure_compatible(Some(Idp::Dex), Idp::Dex).unwrap();
        let err = ensure_compatible(Some(Idp::Keycloak), Idp::Dex).unwrap_err();
        assert!(err.to_string().contains("`keycloak`"), "{err}");
    }

    #[test]
    fn recipes_and_the_security_feature_are_recognised() {
        assert!(has_recipe(
            "run:\n    x\ntoken $user=\"a\":\n    y\n",
            "token"
        ));
        assert!(!has_recipe("tokens:\n", "token"));
        assert_eq!(
            jenny_line_without_security(
                "[dependencies]\njenny = { version = \"0.9\", features = [\"server\"] }\n"
            ),
            Some("jenny = { version = \"0.9\", features = [\"server\"] }")
        );
        assert_eq!(
            jenny_line_without_security(
                "jenny = { version = \"0.9\", features = [\"server\", \"security\"] }\n"
            ),
            None
        );
    }
}
