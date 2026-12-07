//! `cargo jenny` — scaffolding for jenny services.
//!
//! New services all have the same skeleton, and the repetitive parts are exactly where
//! the layering gets bent: someone in a hurry puts the DTO next to the entity, or the
//! repository trait next to its sqlx implementation, and the structure the framework
//! relies on quietly stops holding. Generating the right shape by default is a cheaper
//! way to keep it than catching it in review.
//!
//! ```text
//! cargo jenny new my-notes --features persistence,messaging
//! cargo jenny add resource order
//! cargo jenny add idp keycloak   # a dev identity provider, and tokens on the API
//! cargo jenny add agents     # AGENTS.md and CLAUDE.md, instructions for coding agents
//! cargo jenny dev            # the dependencies and the service, in containers
//! cargo jenny proto          # write proto/<package>.proto (a `grpc` project); --check compares
//! ```

#![forbid(unsafe_code)]

mod dev;
mod idp;
mod names;
mod proto;
mod scaffold;
mod template;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use idp::Idp;
use names::{ProjectNames, ResourceNames};
use scaffold::{Features, Plan, plan_agents, plan_project, plan_project_test, plan_resource};

/// Cargo invokes `cargo-jenny jenny <args>`, so the outer level swallows that first
/// `jenny`. Running the binary directly works too.
#[derive(Parser)]
#[command(name = "cargo-jenny", bin_name = "cargo", version, about)]
enum CargoCli {
    Jenny(Cli),
}

#[derive(Args)]
#[command(version, about = "Scaffolding for jenny services", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Generate a new jenny service.
    New(NewArgs),
    /// Add something to an existing service.
    #[command(subcommand)]
    Add(AddCommand),
    /// Run the service and its dependencies in containers, rebuilt on every change.
    ///
    /// Runs the project's compose.yaml with its `app` profile (`compose --profile app up
    /// --build --detach`), then follows the service's logs; Ctrl-C stops the containers.
    /// The same as running compose by hand: nothing is generated at run time.
    Dev(dev::DevArgs),
    /// Write the service's protobuf contract to `proto/<package>.proto`, from its DTOs and
    /// gRPC services (a project generated with `--features grpc`).
    ///
    /// Runs the project's contract test (`tests/contract_test.rs`) with `UPDATE_PROTO=1`.
    /// With `--check`, runs it as it is: it fails when the committed file is stale, and
    /// lists the changes that would break clients.
    Proto(ProtoArgs),
}

#[derive(Args)]
struct ProtoArgs {
    /// Compare instead of writing: exit non-zero on a stale file or a breaking change.
    #[arg(long)]
    check: bool,

    /// The project root. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

#[derive(Args)]
struct NewArgs {
    /// Name of the service. May be a path, in which case its last segment is the name.
    name: String,

    /// Optional pieces: persistence, graph (Apache AGE; implies persistence), messaging,
    /// objects, security, openapi, swagger-ui, telemetry, grpc (gRPC beside REST, with a
    /// committed `.proto` that `cargo jenny proto` writes).
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,

    /// Name of the starter resource.
    #[arg(long, default_value = "item")]
    resource: String,

    /// Where to create the project. Defaults to `./<name>`.
    #[arg(long)]
    path: Option<PathBuf>,

    /// Depend on a local checkout of jenny instead of the release this CLI belongs to.
    ///
    /// For working on jenny itself: a project generated this way builds against your
    /// working tree.
    #[arg(long)]
    jenny_path: Option<PathBuf>,

    /// Keep the dev environment plaintext: the service's listeners, NATS and Postgres.
    ///
    /// By default compose.yaml runs a dev CA (step-ca): the service serves HTTPS, its
    /// management port requires a client certificate, and it talks TLS to NATS and
    /// Postgres, with certificates of its own that rotate hourly (ADR-034).
    #[arg(long)]
    no_dev_tls: bool,

    /// A dev identity provider in compose.yaml, pre-seeded with clients and the users
    /// alice and bob, whose tokens the API's routes then require. Implies `security`.
    #[arg(long, value_enum)]
    idp: Option<Idp>,

