//! The committed `.proto` of a new gRPC project, and `cargo jenny proto`.
//!
//! A new project's file is written as the contract test would render it, so `cargo
//! test` passes from the start; from then on the project's own test, through `cargo
//! jenny proto`, is what writes and checks it (ADR-021). The text below mirrors the
//! doc comments and fields of `templates/resource/rest.rs.tmpl` and `grpc.rs.tmpl`:
//! change them together, and `just test-cli-features` says when they drift.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::names::ResourceNames;

/// A message: its name, doc lines and fields `(doc, declaration)`.
struct Message {
    name: String,
    doc: Vec<String>,
    fields: Vec<(Option<String>, String)>,
}

fn field(declaration: &str, name: &str, number: u32) -> (Option<String>, String) {
    (
        None,
        format!("{declaration} {name} = {number} [json_name = \"{name}\"];"),
    )
}

/// The `.proto` `ProtoContract::render` writes for a new project's starter resource.
pub fn starter(package: &str, resource: &ResourceNames) -> String {
    let (snake, pascal, plural) = (&resource.snake, &resource.pascal, &resource.plural);
    // `a`/`an`, as the templates' `resource_a` and `resource_a_capital`.
    let a = resource.article();
    let a_capital = if a == "an" { "An" } else { "A" };
    let lines = |text: &[&str]| text.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut messages = vec![
        Message {
            name: format!("{pascal}Request"),
            doc: vec![
                format!("{a_capital} {snake} to create or replace."),
                String::new(),
                "An adapter's type, never the domain's: it converts into a command, and whichever"
                    .into(),
                "protocol it arrived by is forgotten there.".into(),
                String::new(),
                "`#[derive(Dto)]` turns these attributes into a `Validate` impl and, with the"
                    .into(),
                "`openapi` feature, the matching schema. One place to change a bound, and the"
                    .into(),
                "documentation cannot drift from what the code enforces.".into(),
            ],
            fields: vec![field("string", "name", 1)],
        },
        Message {
            name: format!("{pascal}Response"),
            doc: lines(&["What this protocol returns."]),
            fields: vec![
                field("string", "id", 1),
                field("string", "name", 2),
                field("bool", "archived", 3),
            ],
        },
        Message {
            name: format!("{pascal}List"),
            doc: vec![
                format!(
                    "A page of {plural}: an object rather than a bare array, so it can grow fields"
                ),
                "(and be a protobuf message, which cannot be an array).".into(),
            ],
            fields: vec![field(&format!("repeated {pascal}Response"), "items", 1)],
        },
        Message {
            name: format!("{pascal}Created"),
            doc: vec![format!("The id of {a} {snake} just created.")],
            fields: vec![field("string", "id", 1)],
        },
        Message {
            name: format!("{pascal}Ref"),
            doc: vec![format!("Which {snake}.")],
            fields: vec![field("string", "id", 1)],
        },
        Message {
            name: format!("Versioned{pascal}"),
            doc: vec![format!(
                "{a_capital} {snake}, with the version a `Rename` names as `expected_version`."
            )],
            fields: vec![
                field(&format!("{pascal}Response"), snake, 1),
                field("uint64", "version", 2),
            ],
        },
        Message {
            name: format!("Rename{pascal}Request"),
            doc: vec![
                format!(
                    "A new name, written only while the {snake} is still at `expected_version`"
                ),
                "when that is set.".into(),
            ],
            fields: vec![
                field("string", "id", 1),
                field("string", "name", 2),
                (
                    Some(
                        "The version `Get` returned; left out, the rename is unconditional.".into(),
                    ),
                    field("optional uint64", "expected_version", 3).1,
                ),
            ],
        },
        Message {
            name: format!("{pascal}Listing"),
            doc: vec![
                format!("A page of {plural}, in REST's syntax: `sort` like `-name`, `filter` like"),
                "`name:begins:f`; 0 leaves `page` and `page_size` at their defaults.".into(),
            ],
            fields: vec![
                field("uint32", "page", 1),
                field("uint32", "page_size", 2),
                field("repeated string", "sort", 3),
                field("repeated string", "filter", 4),
            ],
        },
    ];
    messages.sort_by(|a, b| a.name.cmp(&b.name));

    let comment = |out: &mut String, indent: &str, line: &str| {
        if line.is_empty() {
            out.push_str(&format!("{indent}//\n"));
        } else {
            out.push_str(&format!("{indent}// {line}\n"));
        }
    };
    let mut out = String::from(
        "// Rendered by jenny's ProtoContract from the Dto derives. Do not edit:\n\
         // change the Rust types, then rerun the contract test with UPDATE_PROTO=1.\n\
         syntax = \"proto3\";\n\n",
    );
    out.push_str(&format!("package {package};\n"));
    for message in &messages {
        out.push('\n');
        for line in &message.doc {
            comment(&mut out, "", line);
        }
        out.push_str(&format!("message {} {{\n", message.name));
        for (doc, declaration) in &message.fields {
            if let Some(doc) = doc {
                comment(&mut out, "  ", doc);
            }
            out.push_str(&format!("  {declaration}\n"));
        }
        out.push_str("}\n");
    }
    out.push('\n');
    comment(
        &mut out,
        "",
        &format!("Create, read, rename and list {plural}."),
    );
    out.push_str(&format!("service {pascal}s {{\n"));
    for (method, input, output) in [
        (
            "Create",
            format!("{pascal}Request"),
            format!("{pascal}Created"),
        ),
        ("Get", format!("{pascal}Ref"), format!("Versioned{pascal}")),
        ("List", format!("{pascal}Listing"), format!("{pascal}List")),
        (
            "Rename",
            format!("Rename{pascal}Request"),
            format!("Versioned{pascal}"),
        ),
    ] {
        out.push_str(&format!("  rpc {method}({input}) returns ({output});\n"));
    }
    out.push_str("}\n");
    out
}

