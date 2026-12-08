//! Every workspace crate ships a README to crates.io: its manifest names one with
//! `readme`, and the file is there. Without the key, crates.io shows an empty page.

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The quoted entries of `[workspace] members = [ … ]` in the root manifest.
fn members(manifest: &str) -> Vec<String> {
    let start = manifest
        .find("members = [")
        .expect("the root Cargo.toml lists its members");
    let list = &manifest[start + "members = [".len()..];
    let list = &list[..list.find(']').expect("the members list is closed")];
    list.split(',')
        .map(|entry| entry.trim().trim_matches('"').to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// The value of `readme = "…"` in a manifest's `[package]` table, if any.
fn readme(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package && let Some(value) = line.strip_prefix("readme") {
            let value = value.trim_start().strip_prefix('=')?.trim();
            return Some(value.trim_matches('"').to_owned());
        }
    }
    None
}

#[test]
fn every_workspace_crate_names_a_readme_that_exists() {
    let root = workspace_root();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("the root Cargo.toml");
    let members = members(&manifest);
    assert!(
        members.len() > 1,
        "no workspace members found in the root Cargo.toml"
    );

    let mut missing = Vec::new();
    for member in &members {
        let dir = root.join(member);
        let manifest = fs::read_to_string(dir.join("Cargo.toml"))
            .unwrap_or_else(|error| panic!("{member}/Cargo.toml: {error}"));
        match readme(&manifest) {
            None => missing.push(format!("{member}: no `readme` key in [package]")),
            Some(path) if !dir.join(&path).is_file() => {
                missing.push(format!("{member}: `readme = \"{path}\"` does not exist"))
            }
            Some(_) => {}
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}