    /// Also write AGENTS.md, instructions for coding agents, and a CLAUDE.md that imports
    /// it. Opt-in: without the flag neither file is written.
    ///
    /// AGENTS.md is short: the project's layout, the one rule, notes for the features it
    /// was generated with, and which `just` recipes to run when. It links to the agents
    /// guide on jenny's website for the rest. `cargo jenny add agents` writes the same
    /// files into an existing project.
    #[arg(long)]
    agents: bool,

    /// Print what would be written, without writing it.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Subcommand)]
enum AddCommand {
    /// Add a resource: aggregate, store port, use cases, REST routes and tests.
    Resource(AddResourceArgs),
    /// Add a dev identity provider to compose.yaml, its seed files under deploy/dev/, its
    /// configuration to config.yaml and a `token` recipe to the justfile. Prints the
    /// src/lib.rs wiring rather than editing it.
    Idp(AddIdpArgs),
    /// Add AGENTS.md, instructions for coding agents, and a CLAUDE.md that imports it.
    ///
    /// The same files `new --agents` writes, for the features the project's Cargo.toml
    /// gives jenny, the identity provider its compose.yaml runs and its dev PKI. Opt-in,
    /// as on `new`; refused if either file exists, so one you edited is never replaced.
    Agents(AddAgentsArgs),
}

#[derive(Args)]
struct AddAgentsArgs {
    /// The project root. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Print what would be written, without writing it.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct AddIdpArgs {
    /// The identity provider.
    #[arg(value_enum)]
    name: Idp,

    /// The project root. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Print what would be written, without writing it.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct AddResourceArgs {
    /// Singular name of the resource, e.g. `order`.
    name: String,

    /// The project root. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Optional pieces the generated code should assume.
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,

