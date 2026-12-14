//! Keeps the fuzz targets in step (ADR-036): every function in ADR-036's table exists in
//! its crate's `fuzzing` module and has a libFuzzer target in `fuzz/` that calls it, and
//! nothing else does. A new `fuzzing` function without a row and a target fails here, and
//! so does a target or a row naming a function that is gone.
//!
//! It reads the repository's files, so it runs from a checkout only; the published crate
//! has no `fuzz/` and no ADRs, and skips it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// `pub fn`s in a `fuzzing` module that return nothing but are no target: oracles the
/// targets share.
const HELPERS: [&str; 4] = [
    // What every listing target checks of a parse.
    "jenny-core fuzzing::criteria::check",
    // A refusal is a `400`.
    "jenny-core fuzzing::assert_refused_as_invalid",
    // The store key rules, which the member targets restate.
    "jenny-core fuzzing::member::assert_store_key",
    // Never a 5xx.
    "jenny-rest fuzzing::assert_client_status",
];

/// A target: its crate, its path in the `fuzzing` module, and its function.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    krate: String,
    module: Vec<String>,
    function: String,
}

impl Target {
    /// `fuzz/fuzz_targets/<name>.rs`: the crate without `jenny-`, the module path and
    /// the function, joined by `_`.
    fn name(&self) -> String {
        let mut parts = vec![self.krate.trim_start_matches("jenny-").to_string()];
        parts.extend(self.module.iter().cloned());
        parts.push(self.function.clone());
        parts.join("_")
    }

    /// How a target calls it: `jenny_core::fuzzing::criteria::from_query(`.
    fn call(&self) -> String {
        let mut path = vec![self.krate.replace('-', "_"), "fuzzing".to_string()];
        path.extend(self.module.iter().cloned());
        path.push(self.function.clone());
        format!("{}(", path.join("::"))
    }

