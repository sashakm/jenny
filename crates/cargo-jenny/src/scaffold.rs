//! Turning templates into files on disk.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::idp::{self, Idp};
use crate::names::{ProjectNames, ResourceNames};
use crate::template::{Bindings, render};

/// Which optional pieces a generated project wants.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Features(BTreeSet<String>);

impl Features {
    /// The features a generated service may ask for. Anything else is a typo, and
    /// scaffolding silently ignoring one would produce a project missing the very thing
    /// it was generated for.
    pub const KNOWN: &'static [&'static str] = &[
        "persistence",
        "graph",
        "messaging",
        "objects",
        "security",
        "openapi",
        "swagger-ui",
        "telemetry",
        "grpc",
    ];

    pub fn parse(raw: &[String]) -> Result<Self> {
        let mut features = BTreeSet::new();
        for entry in raw {
            for name in entry.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                if !Self::KNOWN.contains(&name) {
                    bail!(
                        "unknown feature `{name}`; choose from: {}",
                        Self::KNOWN.join(", ")
                    );
                }
                features.insert(name.to_string());
            }
        }
        // A graph lives in the Postgres that `persistence` configures and wires.
        if features.contains("graph") {
            features.insert("persistence".to_string());
        }
        Ok(Self(features))
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    /// Turn a feature on, as another choice implies it (`--idp` implies `security`).
    pub fn insert(&mut self, name: &str) {
        self.0.insert(name.to_string());
    }

    /// The features to put in the generated `Cargo.toml`.
    ///
    /// `server` is always there — a jenny service without the runtime is not a service —
    /// and `telemetry` maps onto the OTLP backend rather than being a feature of its own.
    pub fn cargo_list(&self) -> String {
        let mut names = vec!["\"server\"".to_string()];
        for feature in &self.0 {
            names.push(format!("\"{}\"", Self::cargo_name(feature)));
        }
        names.join(", ")
    }

    /// The jenny feature a feature of `cargo jenny new` turns on.
    pub fn cargo_name(feature: &str) -> &str {
        match feature {
            "telemetry" => "telemetry-otlp",
            other => other,
        }
    }
}

/// Where a generated file goes and what it should contain.
pub struct Plan {
    root: PathBuf,
    files: Vec<(PathBuf, String)>,
    /// Lines to add to an existing `mod.rs`, keyed by file.
    module_lines: Vec<(PathBuf, String)>,
}

impl Plan {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            files: Vec::new(),
            module_lines: Vec::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn add(&mut self, relative: impl Into<PathBuf>, contents: String) {
        self.files.push((relative.into(), contents));
    }

    /// Record a `pub mod …;` to insert into an existing module file.
    pub fn declare_module(&mut self, relative: impl Into<PathBuf>, module: &str) {
        self.module_lines
            .push((relative.into(), format!("pub mod {module};")));
    }

    pub fn paths(&self) -> Vec<&Path> {
        self.files.iter().map(|(path, _)| path.as_path()).collect()
    }

    /// What a planned file will contain.
    #[cfg(test)]
    fn contents(&self, relative: impl AsRef<Path>) -> Option<&str> {
        self.files
            .iter()
            .find(|(path, _)| path == relative.as_ref())
            .map(|(_, contents)| contents.as_str())
    }

    /// Fail if any file already exists, before writing anything.
    ///
    /// Checked up front so a name collision cannot leave a half-generated tree behind.
    pub fn ensure_clear(&self) -> Result<()> {
        for (relative, _) in &self.files {
            let path = self.root.join(relative);
            if path.exists() {
                bail!(
                    "{} already exists; refusing to overwrite it",
                    path.display()
                );
            }
        }
        Ok(())
    }

    pub fn write(&self) -> Result<()> {
        self.ensure_clear()?;

        for (relative, contents) in &self.files {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(&path, contents)
                .with_context(|| format!("writing {}", path.display()))?;
        }

        for (relative, line) in &self.module_lines {
            append_module_line(&self.root.join(relative), line)?;
        }
        Ok(())
    }
}

/// Add `pub mod x;` to a module file, keeping the declarations sorted and unique.
fn append_module_line(path: &Path, line: &str) -> Result<()> {
    let existing = std::fs::read_to_string(path)
        .with_context(|| format!("reading {} to add `{line}`", path.display()))?;

    if existing.lines().any(|l| l.trim() == line) {
        return Ok(());
    }

    // Module declarations sit in one contiguous block; keep them together and sorted so
    // repeated generation produces a diff of exactly one line.
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let first = lines
        .iter()
        .position(|l| l.trim_start().starts_with("pub mod "));
    match first {
        Some(start) => {
            let end = lines[start..]
                .iter()
                .position(|l| !l.trim_start().starts_with("pub mod "))
                .map(|offset| start + offset)
                .unwrap_or(lines.len());
            lines.insert(end, line.to_string());
            let last = end.min(lines.len() - 1);
            lines[start..=last].sort();
        }
        None => {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(line.to_string());
        }
    }

    std::fs::write(path, format!("{}\n", lines.join("\n")))
        .with_context(|| format!("writing {}", path.display()))
}

/// Bindings shared by every template.
fn base_bindings(project: &ProjectNames, features: &Features) -> Bindings {
    Bindings::new()
        .set("project_kebab", project.kebab.clone())
        .set("project_snake", project.snake.clone())
        .flag("persistence", features.has("persistence"))
        .flag("graph", features.has("graph"))
        .flag("messaging", features.has("messaging"))
        .flag("objects", features.has("objects"))
        .flag("security", features.has("security"))
        .flag(
            "openapi",
            features.has("openapi") || features.has("swagger-ui"),
        )
        .flag("telemetry", features.has("telemetry"))
        .flag("grpc", features.has("grpc"))
        // `build` borrows the server mutably to start the bus, or to build the pool or
        // the object store.
        .flag(
            "mutable_server",
            features.has("messaging") || features.has("persistence") || features.has("objects"),
        )
}

fn with_resource(bindings: Bindings, resource: &ResourceNames) -> Bindings {
    bindings
        .set("resource_snake", resource.snake.clone())
        .set("resource_pascal", resource.pascal.clone())
        .set("resource_plural", resource.plural.clone())
        .set("resource_screaming", resource.screaming.clone())
        // `a`/`an` and `A`/`An` before the singular in doc comments.
        .set("resource_a", resource.article().to_string())
        .set("resource_a_capital", {
            let article = resource.article();
            article[..1].to_uppercase() + &article[1..]
        })
}

macro_rules! project_template {
    ($name:literal) => {
        include_str!(concat!("../templates/project/", $name))
    };
}

/// How a file in a file list becomes a planned file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Through the renderer, with the project's bindings.
    Render,
    /// As it is. For files whose own `{{…}}` belong to another tool, such as Helm's
    /// templates, which the renderer would refuse as unknown variables (ADR-027).
    Verbatim,
}

