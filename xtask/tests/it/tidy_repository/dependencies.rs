//! The checks of which crates of the workspace each crate depends on, as its `Cargo.toml` says.
//! A dependency is a crate of the workspace when its path, its own or the one it inherits from
//! `[workspace.dependencies]`, is where a listed manifest declares a package.

use std::collections::{BTreeMap, BTreeSet};

use crate::repo::Repo;
use crate::{Result, markdown};

const RULES_PATH: &str = "xtask/tests/it/tidy_repository/dependencies.rs";

/// Where each provider's crates are.
const PROVIDERS: &str = "providers/";

const PROVIDER_USERS: [&str; 5] = ["config", "controller-host", "iam", "pumpkin", "reap"];

/// The crates of each provider that has more than one, which may depend on each other.
const PROVIDER_CRATES: [&[&str]; 1] = [&["ec2", "ec2-boot"]];

const BASE: [&str; 4] = ["aws", "http-client", "stdx", "tls"];

const SECTIONS: [&str; 3] = ["dependencies", "build-dependencies", "dev-dependencies"];

/// A crate of the workspace that a manifest's package depends on.
struct Dependency<'a> {
    manifest: &'a str,
    package: &'a str,
    on: &'a str,
    /// The directory of `on`.
    at: &'a str,
    /// Whether it is a dev-dependency, which only the package's tests, examples and benchmarks
    /// use.
    dev: bool,
}

pub(super) fn check(repo: &Repo<'_>, files: &[String]) -> Result<Vec<String>> {
    let mut manifests = Vec::new();
    for path in files.iter().filter(|path| manifest_dir(path).is_some()) {
        let table: toml::Table = toml::from_str(&repo.read(path)?)
            .map_err(|error| format!("{path} isn't a manifest cargo reads: {error}"))?;
        manifests.push((path.as_str(), table));
    }
    let [others @ .., last] = PROVIDER_USERS;
    let users = format!("`{}` and `{last}`", others.join("`, `"));
    let [others @ .., last] = BASE;
    let base = format!("`{}` and `{last}`", others.join("`, `"));
    let mut problems = BTreeSet::new();
    for Dependency {
        manifest,
        package,
        on,
        at,
        dev,
    } in dependencies(&manifests)
    {
        let own = (PROVIDER_CRATES.iter())
            .any(|crates| crates.contains(&package) && crates.contains(&on));
        if at.starts_with(PROVIDERS) && !PROVIDER_USERS.contains(&package) && !own {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, a provider's crate under \
                 `{PROVIDERS}`, but only that provider's own crates and {users} may depend on it, \
                 so that the rest of the workspace knows providers only through \
                 `provider::Provider`: move the code that needs `{on}` into one of those, or what \
                 it needs into a crate under `crates/`, or, if both are one provider's crates, \
                 list them together in {RULES_PATH}"
            ));
        }
        if BASE.contains(&package) && !BASE.contains(&on) && !dev {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, but {base} depend only on each other \
                 within the workspace, so that any crate of the workspace can use them: move the \
                 code that needs `{on}` out of `{package}`, or, if only its tests need it, list it \
                 under `[dev-dependencies]`"
            ));
        }
    }
    Ok(problems.into_iter().collect())
}

/// The directory of the manifest at `path`, the empty path for the root's.
fn manifest_dir(path: &str) -> Option<&str> {
    let dir = path.strip_suffix("Cargo.toml")?;
    (dir.is_empty() || dir.ends_with('/')).then(|| dir.trim_end_matches('/'))
}

/// Each dependency of a package of `manifests`, each a path and its table, on a crate of the
/// workspace, in each section that names dependencies, for every platform.
fn dependencies<'a>(manifests: &'a [(&'a str, toml::Table)]) -> Vec<Dependency<'a>> {
    let name = |table: &'a toml::Table| table.get("package")?.get("name")?.as_str();
    let packages: BTreeMap<&str, &str> = (manifests.iter())
        .filter_map(|(path, table)| Some((manifest_dir(path)?, name(table)?)))
        .collect();
    let inherited = (manifests.iter())
        .find(|(path, _)| *path == "Cargo.toml")
        .and_then(|(_, table)| table.get("workspace")?.get("dependencies")?.as_table());
    let mut found = Vec::new();
    for (manifest, table) in manifests {
        let Some(package) = name(table) else {
            continue;
        };
        let platforms = (table.get("target").and_then(toml::Value::as_table))
            .into_iter()
            .flat_map(|targets| targets.values().filter_map(toml::Value::as_table));
        for table in [table].into_iter().chain(platforms) {
            for section in SECTIONS {
                let entries = table.get(section).and_then(toml::Value::as_table);
                for (key, entry) in entries.into_iter().flatten() {
                    let dir = path(manifest, key, entry, inherited);
                    let crate_at = dir.as_deref().and_then(|dir| packages.get_key_value(dir));
                    if let Some((&at, &on)) = crate_at {
                        found.push(Dependency {
                            manifest,
                            package,
                            on,
                            at,
                            dev: section == "dev-dependencies",
                        });
                    }
                }
            }
        }
    }
    found
}

/// The directory of the dependency `key` of the manifest at `manifest`: its `entry`'s path, or the
/// one it inherits from `inherited`, the root's `[workspace.dependencies]`.
fn path(
    manifest: &str,
    key: &str,
    entry: &toml::Value,
    inherited: Option<&toml::Table>,
) -> Option<String> {
    if let Some(path) = entry.get("path") {
        return markdown::resolved(manifest, path.as_str()?);
    }
    if entry.get("workspace")?.as_bool()? {
        let path = inherited?.get(key)?.get("path")?;
        return markdown::resolved("Cargo.toml", path.as_str()?);
    }
    None
}