    /// Print what would be written, without writing it.
    #[arg(long)]
    dry_run: bool,
}

fn main() -> Result<()> {
    let CargoCli::Jenny(cli) = CargoCli::parse();
    match cli.command {
        Command::New(args) => new_project(args),
        Command::Add(AddCommand::Resource(args)) => add_resource(args),
        Command::Add(AddCommand::Idp(args)) => add_idp(args),
        Command::Add(AddCommand::Agents(args)) => add_agents(args),
        Command::Proto(args) => proto::run(&args.path, args.check),
        Command::Dev(args) => {
            let cwd = std::env::current_dir().context("reading the current directory")?;
            dev::run(&args, &cwd, &mut dev::SystemRunner::new()?)
        }
    }
}

fn new_project(args: NewArgs) -> Result<()> {
    let project = ProjectNames::parse(&args.name)?;
    let resource = ResourceNames::parse(&args.resource)?;
    let mut features = Features::parse(&args.features)?;
    // The provider's tokens are checked by jenny-security, as `graph` needs `persistence`.
    if args.idp.is_some() {
        features.insert("security");
    }

    let root = args.path.unwrap_or_else(|| PathBuf::from(&project.kebab));
    if root.exists() && root.read_dir().is_ok_and(|mut d| d.next().is_some()) {
        bail!("{} already exists and is not empty", root.display());
    }

    let checkout = args
        .jenny_path
        .as_ref()
        .map(|path| {
            std::fs::canonicalize(path)
                .with_context(|| format!("resolving --jenny-path {}", path.display()))
        })
        .transpose()?;
    let dependency = match &checkout {
        Some(absolute) => {
            let facade = absolute.join("crates/jenny");
            let target = if facade.exists() {
                facade
            } else {
                absolute.clone()
            };
            format!("path = \"{}\"", target.display())
        }
        // jenny's crates are released in lockstep, so the CLI's own version is the
        // jenny version its templates were written against.
        None => format!("version = \"{}\"", env!("CARGO_PKG_VERSION")),
    };

    let mut plan = plan_project(
        &root,
        &project,
        &resource,
        &features,
        &dependency,
        checkout.as_deref(),
        !args.no_dev_tls,
        args.idp,
    )?;
    plan_project_test(&mut plan, &project, &resource, &features, args.idp)?;
    if args.agents {
        plan_agents(&mut plan, &project, &features, !args.no_dev_tls, args.idp)?;
    }

    if args.dry_run {
        report(&plan);
        return Ok(());
    }

    plan.write()?;

    println!("Created {} in {}", project.kebab, plan.root().display());
    report(&plan);
    println!();
    println!("  cd {}", root.display());
    println!("  just test");
    println!("  cargo jenny dev   # the service and its dependencies, in containers");
    println!("  just run          # or the service on the host");
    if let Some(idp) = args.idp {
        println!();
        println!(
            "The API takes tokens from {} (compose.yaml): `just token` gets one for alice.",
            idp.name()
        );
    }
    Ok(())
}

fn add_resource(args: AddResourceArgs) -> Result<()> {
    let resource = ResourceNames::parse(&args.name)?;
    let features = Features::parse(&args.features)?;

    let manifest = args.path.join("Cargo.toml");
    if !manifest.exists() {
        bail!(
            "{} does not look like a cargo project (no Cargo.toml)",
            args.path.display()
        );
    }
    let project = project_name_from(&manifest)?;
    // A project generated with `grpc` says so in its jenny dependency: its resources get
    // a gRPC service too.
    let mut features = features;
    if jenny_has(&manifest, "grpc") {
        features.insert("grpc");
    }

    let plan = plan_resource(&args.path, &project, &resource, &features)?;
    plan.ensure_clear()?;

    if args.dry_run {
        report(&plan);
        return Ok(());
    }

    plan.write()?;

    println!("Added resource `{}`", resource.snake);
    report(&plan);
    println!();
    println!("Wire it up in src/lib.rs:");
    println!();
    // A project generated with `persistence` says so in its jenny dependency, so the
    // flag need not be repeated here.
    let persistence = features.has("persistence") || jenny_has(&manifest, "persistence");
    println!("{}", wiring(&resource, persistence, features.has("grpc")));
    if features.has("grpc") {
        println!();
        println!(
            "and in src/adapter/inbound/grpc/mod.rs, its messages and service:\n\n\
             \x20   let contract = {snake}::messages(contract);   // in contract()\n\
             \x20   {snake}::methods().descriptor().clone(),      // in services()\n\n\
             then run `cargo jenny proto` to add them to the committed .proto.",
            snake = resource.snake
        );
    }
    println!();
    println!(
        "The composition root is the one file worth reading top to bottom, so it is \n\
         left for you to edit rather than rewritten by a generator."
    );
    Ok(())
}

/// `cargo jenny add idp`: the same compose services, seed files, configuration and
/// `token` recipe `new --idp` writes, added to a project by editing text, so its
/// comments stay. Running it again adds only what is missing; a second, different
/// provider is refused. Nothing is written unless every edit can be made.
fn add_idp(args: AddIdpArgs) -> Result<()> {
    let root = &args.path;
    let manifest = root.join("Cargo.toml");
    if !manifest.exists() {
        bail!(
            "{} does not look like a cargo project (no Cargo.toml)",
            root.display()
        );
    }
    let project = project_name_from(&manifest)?;
    let idp = args.name;
    let bindings = scaffold::idp_bindings(&project, idp)?;
    let fragment = |key: &str| bindings.get(key).unwrap_or_default().to_string();

    let read = |name: &str| {
        let path = root.join(name);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    let compose = read("compose.yaml").context(
        "`add idp` adds to the dev environment's compose.yaml, which this project does not have",
    )?;
    let existing = idp::existing(&compose);
    idp::ensure_compatible(existing, idp)?;

    // (file, new contents) for files that exist, decided before anything is written.
    let mut changes: Vec<(&str, String)> = Vec::new();
    let mut compose_now = compose.clone();
    if existing.is_none() {
        compose_now = idp::insert_compose_services(&compose_now, &fragment("idp_compose"))
            .with_context(|| {
                format!(
                    "add these services under `services:` by hand:\n\n{}",
                    fragment("idp_compose")
                )
            })?;
    }
    if let Some(updated) = idp::add_no_proxy(&compose_now, idp) {
        compose_now = updated;
    }
    if compose_now != compose {
        changes.push(("compose.yaml", compose_now));
    }

    let config = read("config.yaml")?;
    let block = fragment("idp_config");
    match idp::insert_config_block(&config, &project, &block).with_context(|| {
        format!(
            "add this to `applications.{}` by hand:\n\n{block}",
            project.kebab
        )
    })? {
        Some(updated) => changes.push(("config.yaml", updated)),
        None if existing.is_none() => println!(
            "config.yaml already has `applications.{}.authentication`; left as it is",
            project.kebab
        ),
        None => {}
    }

    if let Ok(justfile) = read("justfile")
        && !idp::has_recipe(&justfile, "token")
    {
        changes.push((
            "justfile",
            format!("{}\n\n{}\n", justfile.trim_end(), fragment("idp_just")),
        ));
    }

    let mut plan = Plan::new(root);
    for (path, contents) in idp::seed_files(idp, &bindings)? {
        if !root.join(path).exists() {
            plan.add(path, contents);
        }
    }

    if changes.is_empty() && plan.paths().is_empty() {
        println!("This project already has {}; nothing to add.", idp.name());
    } else if args.dry_run {
        for (path, _) in &changes {
            println!("  {path} (changed)");
        }
        report(&plan);
        return Ok(());
    } else {
        plan.write()?;
        for (path, contents) in &changes {
            let path = root.join(path);
            std::fs::write(&path, contents)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        println!("Added the dev identity provider `{}`", idp.name());
        for (path, _) in &changes {
            println!("  {path} (changed)");
        }
        report(&plan);
    }

    let manifest = std::fs::read_to_string(&manifest).unwrap_or_default();
    if let Some(line) = idp::jenny_line_without_security(&manifest) {
        println!();
        println!("Cargo.toml's jenny has no `security` feature, which checks the tokens. Make it:");
        println!();
        println!("    {}", with_security(line));
    }
    println!();
    println!("Wire it up in src/lib.rs, so the API's routes require its tokens:");
    println!();
    println!("{}", idp::wiring(&project));
    println!();
    println!(
        "Requests in your tests then need credentials too: a project generated with\n\
         `cargo jenny new --idp` shows how (`build_with` and tests/api_test.rs). A service\n\
         run on the host fetches the keys from localhost; prefix its command with\n\n    {}\n\n\
         and a dev container starts the provider once `{}` is in\n\
         .devcontainer/devcontainer.json's `runServices`. `just token` gets a token for alice.",
        fragment("host_run").trim_end(),
        fragment("idp_entry"),
    );
    Ok(())
}

/// `cargo jenny add agents`: AGENTS.md and CLAUDE.md, as `new --agents` writes them for
/// the features, identity provider and dev PKI the project has.
fn add_agents(args: AddAgentsArgs) -> Result<()> {
    let root = &args.path;
    let manifest = root.join("Cargo.toml");
    if !manifest.exists() {
        bail!(
            "{} does not look like a cargo project (no Cargo.toml)",
            root.display()
        );
    }
    let project = project_name_from(&manifest)?;

    let present: Vec<&str> = scaffold::AGENTS_FILES
        .into_iter()
        .filter(|name| root.join(name).exists())
        .collect();
    if !present.is_empty() {
        let (verb, object) = if present.len() == 1 {
            ("exists", "it")
        } else {
            ("exist", "them")
        };
        bail!(
            "{} already {verb} in {}; refusing to overwrite {object}",
            present.join(" and "),
            root.display(),
        );
    }

    let features = features_from(&manifest)?;
    if !std::fs::read_to_string(&manifest)?
        .lines()
        .any(|line| line.starts_with("jenny ="))
    {
        println!(
            "Cargo.toml has no one-line `jenny = {{ …, features = [...] }}` dependency, as \n\
             `cargo jenny new` writes it: AGENTS.md gets no notes for jenny's features."
        );
    }
    let compose = std::fs::read_to_string(root.join("compose.yaml")).unwrap_or_default();
    let idp = idp::existing(&compose);
    // The dev CA's own service; its name is in every project's NO_PROXY lists too.
    let dev_tls = compose.lines().any(|line| line.trim_end() == "  step-ca:");

    let mut plan = Plan::new(root);
    plan_agents(&mut plan, &project, &features, dev_tls, idp)?;
    plan.ensure_clear()?;

    if args.dry_run {
        report(&plan);
        return Ok(());
    }
    plan.write()?;
    println!("Added instructions for coding agents");
    report(&plan);
    println!();
    println!(
        "AGENTS.md describes the features Cargo.toml gives jenny; edit it as the project\n\
         grows. CLAUDE.md only imports it, so keep the project's rules in AGENTS.md."
    );
    Ok(())
}

/// The features of `cargo jenny new` a project's `jenny = …` dependency has.
fn features_from(manifest: &std::path::Path) -> Result<Features> {
    let names: Vec<String> = Features::KNOWN
        .iter()
        .filter(|feature| jenny_has(manifest, Features::cargo_name(feature)))
        .map(|feature| feature.to_string())
        .collect();
    Features::parse(&names)
}

/// A `jenny = …` dependency line with `security` among its features.
fn with_security(line: &str) -> String {
    if let Some((before, after)) = line.split_once("features = [") {
        let separator = if after.trim_start().starts_with(']') {
            ""
        } else {
            ", "
        };
        format!("{before}features = [\"security\"{separator}{after}")
    } else if let Some(open) = line.strip_suffix('}') {
        format!("{}, features = [\"security\"] }}", open.trim_end())
    } else {
        format!("{} # with features = [\"security\"]", line)
    }
}

/// The lines `add resource` prints for the composition root: the same Postgres-or-memory
/// choice `new` generated when the project has `persistence`, memory otherwise.
/// Whether the project's `jenny = …` dependency lists `feature`.
fn jenny_has(manifest: &std::path::Path, feature: &str) -> bool {
    std::fs::read_to_string(manifest).is_ok_and(|manifest| {
        manifest
            .lines()
            .any(|line| line.starts_with("jenny =") && line.contains(&format!("\"{feature}\"")))
    })
}

fn wiring(resource: &ResourceNames, persistence: bool, grpc: bool) -> String {
    let (snake, plural, pascal, screaming) = (
        &resource.snake,
        &resource.plural,
        &resource.pascal,
        &resource.screaming,
    );
    let store = if persistence {
        format!(
            "    const {screaming}_QUERYABLE: [(&str, ValueKind); 1] = [(\"name\", ValueKind::Text)];\n\
             \x20   let {plural}_store: Arc<domain::port::{snake}_store::{pascal}Store> = match server.postgres()? {{\n\
             \x20       Some(postgres) => Arc::new(postgres.documents::<{pascal}>().queryable({screaming}_QUERYABLE)),\n\
             \x20       None => Arc::new(Memory::<{pascal}>::new().queryable({screaming}_QUERYABLE)),\n\
             \x20   }};"
        )
    } else {
        format!(
            "    let {plural}_store = Arc::new(Memory::<{pascal}>::new().queryable([(\"name\", ValueKind::Text)]));"
        )
    };
    let grpc = if grpc {
        format!(
            "\n\
             \x20   let grpc = grpc\n\
             \x20       .mount(\"{plural}\", adapter::inbound::grpc::{snake}::service({plural}.clone()))?;"
        )
    } else {
        String::new()
    };
    format!(
        "{store}\n\
         \x20   let {plural} = {pascal}s::new({plural}_store, events.clone());\n\
         {grpc}\n\
         \x20   let rest = rest\n\
         \x20       .mount(adapter::inbound::rest::{snake}::routes({plural}))?;"
    )
}

/// Read `name` out of a `Cargo.toml` without a TOML parser.
///
/// The alternative is a dependency for one field of one file the tool itself generated.
fn project_name_from(manifest: &std::path::Path) -> Result<ProjectNames> {
    let contents = std::fs::read_to_string(manifest)
        .with_context(|| format!("reading {}", manifest.display()))?;

    let name = contents
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with('[') || line.starts_with("[package]"))
        .find_map(|line| line.strip_prefix("name"))
        .and_then(|rest| rest.trim().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"'))
        .filter(|value| !value.is_empty())
        .with_context(|| format!("could not find a package name in {}", manifest.display()))?;

    ProjectNames::parse(name)
}

fn report(plan: &scaffold::Plan) {
    for path in plan.paths() {
        println!("  {}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_printed_wiring_matches_how_the_project_stores_things() {
        let order = ResourceNames::parse("order").unwrap();
        let memory = wiring(&order, false, false);
        assert!(memory.contains("Memory::<Order>::new()"), "{memory}");
        assert!(!memory.contains("postgres"), "{memory}");
        assert!(!memory.contains("grpc"), "{memory}");

        let grpc = wiring(&order, false, true);
        assert!(
            grpc.contains(
                ".mount(\"orders\", adapter::inbound::grpc::order::service(orders.clone()))?;"
            ),
            "{grpc}"
        );

        let postgres = wiring(&order, true, false);
        assert!(postgres.contains("match server.postgres()?"), "{postgres}");
        assert!(
            postgres.contains("postgres.documents::<Order>()"),
            "{postgres}"
        );
        assert!(postgres.contains("routes(orders)"), "{postgres}");
    }
    use clap::CommandFactory;

    #[test]
    fn the_cargo_subcommand_surface_is_valid() {
        CargoCli::command().debug_assert();
    }

    #[test]
    fn arguments_parse_the_way_cargo_passes_them() {
        let CargoCli::Jenny(cli) = CargoCli::parse_from([
            "cargo",
            "jenny",
            "new",
            "my-notes",
            "--features",
            "persistence,messaging",
        ]);
        let Command::New(args) = cli.command else {
            panic!("expected `new`");
        };
        assert_eq!(args.name, "my-notes");
        assert_eq!(args.features, ["persistence", "messaging"]);
        assert_eq!(args.resource, "item", "the default starter resource");
    }

    #[test]
    fn add_resource_parses() {
        let CargoCli::Jenny(cli) =
            CargoCli::parse_from(["cargo", "jenny", "add", "resource", "order"]);
        let Command::Add(AddCommand::Resource(args)) = cli.command else {
            panic!("expected `add resource`");
        };
        assert_eq!(args.name, "order");
        assert_eq!(args.path, PathBuf::from("."));
    }

    #[test]
    fn dev_parses_with_its_passthrough_arguments() {
        let CargoCli::Jenny(cli) = CargoCli::parse_from([
            "cargo",
            "jenny",
            "dev",
            "--engine",
            "podman",
            "--no-follow",
            "--",
            "--wait",
        ]);
        let Command::Dev(args) = cli.command else {
            panic!("expected `dev`");
        };
        assert_eq!(args.engine, Some(dev::Engine::Podman));
        assert!(args.no_follow && !args.down);
        assert_eq!(args.up_args, ["--wait"]);
    }

    #[test]
    fn an_identity_provider_is_one_of_the_known_ones() {
        let CargoCli::Jenny(cli) =
            CargoCli::parse_from(["cargo", "jenny", "new", "my-notes", "--idp", "dex"]);
        let Command::New(args) = cli.command else {
            panic!("expected `new`");
        };
        assert_eq!(args.idp, Some(Idp::Dex));

        let err = CargoCli::try_parse_from(["cargo", "jenny", "new", "x", "--idp", "okta"])
            .err()
            .unwrap()
            .to_string();
        for known in ["keycloak", "zitadel", "dex"] {
            assert!(err.contains(known), "{err}");
        }

        let CargoCli::Jenny(cli) =
            CargoCli::parse_from(["cargo", "jenny", "add", "idp", "keycloak", "--dry-run"]);
        let Command::Add(AddCommand::Idp(args)) = cli.command else {
            panic!("expected `add idp`");
        };
        assert_eq!(args.name, Idp::Keycloak);
        assert!(args.dry_run);
    }

    #[test]
    fn the_printed_cargo_line_gains_security() {
        assert_eq!(
            with_security(r#"jenny = { version = "0.9", features = ["server"] }"#),
            r#"jenny = { version = "0.9", features = ["security", "server"] }"#
        );
        assert_eq!(
            with_security(r#"jenny = { version = "0.9", features = [] }"#),
            r#"jenny = { version = "0.9", features = ["security"] }"#
        );
        assert_eq!(
            with_security(r#"jenny = { version = "0.9" }"#),
            r#"jenny = { version = "0.9", features = ["security"] }"#
        );
    }

    /// A project as `new` writes it, in a temporary directory.
    fn generated(features: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let project = ProjectNames::parse("my-notes").unwrap();
        let resource = ResourceNames::parse("item").unwrap();
        let features = Features::parse(&[features.to_string()]).unwrap();
        plan_project(
            dir.path(),
            &project,
            &resource,
            &features,
            "version = \"0.1\"",
            None,
            true,
            None,
        )
        .unwrap()
        .write()
        .unwrap();
        dir
    }

    fn add(dir: &tempfile::TempDir, idp: Idp) -> Result<()> {
        add_idp(AddIdpArgs {
            name: idp,
            path: dir.path().to_path_buf(),
            dry_run: false,
        })
    }

    #[test]
    fn add_idp_writes_what_new_does_once_and_refuses_a_second_provider() {
        let dir = generated("persistence,messaging");
        let read = |path: &str| std::fs::read_to_string(dir.path().join(path)).unwrap();
        let before = read("compose.yaml");

        add(&dir, Idp::Keycloak).unwrap();
        let compose = read("compose.yaml");
        assert_eq!(idp::existing(&compose), Some(Idp::Keycloak));
        assert!(
            compose.starts_with(&before[..before.find("services:").unwrap()]),
            "the comments stay"
        );
        assert!(
            compose.ends_with("\nvolumes:\n  cargo-target:\n  cargo-registry:\n  postgres-data:\n  step-ca-data:\n"),
            "{compose}"
        );
        // Only the app's NO_PROXY: the dev PKI's services do not talk to the provider.
        assert_eq!(compose.matches(",keycloak\n").count(), 2, "{compose}");
        assert!(compose.contains("      NO_PROXY: step-ca\n"), "{compose}");
        assert!(read("config.yaml").contains(
            "    authentication:\n      issuer: [http://localhost:8180/realms/my-notes]\n"
        ));
        assert!(idp::has_recipe(&read("justfile"), "token"));
        assert!(read("deploy/dev/keycloak/realm.json").contains("\"realm\": \"my-notes\""));

        // What `new --idp keycloak` writes, in the same words.
        let bindings =
            scaffold::idp_bindings(&ProjectNames::parse("my-notes").unwrap(), Idp::Keycloak)
                .unwrap();
        assert!(compose.contains(bindings.get("idp_compose").unwrap()));

        // Again: nothing changes.
        let snapshot: Vec<String> = ["compose.yaml", "config.yaml", "justfile"]
            .map(read)
            .to_vec();
        add(&dir, Idp::Keycloak).unwrap();
        assert_eq!(
            ["compose.yaml", "config.yaml", "justfile"]
                .map(read)
                .to_vec(),
            snapshot
        );

        // A missing seed file comes back; one you edited is kept.
        std::fs::remove_file(dir.path().join("deploy/dev/keycloak/realm.json")).unwrap();
        add(&dir, Idp::Keycloak).unwrap();
        assert!(dir.path().join("deploy/dev/keycloak/realm.json").exists());

        let err = add(&dir, Idp::Dex).unwrap_err().to_string();
        assert!(err.contains("`keycloak`"), "{err}");
        assert!(
            !dir.path().join("deploy/dev/dex").exists(),
            "nothing written"
        );
    }

    #[test]
    fn add_idp_refuses_a_compose_file_it_cannot_edit_and_writes_nothing() {
        let dir = generated("persistence");
        std::fs::write(dir.path().join("compose.yaml"), "services: {}\n").unwrap();
        let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        let err = format!("{:#}", add(&dir, Idp::Dex).unwrap_err());
        assert!(err.contains("by hand"), "{err}");
        assert!(err.contains("  dex:"), "the services to add: {err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.yaml")).unwrap(),
            config
        );
        assert!(!dir.path().join("deploy/dev/dex").exists());
    }

    fn add_agents_to(dir: &tempfile::TempDir, dry_run: bool) -> Result<()> {
        add_agents(AddAgentsArgs {
            path: dir.path().to_path_buf(),
            dry_run,
        })
    }

    #[test]
    fn new_takes_agents_as_an_opt_in_flag() {
        let parse = |args: &[&str]| {
            let CargoCli::Jenny(cli) = CargoCli::parse_from(args);
            let Command::New(args) = cli.command else {
                panic!("expected `new`");
            };
            args.agents
        };
        assert!(!parse(&["cargo", "jenny", "new", "my-notes"]));
        assert!(parse(&["cargo", "jenny", "new", "my-notes", "--agents"]));

        let CargoCli::Jenny(cli) =
            CargoCli::parse_from(["cargo", "jenny", "add", "agents", "--dry-run"]);
        let Command::Add(AddCommand::Agents(args)) = cli.command else {
            panic!("expected `add agents`");
        };
        assert!(args.dry_run);
        assert_eq!(args.path, PathBuf::from("."));
    }

    #[test]
    fn add_agents_writes_what_new_agents_does_for_the_projects_features() {
        let dir = generated("persistence,graph,grpc,telemetry");
        let read = |path: &str| std::fs::read_to_string(dir.path().join(path)).unwrap();

        add_agents_to(&dir, true).unwrap();
        for name in scaffold::AGENTS_FILES {
            assert!(!dir.path().join(name).exists(), "a dry run wrote {name}");
        }

        add_agents_to(&dir, false).unwrap();
        // What `new --agents` writes for the same project: features from Cargo.toml, and
        // the dev PKI from compose.yaml.
        let features = Features::parse(&["persistence,graph,grpc,telemetry".to_string()]).unwrap();
        let project = ProjectNames::parse("my-notes").unwrap();
        let expected = tempfile::tempdir().unwrap();
        let mut plan = Plan::new(expected.path());
        plan_agents(&mut plan, &project, &features, true, None).unwrap();
        plan.write().unwrap();
        for name in scaffold::AGENTS_FILES {
            let written = std::fs::read_to_string(expected.path().join(name)).unwrap();
            assert_eq!(read(name), written, "{name}");
        }
        let agents = read("AGENTS.md");
        assert!(agents.contains("- **Apache AGE**"), "{agents}");
        assert!(agents.contains("- **Telemetry**"), "{agents}");
        assert!(!agents.contains("- **Messaging**"), "{agents}");
    }

    #[test]
    fn add_agents_names_just_ready_only_with_the_dev_pki() {
        for (dev_tls, flags) in [(true, "persistence"), (false, "persistence")] {
            let dir = tempfile::tempdir().unwrap();
            let project = ProjectNames::parse("my-notes").unwrap();
            let features = Features::parse(&[flags.to_string()]).unwrap();
            plan_project(
                dir.path(),
                &project,
                &ResourceNames::parse("item").unwrap(),
                &features,
                "version = \"0.1\"",
                None,
                dev_tls,
                None,
            )
            .unwrap()
            .write()
            .unwrap();
            add_agents_to(&dir, false).unwrap();
            let agents = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
            let justfile = std::fs::read_to_string(dir.path().join("justfile")).unwrap();
            assert_eq!(idp::has_recipe(&justfile, "ready"), dev_tls);
            assert_eq!(agents.contains("`just ready`"), dev_tls, "{agents}");
        }
    }

    #[test]
    fn add_agents_refuses_to_overwrite_and_names_what_exists() {
        let dir = generated("persistence");
        std::fs::write(dir.path().join("CLAUDE.md"), "my own rules\n").unwrap();
        for dry_run in [true, false] {
            let err = add_agents_to(&dir, dry_run).unwrap_err().to_string();
            assert!(err.contains("CLAUDE.md already exists"), "{err}");
            assert!(!err.contains("AGENTS.md"), "{err}");
        }
        assert!(!dir.path().join("AGENTS.md").exists(), "nothing written");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(),
            "my own rules\n"
        );

        std::fs::write(dir.path().join("AGENTS.md"), "mine too\n").unwrap();
        let err = add_agents_to(&dir, false).unwrap_err().to_string();
        assert!(
            err.contains("AGENTS.md and CLAUDE.md already exist"),
            "{err}"
        );
    }

    #[test]
    fn the_features_of_a_project_are_read_from_its_jenny_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname = \"x\"\n\n[dependencies]\n\
             jenny = { version = \"0.1\", features = [\"server\", \"graph\", \"telemetry-otlp\", \"swagger-ui\"] }\n\
             other = { version = \"1\", features = [\"grpc\"] }\n",
        )
        .unwrap();
        let features = features_from(&manifest).unwrap();
        for on in ["graph", "persistence", "telemetry", "swagger-ui"] {
            assert!(features.has(on), "{on}");
        }
        for off in ["grpc", "messaging", "security", "openapi"] {
            assert!(!features.has(off), "{off}");
        }
    }

    #[test]
    fn the_package_name_is_read_out_of_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname = \"my-notes\"\nversion = \"0.1.0\"\n\n[dependencies]\nname = \"nope\"\n",
        )
        .unwrap();

        let project = project_name_from(&manifest).unwrap();
        assert_eq!(project.kebab, "my-notes");
        assert_eq!(project.snake, "my_notes");
    }

    #[test]
    fn a_manifest_without_a_name_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        std::fs::write(&manifest, "[package]\nversion = \"0.1.0\"\n").unwrap();
        assert!(project_name_from(&manifest).is_err());
    }
}