/// The Helm chart under `deploy/helm/<name>/` (ADR-027), relative to it.
const CHART_FILES: &[(&str, &str, Mode)] = &[
    (
        "Chart.yaml",
        project_template!("deploy/helm/Chart.yaml.tmpl"),
        Mode::Render,
    ),
    (
        "values.yaml",
        project_template!("deploy/helm/values.yaml.tmpl"),
        Mode::Render,
    ),
    (
        ".helmignore",
        project_template!("deploy/helm/helmignore"),
        Mode::Verbatim,
    ),
    (
        "templates/_helpers.tpl",
        project_template!("deploy/helm/templates/_helpers.tpl"),
        Mode::Verbatim,
    ),
    (
        "templates/NOTES.txt",
        project_template!("deploy/helm/templates/NOTES.txt"),
        Mode::Verbatim,
    ),
    (
        "templates/certificate.yaml",
        project_template!("deploy/helm/templates/certificate.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/configmap.yaml",
        project_template!("deploy/helm/templates/configmap.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/deployment.yaml",
        project_template!("deploy/helm/templates/deployment.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/horizontalpodautoscaler.yaml",
        project_template!("deploy/helm/templates/horizontalpodautoscaler.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/networkpolicy.yaml",
        project_template!("deploy/helm/templates/networkpolicy.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/poddisruptionbudget.yaml",
        project_template!("deploy/helm/templates/poddisruptionbudget.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/route.yaml",
        project_template!("deploy/helm/templates/route.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/service.yaml",
        project_template!("deploy/helm/templates/service.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/serviceaccount.yaml",
        project_template!("deploy/helm/templates/serviceaccount.yaml"),
        Mode::Verbatim,
    ),
    (
        "templates/servicemonitor.yaml",
        project_template!("deploy/helm/templates/servicemonitor.yaml"),
        Mode::Verbatim,
    ),
];

/// What a file in a file list contains once planned.
fn materialize(source: &str, mode: Mode, bindings: &Bindings) -> Result<String> {
    match mode {
        Mode::Render => render(source, bindings),
        Mode::Verbatim => Ok(source.to_string()),
    }
}

/// The header of the chart's copy of config.yaml.
const CHART_CONFIG_HEADER: &str = "\
# The chart's copy of the project's config.yaml, made by `cargo jenny new`: its
# ConfigMap starts from this file, then merges the values over it. It does not follow
# later edits of config.yaml; copy them here when the cluster should see them too.
#
";

/// Added to that header when the project has a dev identity provider.
const CHART_CONFIG_IDP_NOTE: &str = "\\
# The `authentication` block under `applications` names the dev identity provider, on
# localhost and in compose: give the cluster's `issuer` and `jwks_url` in the values,
# under `config.applications.<name>.authentication`.
#
";

macro_rules! resource_template {
    ($name:literal) => {
        include_str!(concat!("../templates/resource/", $name))
    };
}

/// Plan a whole new project.
///
/// `jenny_checkout` is the jenny checkout a `--jenny-path` project depends on, which the
/// dev container must mount to build it. `dev_tls` asks for the dev PKI (ADR-034): the
/// service's own listeners serve HTTPS with its certificates, and NATS and Postgres, when
/// the features have them, take TLS only. `idp` is the dev
/// identity provider, whose tokens the API then requires; it needs `security`.
#[allow(clippy::too_many_arguments)] // one per `cargo jenny new` choice
pub fn plan_project(
    root: impl Into<PathBuf>,
    project: &ProjectNames,
    resource: &ResourceNames,
    features: &Features,
    jenny_dependency: &str,
    jenny_checkout: Option<&Path>,
    dev_tls: bool,
    idp: Option<Idp>,
) -> Result<Plan> {
    if idp.is_some() && !features.has("security") {
        bail!("a dev identity provider needs the `security` feature");
    }
    let mut plan = Plan::new(root);
    let mut bindings = with_resource(base_bindings(project, features), resource)
        .set("jenny_features", features.cargo_list())
        .set("jenny_dependency", jenny_dependency)
        // Whether compose.yaml's `app` has anything to depend on: a backend, or the dev
        // PKI's jobs.
        .flag(
            "dependencies",
            dev_tls
                || ["persistence", "messaging", "objects", "telemetry"]
                    .iter()
                    .any(|feature| features.has(feature)),
        )
        .flag("jenny_path", jenny_checkout.is_some())
        .flag("dev_tls", dev_tls);
    if let Some(checkout) = jenny_checkout {
        bindings = bindings.set("jenny_path", checkout.display().to_string());
    }
    let bindings = idp::bind(bindings, project, idp)?;

    for (path, source) in [
        ("Cargo.toml", project_template!("Cargo.toml.tmpl")),
        (".gitignore", project_template!("gitignore.tmpl")),
        ("config.yaml", project_template!("config.yaml.tmpl")),
        ("justfile", project_template!("justfile.tmpl")),
        ("Containerfile", project_template!("Containerfile.tmpl")),
        (".dockerignore", project_template!("dockerignore.tmpl")),
        ("renovate.json", project_template!("renovate.json.tmpl")),
        ("compose.yaml", project_template!("compose.yaml.tmpl")),
        (
            ".devcontainer/devcontainer.json",
            project_template!("devcontainer.json.tmpl"),
        ),
        ("README.md", project_template!("README.md.tmpl")),
        ("src/lib.rs", project_template!("lib.rs.tmpl")),
        ("src/main.rs", project_template!("main.rs.tmpl")),
        ("src/domain/mod.rs", project_template!("domain_mod.rs.tmpl")),
        (
            "src/application/mod.rs",
            project_template!("application_mod.rs.tmpl"),
        ),
        (
            "src/adapter/mod.rs",
            project_template!("adapter_mod.rs.tmpl"),
        ),
        (
            "src/adapter/inbound/mod.rs",
            project_template!("adapter_inbound_mod.rs.tmpl"),
        ),
        (
            "src/adapter/outbound/mod.rs",
            project_template!("adapter_outbound_mod.rs.tmpl"),
        ),
        (
            "src/adapter/outbound/events.rs",
            project_template!("events.rs.tmpl"),
        ),
    ] {
        plan.add(path, render(source, &bindings)?);
    }

    // gRPC's package module, and the contract it commits (ADR-021).
    if features.has("grpc") {
        plan.add(
            "src/adapter/inbound/grpc/mod.rs",
            render(project_template!("grpc_mod.rs.tmpl"), &bindings)?,
        );
        let package = format!("{}.v1", project.snake);
        plan.add(
            format!("proto/{package}.proto"),
            crate::proto::starter(&package, resource),
        );
    }

    // The dev PKI's committed pieces, mounted read-only by compose.yaml.
    if dev_tls {
        plan.add(
            "deploy/dev/certs.sh",
            render(project_template!("dev_certs.sh.tmpl"), &bindings)?,
        );
        if features.has("messaging") {
            plan.add(
                "deploy/dev/nats.conf",
                render(project_template!("dev_nats.conf.tmpl"), &bindings)?,
            );
        }
        if features.has("persistence") {
            plan.add(
                "deploy/dev/postgres-tls.sh",
                render(project_template!("dev_postgres_tls.sh.tmpl"), &bindings)?,
            );
        }
    }

    // The Helm chart, with its own copy of config.yaml: a chart reads no file outside
    // its directory.
    let chart = PathBuf::from("deploy/helm").join(&project.kebab);
    for (path, source, mode) in CHART_FILES {
        plan.add(chart.join(path), materialize(source, *mode, &bindings)?);
    }
    let idp_note = if idp.is_some() {
        CHART_CONFIG_IDP_NOTE
    } else {
        ""
    };
    plan.add(
        chart.join("files/config.yaml"),
        format!(
            "{CHART_CONFIG_HEADER}{idp_note}{}",
            render(project_template!("config.yaml.tmpl"), &bindings)?
        ),
    );

    // The identity provider's seed files, mounted read-only by compose.yaml.
    if let Some(idp) = idp {
        for (path, contents) in idp::seed_files(idp, &bindings)? {
            plan.add(path, contents);
        }
    }

    // The module files a resource declares itself into.
    for (path, doc) in [
        ("src/domain/model/mod.rs", "//! Entities and value objects."),
        (
            "src/domain/event/mod.rs",
            "//! Domain event definitions — no dispatch.",
        ),
        (
            "src/domain/port/mod.rs",
            "//! Outbound ports the domain owns.",
        ),
        (
            "src/adapter/inbound/rest/mod.rs",
            "//! HTTP in: DTOs, conversions, status codes.",
        ),
    ] {
        plan.add(path, format!("{doc}\n"));
    }

    add_resource_files(&mut plan, resource, features, /* declare = */ true)?;
    Ok(plan)
}

/// The instructions for coding agents, which only `new --agents` and `add agents` write:
/// `AGENTS.md`, with notes for the project's features, its identity provider and its
/// dev PKI's recipes only, and a `CLAUDE.md` that imports it.
pub const AGENTS_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// Add [`AGENTS_FILES`] to `plan`, for a project with these features, dev identity
/// provider and dev PKI.
pub fn plan_agents(
    plan: &mut Plan,
    project: &ProjectNames,
    features: &Features,
    dev_tls: bool,
    idp: Option<Idp>,
) -> Result<()> {
    let bindings = idp::bind(
        base_bindings(project, features).flag("dev_tls", dev_tls),
        project,
        idp,
    )?;
    for (path, source) in [
        (AGENTS_FILES[0], project_template!("AGENTS.md.tmpl")),
        (AGENTS_FILES[1], project_template!("CLAUDE.md.tmpl")),
    ] {
        plan.add(path, render(source, &bindings)?);
    }
    Ok(())
}

/// The bindings `add idp` renders an identity provider's files with: the same ones a
/// new project gets.
pub fn idp_bindings(project: &ProjectNames, idp: Idp) -> Result<Bindings> {
    let features = Features::parse(&["security".to_string()])?;
    idp::bind(base_bindings(project, &features), project, Some(idp))
}

/// Plan the files for one resource, across every ring.
pub fn plan_resource(
    root: impl Into<PathBuf>,
    project: &ProjectNames,
    resource: &ResourceNames,
    features: &Features,
) -> Result<Plan> {
    let mut plan = Plan::new(root);
    let _ = base_bindings(project, features);
    add_resource_files(&mut plan, resource, features, true)?;
    Ok(plan)
}

fn add_resource_files(
    plan: &mut Plan,
    resource: &ResourceNames,
    features: &Features,
    declare: bool,
) -> Result<()> {
    let project = ProjectNames::parse("placeholder")?;
    let bindings = with_resource(base_bindings(&project, features), resource);

    let snake = &resource.snake;
    let files = [
        (
            format!("src/domain/model/{snake}.rs"),
            resource_template!("model.rs.tmpl"),
        ),
        (
            format!("src/domain/event/{snake}.rs"),
            resource_template!("event.rs.tmpl"),
        ),
        (
            format!("src/domain/port/{snake}_store.rs"),
            resource_template!("port.rs.tmpl"),
        ),
        (
            format!("src/application/{snake}.rs"),
            resource_template!("application.rs.tmpl"),
        ),
        (
            format!("src/adapter/inbound/rest/{snake}.rs"),
            resource_template!("rest.rs.tmpl"),
        ),
    ];

    for (path, source) in files {
        plan.add(path, render(source, &bindings)?);
    }
    if features.has("grpc") {
        plan.add(
            format!("src/adapter/inbound/grpc/{snake}.rs"),
            render(resource_template!("grpc.rs.tmpl"), &bindings)?,
        );
        if declare {
            plan.declare_module("src/adapter/inbound/grpc/mod.rs", snake);
        }
    }

    if declare {
        plan.declare_module("src/domain/model/mod.rs", snake);
        plan.declare_module("src/domain/event/mod.rs", snake);
        plan.declare_module("src/domain/port/mod.rs", &format!("{snake}_store"));
        plan.declare_module("src/application/mod.rs", snake);
        plan.declare_module("src/adapter/inbound/rest/mod.rs", snake);
    }
    Ok(())
}

/// The integration test that ships with a new project.
pub fn plan_project_test(
    plan: &mut Plan,
    project: &ProjectNames,
    resource: &ResourceNames,
    features: &Features,
    idp: Option<Idp>,
) -> Result<()> {
    let bindings =
        with_resource(base_bindings(project, features), resource).flag("idp", idp.is_some());
    plan.add(
        "tests/api_test.rs",
        render(resource_template!("api_test.rs.tmpl"), &bindings)?,
    );
    if idp.is_some() {
        plan.add(
            "tests/auth_test.rs",
            render(resource_template!("auth_test.rs.tmpl"), &bindings)?,
        );
    }
    if features.has("grpc") {
        plan.add(
            "tests/contract_test.rs",
            render(project_template!("contract_test.rs.tmpl"), &bindings)?,
        );
        plan.add(
            "tests/grpc_test.rs",
            render(resource_template!("grpc_test.rs.tmpl"), &bindings)?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> ProjectNames {
        ProjectNames::parse("my-notes").unwrap()
    }

    fn resource() -> ResourceNames {
        ResourceNames::parse("note").unwrap()
    }

    #[test]
    fn known_features_parse_and_unknown_ones_are_refused() {
        let features = Features::parse(&["persistence,messaging".to_string()]).unwrap();
        assert!(features.has("persistence"));
        assert!(features.has("messaging"));
        assert!(!features.has("security"));

        let graph = Features::parse(&["graph".to_string()]).unwrap();
        assert!(graph.has("persistence"), "a graph needs the database");
        assert_eq!(graph.cargo_list(), "\"server\", \"graph\", \"persistence\"");

        let err = Features::parse(&["persistince".to_string()]).unwrap_err();
        assert!(err.to_string().contains("unknown feature"), "{err}");
        assert!(err.to_string().contains("persistence"), "{err}");
    }

    #[test]
    fn the_cargo_feature_list_always_includes_the_runtime() {
        let none = Features::default();
        assert_eq!(none.cargo_list(), "\"server\"");

        let some = Features::parse(&["persistence,telemetry".to_string()]).unwrap();
        assert_eq!(
            some.cargo_list(),
            "\"server\", \"persistence\", \"telemetry-otlp\"",
            "telemetry maps onto the OTLP backend"
        );
    }

    #[test]
    fn a_grpc_project_serves_its_resource_over_grpc_with_a_committed_contract() {
        let features = Features::parse(&["grpc".to_string()]).unwrap();
        assert_eq!(features.cargo_list(), "\"server\", \"grpc\"");
        let mut plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &features,
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        plan_project_test(&mut plan, &project(), &resource(), &features, None).unwrap();
        for path in [
            "src/adapter/inbound/grpc/mod.rs",
            "src/adapter/inbound/grpc/note.rs",
            "proto/my_notes.v1.proto",
            "tests/contract_test.rs",
            "tests/grpc_test.rs",
        ] {
            assert!(plan.contents(path).is_some(), "{path} is not planned");
        }
        let package = plan.contents("src/adapter/inbound/grpc/mod.rs").unwrap();
        assert!(package.contains("pub const PACKAGE: &str = \"my_notes.v1\";"));
        assert!(package.contains("pub mod note;"));
        let lib = plan.contents("src/lib.rs").unwrap();
        assert!(lib.contains("GrpcAdapter::new(\"my-notes\")"), "{lib}");
        assert!(
            lib.contains(".mount(\n            \"notes\","),
            "the REST resource's name: {lib}"
        );
        assert!(lib.contains("server.register_grpc(grpc)?"));
        let rest = plan.contents("src/adapter/inbound/rest/note.rs").unwrap();
        assert!(
            rest.contains("#[dto(tag = 1, not_empty"),
            "tags on the REST DTOs"
        );
        assert!(rest.contains("impl NoteList {"));
        let proto = plan.contents("proto/my_notes.v1.proto").unwrap();
        assert!(proto.contains("service Notes {"), "{proto}");
        let manifest = plan.contents("Cargo.toml").unwrap();
        assert!(manifest.contains("tonic = { version = \"0.14\""));
        let image = plan.contents("Containerfile").unwrap();
        assert!(image.contains("EXPOSE 50051"));
        let values = plan.contents("deploy/helm/my-notes/values.yaml").unwrap();
        assert!(values.contains("grpc:\n  "), "{values}");

        // Without it, none of that, and the REST DTOs keep their tags.
        let plain = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        assert!(plain.contents("src/adapter/inbound/grpc/mod.rs").is_none());
        assert!(!plain.contents("src/lib.rs").unwrap().contains("grpc"));
        assert!(!plain.contents("Containerfile").unwrap().contains("50051"));
        assert!(
            !plain
                .contents("deploy/helm/my-notes/values.yaml")
                .unwrap()
                .contains("\ngrpc:")
        );
    }

    #[test]
    fn a_planned_project_covers_every_ring() {
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();

        let paths: Vec<String> = plan
            .paths()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        for expected in [
            "Cargo.toml",
            "config.yaml",
            "justfile",
            "Containerfile",
            ".dockerignore",
            ".gitignore",
            "renovate.json",
            "compose.yaml",
            ".devcontainer/devcontainer.json",
            "README.md",
            "src/main.rs",
            "src/domain/model/note.rs",
            "src/domain/event/note.rs",
            "src/domain/port/note_store.rs",
            "src/application/note.rs",
            "src/adapter/inbound/rest/note.rs",
        ] {
            assert!(
                paths.iter().any(|p| p == expected),
                "expected {expected} in {paths:?}"
            );
        }
    }

    #[test]
    fn the_image_files_ship_without_a_dockerfile_or_a_baked_in_config() {
        for features in [Features::default(), all_features()] {
            let plan = plan_project(
                "/tmp/does-not-matter",
                &project(),
                &resource(),
                &features,
                "version = \"0.1\"",
                None,
                true,
                None,
            )
            .unwrap();
            assert!(
                !plan.paths().iter().any(|p| p.ends_with("Dockerfile")),
                "the image is built from a Containerfile (ADR-027)"
            );

            let containerfile = plan.contents("Containerfile").unwrap();
            assert!(!containerfile.contains("{{"), "{containerfile}");
            let stages: Vec<&str> = containerfile
                .lines()
                .filter(|line| line.starts_with("FROM "))
                .filter_map(|line| line.rsplit_once(" AS ").map(|(_, stage)| stage))
                .collect();
            assert_eq!(
                stages,
                ["toolchain", "chef", "planner", "build", "dev", "runtime"],
                "a plain build must produce `runtime`, so it comes last"
            );
            assert!(
                !containerfile.contains("COPY config.yaml"),
                "config.yaml is mounted, never baked in"
            );
            assert!(containerfile.contains("EXPOSE 8000 8081"));
            assert!(
                containerfile.contains("USER 65532:65532"),
                "distroless's nonroot"
            );
            assert!(
                containerfile.contains("ENV TMPDIR=/tmp"),
                "a read-only root"
            );
            assert!(containerfile.contains("/app/my-notes"));

            let ignored = plan.contents(".dockerignore").unwrap();
            for excluded in ["target/", ".dev/", ".git/"] {
                assert!(ignored.lines().any(|l| l == excluded), "{excluded}");
            }
            let renovate = plan.contents("renovate.json").unwrap();
            for preset in ["config:recommended", "customManagers:dockerfileVersions"] {
                assert!(renovate.contains(preset), "{renovate}");
            }
            assert!(
                plan.contents("justfile")
                    .unwrap()
                    .contains("build -f Containerfile")
            );
        }
    }

    #[test]
    fn compose_runs_the_app_under_a_profile_against_the_dependencies_by_name() {
        // `--no-dev-tls`: the plaintext dependencies; the dev PKI has a test of its own.
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &all_features(),
            "version = \"0.1\"",
            None,
            false,
            None,
        )
        .unwrap();
        let compose = plan.contents("compose.yaml").unwrap();
        assert!(!compose.contains("{{"), "{compose}");
        for expected in [
            "    profiles: [app]\n",
            "      target: dev\n",
            "    user: \"${UID:-1000}:${GID:-1000}\"\n",
            "      - .:/src\n",
            "      - cargo-target:/target\n",
            "      - cargo-registry:/cargo\n",
            "      - \"8000:8000\"\n",
            "      # - \"8081:8081\"\n",
            "@postgres:5432/my_notes\n",
            "JENNY__MESSAGING__NATS__URL: nats://nats:4222\n",
            "AWS_ENDPOINT: http://objects:9000\n",
            "JENNY__TELEMETRY__OTLP__ENDPOINT: http://otel-collector:4317\n",
            "condition: service_completed_successfully\n",
        ] {
            assert!(compose.contains(expected), "{expected:?} in\n{compose}");
        }
        let command: Vec<&str> = compose
            .lines()
            .skip_while(|line| *line != "    command:")
            .skip(1)
            .take_while(|line| line.starts_with("      - "))
            .map(|line| line.trim_start_matches("      - "))
            .collect();
        assert_eq!(
            command.join(" "),
            "watchexec --restart --stop-signal SIGTERM --watch src --watch Cargo.toml \
             --watch config.yaml -- cargo run -- --config-path config.yaml"
        );
        // Every dependency the app waits on for health can report it.
        for service in ["postgres", "nats", "objects"] {
            let block: String = compose
                .split("\n\n")
                .find(|block| block.lines().any(|line| line == format!("  {service}:")))
                .unwrap_or_else(|| panic!("no {service} in\n{compose}"))
                .to_string();
            assert!(block.contains("healthcheck:"), "{block}");
        }

        let devcontainer = plan.contents(".devcontainer/devcontainer.json").unwrap();
        for expected in [
            "\"dockerComposeFile\": [\"../compose.yaml\"]",
            "\"service\": \"app\"",
            "\"workspaceFolder\": \"/src\"",
            "\"remoteUser\": \"dev\"",
            "rust-lang.rust-analyzer",
        ] {
            assert!(devcontainer.contains(expected), "{expected}");
        }
        let services: String = devcontainer
            .lines()
            .skip_while(|line| !line.contains("\"runServices\""))
            .skip(1)
            .take_while(|line| !line.contains(']'))
            .map(str::trim)
            .collect();
        assert_eq!(
            services,
            "\"postgres\",\"nats\",\"objects\",\"objects-bucket\",\"otel-collector\",\"app\""
        );

        for absent in ["  step-ca:", "  certs:", "sslmode", "tls://", "TLS__"] {
            assert!(!compose.contains(absent), "{absent} in\n{compose}");
        }
        assert!(!plan.paths().iter().any(|p| p.starts_with("deploy/dev")));
        let justfile = plan.contents("justfile").unwrap();
        assert!(!justfile.contains("sslmode"), "{justfile}");
        assert!(
            justfile.contains("NATS__URL=nats://localhost:4222 "),
            "{justfile}"
        );
    }

    /// The `services:` entry named `service`, up to the next blank line.
    fn compose_service<'a>(compose: &'a str, service: &str) -> &'a str {
        compose
            .split("\n\n")
            .find(|block| block.lines().any(|line| line == format!("  {service}:")))
            .unwrap_or_else(|| panic!("no {service} in\n{compose}"))
    }

    #[test]
    fn the_dev_environment_talks_tls_to_nats_and_postgres_by_default() {
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &all_features(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        let compose = plan.contents("compose.yaml").unwrap();
        assert!(!compose.contains("{{"), "{compose}");

        let app = compose_service(compose, "app");
        for expected in [
            "@postgres:5432/my_notes?sslmode=verify-full&sslrootcert=.dev/certs/app/ca.crt\n",
            "JENNY__MESSAGING__NATS__URL: tls://nats:4222\n",
            "JENNY__MESSAGING__NATS__TLS__CA: .dev/certs/app/ca.crt\n",
            "JENNY__MESSAGING__NATS__TLS__CERT: .dev/certs/app/tls.crt\n",
            "JENNY__MESSAGING__NATS__TLS__KEY: .dev/certs/app/tls.key\n",
            "      certs:\n        condition: service_completed_successfully\n",
            "      certs-renew:\n        condition: service_started\n",
            // The listeners: HTTPS, and a management port that wants a client certificate.
            "      - \"8081:8081\"\n",
            "JENNY__SERVER__TLS__CERT: .dev/certs/server/tls.crt\n",
            "JENNY__SERVER__TLS__KEY: .dev/certs/server/tls.key\n",
            "JENNY__SERVER__MANAGEMENT__ADDRESS: \"[::]:8081\"\n",
            "JENNY__SERVER__MANAGEMENT__TLS__CERT: .dev/certs/server/tls.crt\n",
            "JENNY__SERVER__MANAGEMENT__TLS__CLIENT_CA: .dev/certs/server/ca.crt\n",
            "JENNY__SERVER__MANAGEMENT__TLS__CLIENT_AUTH: required\n",
        ] {
            assert!(app.contains(expected), "{expected:?} in\n{app}");
        }
        assert!(
            !app.contains("JENNY__SERVER__TLS__CLIENT_AUTH"),
            "the API listener asks for no client certificate: {app}"
        );

        let step_ca = compose_service(compose, "step-ca");
        for expected in [
            "    image: smallstep/step-ca:0.",
            "DOCKER_STEPCA_INIT_NAME: my-notes\n",
            "DOCKER_STEPCA_INIT_DNS_NAMES: step-ca,localhost\n",
            "DOCKER_STEPCA_INIT_PROVISIONER_NAME: dev\n",
            "DOCKER_STEPCA_INIT_PASSWORD_FILE: /pki/password\n",
            "\"maxTLSCertDuration\": \"720h\"",
            "      - step-ca-data:/home/step\n",
            "      - \"127.0.0.1:9443:9443\"\n",
            "    healthcheck:\n",
        ] {
            assert!(step_ca.contains(expected), "{expected:?} in\n{step_ca}");
        }
        assert!(compose.contains("\n  step-ca-data:\n"), "a named volume");

        let certs = compose_service(compose, "certs");
        assert!(certs.contains("condition: service_healthy"), "{certs}");
        assert!(certs.contains("./.dev/certs:/certs\n"), "{certs}");
        assert!(!certs.contains("profiles"), "runs on every `up`: {certs}");
        let renew = compose_service(compose, "certs-renew");
        for expected in [
            "    profiles: [app]\n",
            "step ca renew --daemon",
            "for name in app server; do",
            "      - ./.dev/certs:/certs",
        ] {
            assert!(renew.contains(expected), "{expected:?} in\n{renew}");
        }

        let nats = compose_service(compose, "nats");
        assert!(nats.contains("./deploy/dev/nats.conf:"), "{nats}");
        assert!(
            nats.contains("condition: service_completed_successfully"),
            "{nats}"
        );
        let postgres = compose_service(compose, "postgres");
        assert!(postgres.contains("/deploy/postgres-tls.sh"), "{postgres}");
        assert!(
            postgres.contains("shared_preload_libraries=age"),
            "the graph image keeps its preload: {postgres}"
        );

        let conf = plan.contents("deploy/dev/nats.conf").unwrap();
        for expected in [
            "verify_and_map: true",
            "user: \"my-notes\"",
            "\"my-notes.>\"",
        ] {
            assert!(conf.contains(expected), "{expected:?} in\n{conf}");
        }
        assert!(!conf.contains("no_auth_user"), "no anonymous access");
        let script = plan.contents("deploy/dev/certs.sh").unwrap();
        for expected in [
            "issue nats nats 720h nats localhost 127.0.0.1\n",
            "issue postgres postgres 720h postgres localhost 127.0.0.1\n",
            "keep app my-notes 1h my-notes\n",
            "keep server app 1h app localhost 127.0.0.1\n",
            "keep developer developer 720h developer\n",
        ] {
            assert!(script.contains(expected), "{expected:?} in\n{script}");
        }
        let postgres_tls = plan.contents("deploy/dev/postgres-tls.sh").unwrap();
        assert!(postgres_tls.contains("hostssl all"), "{postgres_tls}");
        assert!(
            !postgres_tls.contains("\nhost "),
            "no plaintext from other hosts"
        );

        let justfile = plan.contents("justfile").unwrap();
        assert!(justfile.contains("sslmode=verify-full&sslrootcert=.dev/certs/app/ca.crt"));
        assert!(
            justfile.contains(
                "ready:\n    curl --noproxy localhost --cacert .dev/certs/developer/ca.crt \
                 --cert .dev/certs/developer/tls.crt --key .dev/certs/developer/tls.key \
                 https://localhost:8081/j/health/ready\n"
            ),
            "{justfile}"
        );
        assert!(
            justfile.contains("run:\n    cargo run -- --config-path config.yaml\n"),
            "`just run` stays plain HTTP: {justfile}"
        );
        assert!(
            justfile.contains("NATS__URL=tls://localhost:4222 "),
            "{justfile}"
        );
        let config = plan.contents("config.yaml").unwrap();
        assert!(config.contains("tls://nats:4222"), "{config}");
        let readme = plan.contents("README.md").unwrap();
        for expected in [
            "step certificate install",
            "cert-manager",
            "plain HTTP",
            "https://localhost:8000",
            ".dev/certs/developer/",
        ] {
            assert!(readme.contains(expected), "{expected:?} in the README");
        }
    }

    #[test]
    fn the_dev_pki_serves_the_listeners_and_whatever_else_takes_tls() {
        for (features, nats, postgres) in [
            ("messaging", true, false),
            ("persistence", false, true),
            ("objects,security,telemetry", false, false),
            ("", false, false),
        ] {
            let features = if features.is_empty() {
                Features::default()
            } else {
                Features::parse(&[features.to_string()]).unwrap()
            };
            let plan = plan_project(
                "/tmp/does-not-matter",
                &project(),
                &resource(),
                &features,
                "version = \"0.1\"",
                None,
                true,
                None,
            )
            .unwrap();
            let compose = plan.contents("compose.yaml").unwrap();
            let paths = plan.paths();
            let has = |path: &str| paths.iter().any(|p| *p == Path::new(path));
            let label = features.cargo_list();
            // The service's own listeners always have something to serve TLS with.
            assert!(compose.contains("  step-ca:\n"), "{label}");
            assert!(
                compose_service(compose, "app")
                    .contains("      certs:\n        condition: service_completed_successfully\n"),
                "{label}"
            );
            assert!(has("deploy/dev/certs.sh"), "{label}");
            assert_eq!(has("deploy/dev/nats.conf"), nats, "{label}");
            assert_eq!(has("deploy/dev/postgres-tls.sh"), postgres, "{label}");
            let script = plan.contents("deploy/dev/certs.sh").unwrap();
            assert_eq!(script.contains("issue nats "), nats, "{label}");
            assert_eq!(script.contains("issue postgres "), postgres, "{label}");
            assert!(script.contains("keep server app 1h "), "{label}");
        }
    }

    #[test]
    fn a_project_without_dependencies_still_has_its_app() {
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "version = \"0.1\"",
            None,
            false,
            None,
        )
        .unwrap();
        let compose = plan.contents("compose.yaml").unwrap();
        assert!(compose.contains("  app:\n"), "{compose}");
        assert!(!compose.contains("depends_on"), "{compose}");
        assert!(!compose.contains("  postgres:"), "{compose}");
        assert!(!compose.contains("  step-ca:"), "--no-dev-tls: {compose}");
        let devcontainer = plan.contents(".devcontainer/devcontainer.json").unwrap();
        assert!(devcontainer.contains("\"runServices\": [\n    \"app\"\n  ]"));
    }

    #[test]
    fn a_jenny_path_checkout_is_mounted_read_only_at_its_own_path() {
        let checkout = Path::new("/work/jenny");
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "path = \"/work/jenny/crates/jenny\"",
            Some(checkout),
            true,
            None,
        )
        .unwrap();
        let compose = plan.contents("compose.yaml").unwrap();
        assert!(
            compose.contains(
                "      - type: bind\n        source: \"/work/jenny\"\n        \
                 target: \"/work/jenny\"\n        read_only: true\n"
            ),
            "{compose}"
        );

        let released = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        assert!(
            !released
                .contents("compose.yaml")
                .unwrap()
                .contains("read_only")
        );
    }

    #[test]
    fn the_justfile_runs_the_dev_profile_and_keeps_the_host_recipes() {
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &all_features(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        let justfile = plan.contents("justfile").unwrap();
        for recipe in [
            "run:",
            "run-postgres:",
            "run-objects:",
            "up:",
            "down:",
            "dev:",
            "dev-down:",
        ] {
            assert!(justfile.lines().any(|l| l == recipe), "{recipe}");
        }
        assert!(justfile.contains("docker compose --profile app up --build\n"));
        assert!(justfile.contains("docker compose --profile app down --volumes\n"));
        assert!(
            plan.contents(".gitignore")
                .unwrap()
                .lines()
                .any(|l| l == "/.dev/")
        );
    }

    fn with_idp(features: &str, idp: Idp) -> Plan {
        let mut features = Features::parse(&[features.to_string()]).unwrap();
        features.insert("security");
        let mut plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &features,
            "version = \"0.1\"",
            None,
            true,
            Some(idp),
        )
        .unwrap();
        plan_project_test(&mut plan, &project(), &resource(), &features, Some(idp)).unwrap();
        plan
    }

    #[test]
    fn a_dev_identity_provider_runs_in_compose_and_guards_the_api() {
        for (idp, seeds, issuer, jwks) in [
            (
                Idp::Keycloak,
                &["deploy/dev/keycloak/realm.json"][..],
                "http://localhost:8180/realms/my-notes",
                "http://keycloak:8080/realms/my-notes/protocol/openid-connect/certs",
            ),
            (
                Idp::Dex,
                &["deploy/dev/dex/config.yaml"][..],
                "http://localhost:5556/dex",
                "http://dex:5556/dex/keys",
            ),
            (
                Idp::Zitadel,
                &[
                    "deploy/dev/zitadel/init.sh",
                    "deploy/dev/zitadel/setup.sh",
                    "deploy/dev/zitadel/token.sh",
                ][..],
                "http://localhost:8280",
                "http://zitadel:8080/oauth/v2/keys",
            ),
        ] {
            let plan = with_idp("persistence", idp);
            for seed in seeds {
                let contents = plan.contents(seed).unwrap_or_else(|| panic!("{seed}"));
                assert!(!contents.contains("{{"), "{seed}");
            }
            assert!(
                seeds
                    .iter()
                    .any(|seed| plan.contents(seed).unwrap().contains("my-notes")),
                "the seed names the project"
            );

            let compose = plan.contents("compose.yaml").unwrap();
            assert!(!compose.contains("{{"), "{compose}");
            assert_eq!(crate::idp::existing(compose), Some(idp));
            let service = compose_service(compose, idp.name());
            for expected in ["    image: ", "    healthcheck:\n", "      - \"127.0.0.1:"] {
                assert!(service.contains(expected), "{expected:?} in\n{service}");
            }
            let app = compose_service(compose, "app");
            assert!(
                app.contains(&format!("otel-collector,step-ca,{}\n", idp.name())),
                "{app}"
            );

            let config = plan.contents("config.yaml").unwrap();
            for expected in [
                "    authentication:\n".to_string(),
                format!("      issuer: [{issuer}]\n"),
                format!("      jwks_url: {jwks}\n"),
                "      valid_audience: [my-notes]\n".to_string(),
            ] {
                assert!(config.contains(&expected), "{expected:?} in\n{config}");
            }
            assert_eq!(
                config.contains("valid_authorizing_parties: [my-notes, my-notes-web]"),
                idp == Idp::Keycloak,
                "only Keycloak's tokens carry an `azp`"
            );

            let justfile = plan.contents("justfile").unwrap();
            assert!(justfile.contains("\ntoken $user=\"alice\""), "{justfile}");
            assert!(
                justfile.contains(&format!(
                    "    env 'JENNY__APPLICATIONS__MY-NOTES__AUTHENTICATION__JWKS_URL={}' \
                     JENNY__PERSISTENCE__POSTGRES__URL=",
                    idp.jwks_url(&project(), false)
                )),
                "a host run fetches the keys from localhost: {justfile}"
            );

            let lib = plan.contents("src/lib.rs").unwrap();
            for expected in [
                "pub fn build(server: JennyServer)",
                "pub fn build_with(\n    mut server: JennyServer,",
                ".app_section(\"my-notes.authentication\")?",
                "rest.layer(Authentication::required(authenticator))",
            ] {
                assert!(lib.contains(expected), "{expected:?} in\n{lib}");
            }
            let api_test = plan.contents("tests/api_test.rs").unwrap();
            assert!(api_test.contains("my_notes::build_with(server, test_authenticator())"));
            assert!(api_test.contains("StatusCode::UNAUTHORIZED"));
            let auth_test = plan.contents("tests/auth_test.rs").unwrap();
            assert!(
                auth_test.contains("my_notes::build(JennyServer"),
                "{auth_test}"
            );

            let devcontainer = plan.contents(".devcontainer/devcontainer.json").unwrap();
            assert!(devcontainer.contains(&format!("\"{}\",", idp.entry_service())));
            let readme = plan.contents("README.md").unwrap();
            assert!(readme.contains("just token"), "the README says how");
            let chart_config = plan
                .contents("deploy/helm/my-notes/files/config.yaml")
                .unwrap();
            assert!(
                chart_config.starts_with(&format!("{CHART_CONFIG_HEADER}{CHART_CONFIG_IDP_NOTE}")),
                "the chart's copy says the dev issuer must be replaced"
            );
            assert!(
                readme.contains("config.applications.my-notes.authentication"),
                "so does the README"
            );
        }
    }

    #[test]
    fn without_an_identity_provider_nothing_requires_a_token() {
        let plan = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &all_features(),
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap();
        assert!(
            !plan
                .contents("config.yaml")
                .unwrap()
                .contains("authentication:")
        );
        let justfile = plan.contents("justfile").unwrap();
        assert!(!justfile.contains("token"), "{justfile}");
        assert!(!justfile.contains("env '"), "{justfile}");
        let lib = plan.contents("src/lib.rs").unwrap();
        assert!(!lib.contains("Authentication"), "{lib}");
        assert!(!lib.contains("build_with"), "{lib}");
        assert!(!plan.paths().iter().any(|p| p.ends_with("auth_test.rs")));
        assert_eq!(
            crate::idp::existing(plan.contents("compose.yaml").unwrap()),
            None
        );

        let err = plan_project(
            "/tmp/does-not-matter",
            &project(),
            &resource(),
            &Features::default(),
            "version = \"0.1\"",
            None,
            true,
            Some(Idp::Dex),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("security"), "{err}");
    }

    #[test]
    fn verbatim_files_may_contain_helm_expressions() {
        let helm = "image: {{ .Values.image.repository }}:{{ .Chart.AppVersion }}\n\
                    {{- if .Values.enabled }}\nx: 1\n{{- end }}\n";
        let bindings = Bindings::new().set("project_kebab", "my-notes");
        assert_eq!(materialize(helm, Mode::Verbatim, &bindings).unwrap(), helm);
        assert!(
            materialize(helm, Mode::Render, &bindings).is_err(),
            "the renderer refuses what it does not know, hence the verbatim mode"
        );
        assert_eq!(
            materialize("name: {{project_kebab}}\n", Mode::Render, &bindings).unwrap(),
            "name: my-notes\n"
        );
    }

    #[test]
    fn a_project_ships_a_helm_chart_with_its_templates_copied_verbatim() {
        for features in [Features::default(), all_features()] {
            let plan = plan_project(
                "/tmp/does-not-matter",
                &project(),
                &resource(),
                &features,
                "version = \"0.1\"",
                None,
                true,
                None,
            )
            .unwrap();
            let chart = Path::new("deploy/helm/my-notes");
            for (path, source, mode) in CHART_FILES {
                let contents = plan
                    .contents(chart.join(path))
                    .unwrap_or_else(|| panic!("{path}"));
                match mode {
                    Mode::Verbatim => assert_eq!(contents, *source, "{path}"),
                    Mode::Render => assert!(!contents.contains("{{"), "{path}:\n{contents}"),
                }
            }
            for (path, _, mode) in CHART_FILES {
                assert_eq!(
                    *mode == Mode::Render,
                    ["Chart.yaml", "values.yaml"].contains(path),
                    "only Chart.yaml and values.yaml are rendered: {path}"
                );
            }
            assert!(
                plan.contents(chart.join("templates/deployment.yaml"))
                    .unwrap()
                    .contains("{{ .Values."),
                "Helm's own expressions survive"
            );

            let manifest = plan.contents(chart.join("Chart.yaml")).unwrap();
            for expected in [
                "apiVersion: v2\n",
                "name: my-notes\n",
                "appVersion: \"0.1.0\"\n",
            ] {
                assert!(manifest.contains(expected), "{expected:?} in\n{manifest}");
            }
            let cargo = plan.contents("Cargo.toml").unwrap();
            assert!(
                cargo.contains("version = \"0.1.0\"\n"),
                "appVersion is the project version"
            );

            let config = plan.contents(chart.join("files/config.yaml")).unwrap();
            assert!(config.starts_with(CHART_CONFIG_HEADER));
            assert_eq!(
                &config[CHART_CONFIG_HEADER.len()..],
                plan.contents("config.yaml").unwrap(),
                "the chart starts from the project's config.yaml"
            );

            let values = plan.contents(chart.join("values.yaml")).unwrap();
            for expected in [
                "  repository: my-notes\n",
                "  tag: \"\"\n",
                "management:\n  enabled: true\n",
                "  kind: httproute  # httproute | ingress | none\n",
            ] {
                assert!(values.contains(expected), "{expected:?} in\n{values}");
            }
            let all = features.has("messaging");
            for section in [
                "\npersistence:\n",
                "\nmessaging:\n",
                "\nobjects:\n",
                "\ntelemetry:\n",
                "\n  nats:\n    enabled: true\n",
                "\n  trust:\n",
            ] {
                assert_eq!(values.contains(section), all, "{section:?} in\n{values}");
            }
            assert!(
                values.contains("  postgres:\n    enabled: false\n") == all,
                "checking Postgres's certificate is asked for, never implied by NATS's"
            );

            let readme = plan.contents("README.md").unwrap();
            for expected in [
                "## Kubernetes\n",
                "helm install my-notes deploy/helm/my-notes ",
                "deploy/helm/my-notes/files/config.yaml",
            ] {
                assert!(readme.contains(expected), "{expected:?} in the README");
            }
            for expected in [
                "kind: ClusterIssuer\n",
                "StepClusterIssuer",
                "tls.listeners.enabled",
                "BackendTLSPolicy",
                "TLSRoute",
            ] {
                assert!(readme.contains(expected), "{expected:?} in the README");
            }
            assert!(values.contains("\ntls:\n"), "{values}");
        }
    }

    #[test]
    fn the_chart_offers_tls_for_the_listeners_and_whatever_else_uses_it() {
        for (features, tls, nats, trust_fallback) in [
            ("persistence", true, false, false),
            ("messaging", true, true, false),
            ("persistence,messaging", true, true, true),
            ("objects,security,telemetry", true, false, false),
        ] {
            let plan = plan_project(
                "/tmp/does-not-matter",
                &project(),
                &resource(),
                &Features::parse(&[features.to_string()]).unwrap(),
                "version = \"0.1\"",
                None,
                true,
                None,
            )
            .unwrap();
            let values = plan.contents("deploy/helm/my-notes/values.yaml").unwrap();
            assert_eq!(values.contains("\ntls:\n"), tls, "{features}");
            assert_eq!(values.contains("\n  nats:\n"), nats, "{features}");
            assert!(
                values.contains("\n  listeners:\n    enabled: false\n"),
                "the listeners' certificate is asked for: {features}"
            );
            assert_eq!(
                values.contains("\n  trust:\n"),
                features.contains("persistence")
            );
            assert_eq!(
                values.contains("else the ca.crt of the NATS client certificate"),
                trust_fallback,
                "{features}"
            );
        }
    }

    fn all_features() -> Features {
        Features::parse(&[Features::KNOWN.join(",")]).unwrap()
    }

    #[test]
    fn instructions_for_agents_are_only_planned_when_asked_for() {
        let mut plan = with_idp("persistence", Idp::Dex);
        for name in AGENTS_FILES {
            assert!(plan.contents(name).is_none(), "{name} without asking");
        }

        plan_agents(&mut plan, &project(), &Features::default(), true, None).unwrap();
        assert!(
            plan.contents("AGENTS.md")
                .unwrap()
                .starts_with("# AGENTS.md\n")
        );
        let claude = plan.contents("CLAUDE.md").unwrap();
        assert!(claude.starts_with("@AGENTS.md\n"), "{claude}");
        assert!(
            claude.contains("Keep this project's rules in AGENTS.md"),
            "{claude}"
        );
        assert_eq!(
            claude.lines().filter(|l| !l.is_empty()).count(),
            2,
            "{claude}"
        );
    }

    fn agents_md(features: &Features, dev_tls: bool, idp: Option<Idp>) -> String {
        let mut plan = Plan::new("/tmp/does-not-matter");
        plan_agents(&mut plan, &project(), features, dev_tls, idp).unwrap();
        plan.contents("AGENTS.md").unwrap().to_string()
    }

    #[test]
    fn agents_md_notes_only_the_projects_features_and_stays_short() {
        // (a line only a project with the feature gets, the feature)
        let notes = [
            ("- **Postgres**", "persistence"),
            ("- **Apache AGE**", "graph"),
            ("- **Messaging**", "messaging"),
            ("persistence.postgres.outbox: true", "persistence,messaging"),
            ("`just up`, then `just run-nats`", "messaging"),
            ("- **Files**", "objects"),
            ("`just up`, then `just run-objects`", "objects"),
            ("- **Security**", "security"),
            ("- **OpenAPI**", "openapi"),
            ("- **gRPC**", "grpc"),
            ("`src/adapter/inbound/grpc/`", "grpc"),
            ("- **Telemetry**", "telemetry"),
        ];

        let plain = agents_md(&Features::default(), false, None);
        for (line, _) in notes {
            assert!(
                !plain.contains(line),
                "{line} in a default project:\n{plain}"
            );
        }
        for line in [
            "- **Dev identity provider**",
            "`just token`",
            "`just ready`",
        ] {
            assert!(!plain.contains(line), "{line} in a default project");
        }
        for line in [
            "**Dependencies point inward.**",
            "| `just check` |",
            "| `just test` |",
            "`applications.my-notes`",
            "https://sashakm.github.io/jenny/agents/",
            "https://sashakm.github.io/jenny/llms-full.txt",
        ] {
            assert!(plain.contains(line), "{line} missing:\n{plain}");
        }

        for (line, feature) in notes {
            let features = Features::parse(&[feature.to_string()]).unwrap();
            let text = agents_md(&features, false, None);
            assert!(
                text.contains(line),
                "{line} missing with {feature}:\n{text}"
            );
        }
        assert!(agents_md(&Features::default(), true, None).contains("`just ready`"));
        // The outbox relays to the bus, which only `messaging` has.
        let persistence = Features::parse(&["persistence".to_string()]).unwrap();
        assert!(!agents_md(&persistence, false, None).contains("outbox"));

        // Every block at once: still short enough to be read whole.
        let mut features = all_features();
        features.insert("security");
        let full = agents_md(&features, true, Some(Idp::Keycloak));
        for (line, _) in notes {
            assert!(full.contains(line), "{line} missing:\n{full}");
        }
        assert!(full.contains("- **Dev identity provider** (keycloak, compose.yaml)"));
        assert!(full.contains("| `just token` |"));
        let lines = full.lines().count();
        assert!(lines <= 150, "AGENTS.md is {lines} lines");
    }

    #[test]
    fn a_planned_resource_touches_only_resource_files() {
        let plan = plan_resource(
            "/tmp/does-not-matter",
            &project(),
            &ResourceNames::parse("order").unwrap(),
            &Features::default(),
        )
        .unwrap();

        let paths: Vec<String> = plan
            .paths()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        // The store is jenny's, so there is no outbound adapter to generate.
        assert_eq!(paths.len(), 5, "one file per ring: {paths:?}");
        assert!(paths.iter().all(|p| p.contains("order")));
        assert!(!paths.iter().any(|p| p == "Cargo.toml"));
    }

    #[test]
    fn module_declarations_are_inserted_sorted_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.rs");
        std::fs::write(&path, "//! Entities.\n\npub mod note;\npub mod zebra;\n").unwrap();

        append_module_line(&path, "pub mod order;").unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents,
            "//! Entities.\n\npub mod note;\npub mod order;\npub mod zebra;\n"
        );

        // Idempotent.
        append_module_line(&path, "pub mod order;").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    fn a_module_declaration_can_be_added_to_a_file_that_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.rs");
        std::fs::write(&path, "//! Entities and value objects.\n").unwrap();

        append_module_line(&path, "pub mod note;").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "//! Entities and value objects.\n\npub mod note;\n"
        );
    }

    /// `name = "1.2"` and `name = { version = "1.2", … }` lines in the dependency tables, by
    /// name. Other tables are skipped: `[package]`'s own `version` is no requirement.
    fn requirements(manifest: &str) -> std::collections::BTreeMap<&str, &str> {
        let mut in_dependencies = false;
        manifest
            .lines()
            .filter_map(|line| {
                if let Some(table) = line.trim().strip_prefix('[') {
                    in_dependencies = table.trim_end_matches(']').ends_with("dependencies");
                    return None;
                }
                if !in_dependencies {
                    return None;
                }
                let (name, rest) = line.split_once(" = ")?;
                let rest = rest.strip_prefix("{ version = ").unwrap_or(rest);
                let version = rest.strip_prefix('"')?.split('"').next()?;
                Some((name.trim(), version))
            })
            .collect()
    }

    /// The semver-compatible part of a requirement: the major, or `0.minor` before 1.0.
    fn compatibility(requirement: &str) -> String {
        let mut parts = requirement.trim_start_matches(['^', '=']).split('.');
        let major = parts.next().unwrap_or_default();
        if major == "0" {
            format!("0.{}", parts.next().unwrap_or_default())
        } else {
            major.to_string()
        }
    }

    #[test]
    fn template_dependencies_track_the_workspace_majors() {
        // A generated project resolves its own versions. One major behind jenny links two
        // copies of the crate, and the traits jenny's types implement stop matching the
        // ones the project's code names.
        let workspace = requirements(include_str!("../../../Cargo.toml"));
        let template = requirements(include_str!("../templates/project/Cargo.toml.tmpl"));
        // The gRPC test's client speaks to jenny's server through tonic's types: a
        // second tonic, or a second hyper under it, would not compile against them.
        for name in [
            "tonic",
            "tonic-prost",
            "hyper",
            "hyper-util",
            "http",
            "tower",
        ] {
            assert!(
                template.contains_key(name),
                "`{name}` is not in the template"
            );
            assert!(
                workspace.contains_key(name),
                "`{name}` is not in the workspace"
            );
        }
        for (name, version) in template {
            if let Some(expected) = workspace.get(name) {
                assert_eq!(
                    compatibility(version),
                    compatibility(expected),
                    "`{name}` in the project template is not on the workspace's major"
                );
            }
        }
    }

    #[test]
    fn generation_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = Plan::new(dir.path());
        plan.add("src/main.rs", "fn main() {}\n".to_string());
        plan.write().unwrap();

        let err = plan.write().unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }
}
