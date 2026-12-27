//! Task 5.3: checks that the README points at things that exist.
//!
//! The README names source files, test files and crates so a reader can go
//! and look. Those names rot quietly: a file gets renamed and the README still
//! points at the old one. This test fails instead.
//!
//! The Rust example in the README is checked separately, as a doctest (see
//! `ReadmeDoctests` in `src/lib.rs`).

use std::fs;
use std::path::{Path, PathBuf};

/// The workspace root: two levels up from this crate (`crates/storage`).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn readme() -> String {
    fs::read_to_string(repo_root().join("README.md")).unwrap()
}

/// Every `inline code` span in the README, in order.
fn code_spans(text: &str) -> Vec<&str> {
    // Splitting on backticks puts code at the odd positions. Fenced blocks
    // (```) only add empty spans, which nothing below matches.
    text.split('`').skip(1).step_by(2).collect()
}

#[test]
fn every_path_the_readme_names_exists() {
    let text = readme();
    let paths: Vec<&str> = code_spans(&text)
        .into_iter()
        .filter(|span| span.starts_with("crates/") || span.starts_with("docs/"))
        .collect();
    // If the filter matched nothing, the test would pass while checking
    // nothing, for example after the README switched to a different style.
    assert!(paths.len() >= 10, "found only {} paths", paths.len());

    let missing: Vec<&str> = paths
        .into_iter()
        .filter(|path| !repo_root().join(path).exists())
        .collect();
    assert!(
        missing.is_empty(),
        "README names missing paths: {missing:?}"
    );
}

#[test]
fn every_crate_the_readme_runs_exists() {
    let text = readme();
    // `-p <name>` in the commands, e.g. `cargo run -p minidb-cli`.
    let crates: Vec<&str> = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[0] == "-p")
        // Inline commands end in a backtick (`cargo test -p minidb-storage`).
        .map(|pair| pair[1].trim_end_matches('`'))
        .collect();
    assert!(crates.len() >= 3, "found only {} crates", crates.len());

    let members = fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    for name in crates {
        // Each crate's directory is its name without the `minidb-` prefix.
        let dir = name.strip_prefix("minidb-").unwrap_or(name);
        let manifest = repo_root().join("crates").join(dir).join("Cargo.toml");
        let manifest = fs::read_to_string(&manifest).unwrap_or_else(|_| {
            panic!("README runs `-p {name}`, but crates/{dir} has no Cargo.toml")
        });
        assert!(
            manifest.contains(&format!("name = \"{name}\"")),
            "crates/{dir} is not named {name}"
        );
        assert!(
            members.contains(&format!("\"crates/{dir}\"")),
            "crates/{dir} is not a workspace member"
        );
    }
}

#[test]
fn the_readme_example_is_compiled_as_a_doctest() {
    // The doctest only exists if the block is tagged as Rust, and an untagged
    // block would be compiled as Rust too (and fail). So: exactly one Rust
    // block, and every other block says what it is.
    let text = readme();
    let fences: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("```"))
        .step_by(2) // opening fences only
        .collect();
    let rust = fences.iter().filter(|f| f.starts_with("```rust")).count();
    assert_eq!(rust, 1, "expected one Rust example, fences: {fences:?}");
    assert!(
        fences.iter().all(|f| f.len() > 3),
        "an untagged block would be compiled as Rust: {fences:?}"
    );
}