    /// `jenny-core fuzzing::criteria::from_query`, as `HELPERS` names one.
    fn label(&self) -> String {
        let mut path = vec!["fuzzing".to_string()];
        path.extend(self.module.iter().cloned());
        path.push(self.function.clone());
        format!("{} {}", self.krate, path.join("::"))
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The functions ADR-036's table lists: in a row, the first one by its path in the
/// `fuzzing` module, any further ones by name, in the same module.
fn table() -> BTreeSet<Target> {
    let adr = fs::read_to_string(root().join("docs/adr/ADR-036-fuzzing.md")).expect("ADR-036");
    let mut targets = BTreeSet::new();
    for row in adr.lines().filter(|line| line.starts_with("| `jenny-")) {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let krate = ticked(cells[1])[0].to_string();
        let mut module = Vec::new();
        for (i, name) in ticked(cells[2]).into_iter().enumerate() {
            let mut path: Vec<String> = name.split("::").map(str::to_string).collect();
            if i == 0 {
                assert_eq!(path.remove(0), "fuzzing", "`{name}` in ADR-036's table");
                module = path[..path.len() - 1].to_vec();
            }
            let function = path.pop().expect("a function");
            targets.insert(Target {
                krate: krate.clone(),
                module: module.clone(),
                function,
            });
        }
    }
    assert!(
        targets.len() > 20,
        "ADR-036's table was not read: {targets:?}"
    );
    targets
}

/// The `backticked` parts of a cell.
fn ticked(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

/// The source of `fuzzing::<module>` in `krate`.
fn source(krate: &str, module: &[String]) -> Option<String> {
    let src = root().join("crates").join(krate).join("src");
    let candidates = match module {
        [] => vec![src.join("fuzzing.rs"), src.join("fuzzing/mod.rs")],
        _ => {
            let path = module.join("/");
            vec![
                src.join(format!("fuzzing/{path}.rs")),
                src.join(format!("fuzzing/{path}/mod.rs")),
            ]
        }
    };
    candidates
        .into_iter()
        .find_map(|path| fs::read_to_string(path).ok())
}

/// The top-level `pub fn`s (and `pub async fn`s) of `source` that return nothing,
/// outside `#[cfg(test)]` items. A target is a plain synchronous function (ADR-036), so an
/// async one is reported too, to be noticed.
fn unit_functions(source: &str) -> Vec<String> {
    let mut functions = Vec::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        if line == "#[cfg(test)]" {
            // The item that follows, up to its closing brace at the start of a line.
            for line in lines.by_ref() {
                if line == "}" {
                    break;
                }
            }
            continue;
        }
        let Some(rest) = line
            .strip_prefix("pub fn ")
            .or_else(|| line.strip_prefix("pub async fn "))
        else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let mut signature = line.to_string();
        let mut next = lines.clone();
        while !signature.trim_end().ends_with('{') {
            match next.next() {
                Some(line) => signature.push_str(line),
                None => break,
            }
        }
        if !signature.contains("->") {
            functions.push(name);
        }
    }
    functions
}

/// Every crate in `crates/`.
fn crates() -> Vec<String> {
    let mut crates: Vec<String> = fs::read_dir(root().join("crates"))
        .expect("crates/")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    crates.sort();
    crates
}

/// Every `fuzzing` module file of a crate, with its module path, nested directories
/// included.
fn modules(krate: &str) -> Vec<(Vec<String>, String)> {
    fn walk(dir: &Path, at: &[String], found: &mut Vec<(Vec<String>, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("an entry").path();
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let mut module = at.to_vec();
            if path.is_dir() {
                module.push(stem);
                walk(&path, &module, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                if stem != "mod" {
                    module.push(stem);
                }
                found.push((module, fs::read_to_string(&path).expect("a module")));
            }
        }
    }
    let src = root().join("crates").join(krate).join("src");
    let mut found = Vec::new();
    if let Ok(text) = fs::read_to_string(src.join("fuzzing.rs")) {
        found.push((vec![], text));
    }
    walk(&src.join("fuzzing"), &[], &mut found);
    found
}

#[test]
fn every_fuzzing_function_has_a_fuzz_target_and_every_target_a_function() {
    let fuzz = root().join("fuzz");
    if !fuzz.is_dir() {
        eprintln!("skipping: no fuzz/ beside the crates (not a checkout)");
        return;
    }
    let targets = table();
    let manifest = fs::read_to_string(fuzz.join("Cargo.toml")).expect("fuzz/Cargo.toml");
    let mut problems = Vec::new();

    for target in &targets {
        let name = target.name();
        match source(&target.krate, &target.module) {
            Some(text) if text.contains(&format!("pub fn {}(", target.function)) => {}
            Some(_) => problems.push(format!(
                "ADR-036 lists `{}`, which `{}` does not define",
                target.label(),
                target.krate
            )),
            None => problems.push(format!(
                "ADR-036 lists `{}`, whose module does not exist",
                target.label()
            )),
        }
        match fs::read_to_string(fuzz.join(format!("fuzz_targets/{name}.rs"))) {
            Ok(text) if text.contains(&target.call()) => {}
            Ok(_) => problems.push(format!(
                "fuzz/fuzz_targets/{name}.rs does not call `{}`",
                target.call()
            )),
            Err(_) => problems.push(format!(
                "`{}` has no fuzz target: add fuzz/fuzz_targets/{name}.rs",
                target.label()
            )),
        }
        if !manifest.contains(&format!("name = \"{name}\"")) {
            problems.push(format!("fuzz/Cargo.toml has no [[bin]] `{name}`"));
        }
    }

    let names: BTreeSet<String> = targets.iter().map(Target::name).collect();
    for entry in fs::read_dir(fuzz.join("fuzz_targets")).expect("fuzz/fuzz_targets") {
        let path = entry.expect("an entry").path();
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        if !names.contains(&stem) {
            problems.push(format!(
                "fuzz/fuzz_targets/{stem}.rs names no function in ADR-036's table"
            ));
        }
    }
    for line in manifest.lines() {
        if let Some(name) = line
            .strip_prefix("name = \"")
            .and_then(|rest| rest.strip_suffix('"'))
            && name != "jenny-fuzz"
            && !names.contains(name)
        {
            problems.push(format!(
                "fuzz/Cargo.toml's [[bin]] `{name}` names no function in ADR-036's table"
            ));
        }
    }

    // Every crate, so a new crate's `fuzzing` module without a row is caught too.
    for krate in crates() {
        for (module, text) in modules(&krate) {
            for function in unit_functions(&text) {
                let found = Target {
                    krate: krate.clone(),
                    module: module.clone(),
                    function,
                };
                if !targets.contains(&found) && !HELPERS.contains(&found.label().as_str()) {
                    problems.push(format!(
                        "`{}` is in no row of ADR-036's table: a target needs a row and a \
                         fuzz target, a shared oracle a place in this test's HELPERS",
                        found.label()
                    ));
                }
            }
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_reader_finds_targets_and_skips_test_items() {
    let source = "\
pub fn target(input: &str) {
}

pub fn oracle(
    input: &str,
) -> bool {
    true
}

#[cfg(test)]
mod tests {
    pub fn inside() {}
}

pub fn long(
    a: &str,
    b: &str,
) {
}

pub async fn later(input: &str) {
}
";
    assert_eq!(unit_functions(source), ["target", "long", "later"]);
    assert_eq!(
        ticked("`fuzzing::criteria::from_query`, `from_params`"),
        ["fuzzing::criteria::from_query", "from_params"]
    );
}
