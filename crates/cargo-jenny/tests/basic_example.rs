//! `examples/basic` is what `cargo jenny new` generates with default features, and this
//! test keeps it so: it generates a default project into a temporary directory and
//! compares it with the example.
//!
//! `domain/`, `application/`, `adapter/` and `config.yaml` must match file for file and
//! byte for byte, with the differences listed in [`ALLOWED`] and nothing else. The
//! example is under the workspace's `cargo fmt --check`, so a default project's output
//! must also be rustfmt-clean. The generated `lib.rs`, `main.rs` and `tests/api_test.rs`
//! become the example's `main.rs` and `example_test.rs` by hand: an example is one
//! binary, so they are not compared.
//!
//! When this fails after a template change, regenerate the files into the example
//! (`cargo jenny new basic --path <dir>`, then copy `src/{domain,application,adapter}`
//! and `config.yaml`) and reapply the differences below.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The only differences the example may have, as `(file, generated, example)`: each
/// `generated` text is replaced by `example` in that generated file before comparing.
const ALLOWED: &[(&str, &str, &str)] = &[
    // The composition root of a generated project is its `lib.rs`; an example has no
    // library, so it is the example's `main.rs`.
    ("application/item.rs", "in `lib.rs`", "in `main.rs`"),
];

/// What is compared, relative to the generated project's root and to the example.
const COMPARED: &[(&str, &str)] = &[
    ("src/domain", "domain"),
    ("src/application", "application"),
    ("src/adapter", "adapter"),
    ("config.yaml", "config.yaml"),
];

/// Everything at the top of `examples/basic`, sorted.
const EXAMPLE_ROOT: &[&str] = &[
    // What the example shows and how to run it; every example has one. Upper case sorts
    // first.
    "README.md",
    "adapter",
    "application",
    "config.yaml",
    "domain",
    "example_test.rs",
    "main.rs",
];

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/basic")
}

/// Every file at or under `path`, keyed by `name` joined with its path below `path`.
fn files(path: &Path, name: &str, into: &mut BTreeMap<String, String>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let child = format!("{name}/{}", entry.file_name().to_string_lossy());
            files(&entry.path(), &child, into);
        }
    } else {
        let contents = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        into.insert(name.to_string(), contents);
    }
}

#[test]
fn the_basic_example_is_what_cargo_jenny_new_generates() {
    let workdir = tempfile::tempdir().unwrap();
    let generated_root = workdir.path().join("basic");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-jenny"))
        .args(["jenny", "new", "basic", "--path"])
        .arg(&generated_root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo jenny new failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut generated = BTreeMap::new();
    let mut expected = BTreeMap::new();
    for (from, to) in COMPARED {
        files(&generated_root.join(from), to, &mut generated);
        files(&example().join(to), to, &mut expected);
    }

    for (file, from, to) in ALLOWED {
        let contents = generated
            .get_mut(*file)
            .unwrap_or_else(|| panic!("{file} is no longer generated; update ALLOWED"));
        assert!(
            contents.contains(from),
            "{file} no longer contains {from:?}; update ALLOWED"
        );
        *contents = contents.replace(from, to);
    }

    let only_generated: Vec<_> = generated
        .keys()
        .filter(|p| !expected.contains_key(*p))
        .collect();
    let only_example: Vec<_> = expected
        .keys()
        .filter(|p| !generated.contains_key(*p))
        .collect();
    assert!(
        only_generated.is_empty() && only_example.is_empty(),
        "examples/basic must hold the files cargo jenny new generates, and no others\n\
         generated but not in the example: {only_generated:?}\n\
         in the example but not generated: {only_example:?}"
    );
    for (path, contents) in &generated {
        let example = &expected[path];
        if example != contents {
            let line = contents
                .lines()
                .zip(example.lines())
                .position(|(g, e)| g != e)
                .unwrap_or_else(|| contents.lines().count().min(example.lines().count()));
            let around = |text: &str| {
                text.lines()
                    .skip(line.saturating_sub(2))
                    .take(5)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            panic!(
                "examples/basic/{path} differs from what cargo jenny new generates, \
                 first at line {}\n--- generated\n{}\n--- example\n{}",
                line + 1,
                around(contents),
                around(example)
            );
        }
    }

    // Nothing else beside them: the example is the generated project, and its `main.rs`
    // and `example_test.rs` stand in for `lib.rs`, `main.rs` and `tests/api_test.rs`.
    let mut root: Vec<String> = std::fs::read_dir(example())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    root.sort();
    assert_eq!(
        root, EXAMPLE_ROOT,
        "examples/basic holds only the generated rings, config.yaml, main.rs, \
         example_test.rs and README.md"
    );
}
