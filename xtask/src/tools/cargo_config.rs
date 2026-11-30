//! The Cargo config that reaches a static build from outside the checkout.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::Result;

/// Tables that change how Cargo fetches crates or what it prints, never what it builds.
const NEUTRAL_TABLES: &[&str] = &[
    "alias",
    "cargo-new",
    "credential-alias",
    "doc",
    "future-incompat-report",
    "gc",
    "http",
    "install",
    "net",
    "registries",
    "registry",
    "term",
];

/// Fails if a config file outside `checkout` sets something that could change a static build.
///
/// Stable Cargo reads the config in its working directory, in each directory above it, and in its
/// home, and cannot skip them. A deeper file's string, number or boolean overrides the same key
/// above it, but arrays are joined, so a scalar that the checkout's own config sets cannot leak in:
/// <https://doc.rust-lang.org/cargo/reference/config.html#hierarchical-structure>.
pub(crate) fn check(checkout: &Path, cargo_home: &Path) -> Result<()> {
    let own = checkout.join(".cargo/config.toml");
    let overridden: BTreeSet<String> = match fs::exists(&own) {
        Ok(true) => scalars(&parsed(&own)?),
        Ok(false) => BTreeSet::new(),
        Err(error) => return Err(format!("reading {} failed: {error}", own.display()).into()),
    };
    let dirs = checkout.ancestors().map(|dir| dir.join(".cargo"));
    let files: BTreeSet<PathBuf> = dirs
        .chain([cargo_home.to_owned()])
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")])
        .filter(|file| *file != own && file.is_file())
        .collect();
    let mut problems = Vec::new();
    for file in files {
        let mut keys = Vec::new();
        leaves("", &parsed(&file)?, &mut keys);
        for (key, array) in keys {
            let table = key.split('.').next().unwrap_or_default();
            let neutral = NEUTRAL_TABLES.contains(&table) || key == "build.jobs";
            if !neutral && (array || !overridden.contains(&key)) {
                problems.push(format!("{}: {key}", file.display()));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Cargo config outside the checkout could change the static binaries, so remove these \
         settings or move their files: {}",
        problems.join(", ")
    )
    .into())
}

fn parsed(file: &Path) -> Result<toml::Table> {
    let text = fs::read_to_string(file)
        .map_err(|error| format!("reading {} failed: {error}", file.display()))?;
    toml::from_str(&text)
        .map_err(|error| format!("parsing {} failed: {error}", file.display()).into())
}

/// The dotted keys of `table`'s values that are not tables, each with whether it is an array.
fn leaves(prefix: &str, table: &toml::Table, keys: &mut Vec<(String, bool)>) {
    for (name, value) in table {
        let key = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        match value {
            toml::Value::Table(table) => leaves(&key, table, keys),
            value => keys.push((key, value.is_array())),
        }
    }
}

fn scalars(table: &toml::Table) -> BTreeSet<String> {
    let mut keys = Vec::new();
    leaves("", table, &mut keys);
    keys.into_iter()
        .filter_map(|(key, array)| (!array).then_some(key))
        .collect()
}