/// `cargo jenny proto`: run the project's contract test, writing the `.proto` (or, with
/// `check`, only comparing it). The exit status is the test's.
pub fn run(root: &Path, check: bool) -> Result<()> {
    if !root.join("tests/contract_test.rs").exists() {
        bail!(
            "{} has no tests/contract_test.rs: `cargo jenny proto` runs the contract test a \
             project generated with `--features grpc` has",
            root.display()
        );
    }
    let status = command(root, check)
        .status()
        .context("running the contract test with cargo")?;
    if !status.success() {
        if check {
            bail!(
                "the committed .proto is stale or the change would break clients (see above); \
                 run `cargo jenny proto` to write it after a deliberate change"
            );
        }
        bail!("the contract test failed (see above)");
    }
    if check {
        println!("The committed .proto is current.");
    } else {
        println!("Wrote the .proto under {}/proto/", root.display());
    }
    Ok(())
}

/// The cargo invocation `run` makes.
fn command(root: &Path, check: bool) -> Command {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(root)
        .args(["test", "--test", "contract_test", "--", "--exact"])
        .arg("the_committed_contract_is_current");
    if check {
        command.env_remove("UPDATE_PROTO");
    } else {
        command.env("UPDATE_PROTO", "1");
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_starter_contract_sorts_like_render_whatever_the_resource() {
        let rose = starter("shop.v1", &ResourceNames::parse("rose").unwrap());
        let names: Vec<&str> = rose
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .collect();
        assert_eq!(
            names,
            [
                "RenameRoseRequest {",
                "RoseCreated {",
                "RoseList {",
                "RoseListing {",
                "RoseRef {",
                "RoseRequest {",
                "RoseResponse {",
                "VersionedRose {"
            ]
        );
        assert!(rose.starts_with("// Rendered by jenny's ProtoContract"));
        assert!(rose.contains("package shop.v1;\n"));
        assert!(rose.ends_with(
            "// Create, read, rename and list roses.\nservice Roses {\n  \
             rpc Create(RoseRequest) returns (RoseCreated);\n  \
             rpc Get(RoseRef) returns (VersionedRose);\n  \
             rpc List(RoseListing) returns (RoseList);\n  \
             rpc Rename(RenameRoseRequest) returns (VersionedRose);\n}\n"
        ));
    }

    #[test]
    fn proto_writes_and_check_only_compares() {
        let write = command(Path::new("svc"), false);
        let check = command(Path::new("svc"), true);
        let args = |command: &Command| {
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args(&write),
            [
                "test",
                "--test",
                "contract_test",
                "--",
                "--exact",
                "the_committed_contract_is_current"
            ]
        );
        assert_eq!(args(&check), args(&write));
        let update = |command: &Command| {
            command
                .get_envs()
                .find(|(key, _)| *key == "UPDATE_PROTO")
                .map(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
        };
        assert_eq!(update(&write), Some(Some("1".to_string())));
        assert_eq!(
            update(&check),
            Some(None),
            "removed, so a shell's value cannot write"
        );
        assert!(run(Path::new("/nonexistent"), true).is_err());
    }
}
