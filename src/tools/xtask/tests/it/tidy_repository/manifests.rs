use std::collections::{BTreeMap, BTreeSet};

use crate::repo::Repo;
use crate::{Result, markdown};

const RULES_PATH: &str = "src/tools/xtask/tests/it/tidy_repository/manifests.rs";

const CRATES: &str = "src/";

const LIBS: &str = "src/libs/";

const PROVIDERS: &str = "src/providers/";

const HOSTS: &str = "src/hosts/";

const PROVIDER_USERS: [&str; 4] = ["config", "controller-host", "pumpkin", "reap"];

const PROVIDER_CRATES: [&[&str]; 1] = [&["ec2", "ec2-boot"]];

const DEPLOYED: [(&str, &[&str]); 2] = [
    ("aws-host", &["ec2", "modal"]),
    ("containerd-host", &["containerd-provider"]),
];

const HOST_USERS: [&str; 3] = ["controller", "controller-host", "pumpkin"];

const SECTIONS: [&str; 3] = ["dependencies", "build-dependencies", "dev-dependencies"];

const REQUIRED: [&[&str]; 3] = [
    &["package", "description"],
    &["package", "edition", "workspace"],
    &["lints", "workspace"],
];

const SHAPE: &str = "its `name`, a one-line `description` of its purpose, \
                     `edition.workspace = true` and `build` script, `test = false` and \
                     `doctest = false` for its targets, its dependencies as `x.workspace = true`, \
                     one line each, and `[lints] workspace = true`";

struct Dependency<'a> {
    manifest: &'a str,
    package: &'a str,
    on: &'a str,
    at: &'a str,
    dev: bool,
}

pub(super) fn check(repo: &Repo<'_>, files: &[String]) -> Result<Vec<String>> {
    let mut problems = BTreeSet::new();
    let mut manifests = Vec::new();
    for path in files.iter().filter(|path| manifest_dir(path).is_some()) {
        let text = repo.read(path)?;
        let table: toml::Table = toml::from_str(&text)
            .map_err(|error| format!("{path} isn't a manifest cargo reads: {error}"))?;
        let differences = differences(&text, &table);
        if path.starts_with(CRATES) && !differences.is_empty() {
            problems.insert(format!(
                "{path}: the manifest differs at {} from a crate's, which holds only {SHAPE}, as \
                 nothing is published and the root's `[workspace.dependencies]` declares each \
                 dependency: write the manifest in that shape",
                listed(&differences)
            ));
        }
        let published = published(&table);
        if path == "Cargo.toml" && !published.is_empty() {
            problems.insert(format!(
                "{path}: the root manifest differs at {}: its `[workspace.package]` holds only \
                 `edition`, and its `[workspace.dependencies]` give each crate of the workspace a \
                 path and no version, as nothing is published: remove them",
                listed(&published)
            ));
        }
        manifests.push((path.as_str(), table));
    }
    let users = listed(&PROVIDER_USERS.map(|name| format!("`{name}`")));
    let host_users = listed(&HOST_USERS.map(|name| format!("`{name}`")));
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
        let deploys =
            (DEPLOYED.iter()).any(|(host, providers)| *host == package && providers.contains(&on));
        if at.starts_with(PROVIDERS) && !PROVIDER_USERS.contains(&package) && !own && !deploys {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, a provider's crate under \
                 `{PROVIDERS}`, but only that provider's own crates, the hosts that deploy it and \
                 {users} may depend on it, so that the rest of the workspace knows providers only \
                 through `provider::Provider`: move the code that needs `{on}` into one of those, \
                 or what it needs into a crate under `src/app/`, or, if both are one provider's \
                 crates or a host deploys that provider, list them together in {RULES_PATH}"
            ));
        }
        if at.starts_with(HOSTS) && !HOST_USERS.contains(&package) {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, a host's crate under `{HOSTS}`, but \
                 only {host_users} may depend on it, so that each host's code stays in its own \
                 crate: move the code that needs `{on}` into one of those, or what it needs into \
                 a crate under `src/app/`"
            ));
        }
        if manifest.starts_with(LIBS) && !at.starts_with(LIBS) && !dev {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, but a crate under `{LIBS}` depends on \
                 no crate outside it, so that any crate of the workspace can use it: move the code \
                 that needs `{on}` out of `{package}`, or, if only its tests need it, list it \
                 under `[dev-dependencies]`"
            ));
        }
    }
    Ok(problems.into_iter().collect())
}

fn listed(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [item] => item.clone(),
        [others @ .., last] => format!("{} and {last}", others.join(", ")),
    }
}

fn differences(text: &str, table: &toml::Table) -> Vec<String> {
    if !table.contains_key("package") {
        return Vec::new();
    }
    let mut leaves = Vec::new();
    for (key, value) in table {
        leaves_of(&[key.as_str()], value, &mut leaves);
    }
    let missing = (REQUIRED.into_iter())
        .filter(|required| !leaves.iter().any(|(key, _)| key == required))
        .map(|required| format!("`{}`", required.join(".")));
    let mut found: Vec<String> = (leaves.iter())
        .filter(|(key, value)| !fits(key, value))
        .map(|(key, _)| format!("`{}`", key.join(".")))
        .chain(missing)
        .collect();
    for (number, line) in text.lines().enumerate() {
        let entry = line.starts_with(|c: char| c.is_ascii_alphanumeric());
        if !(line.is_empty() || header(line) || entry) || commented(line) {
            found.push(format!("line {}", number + 1));
        }
    }
    found
}

fn header(line: &str) -> bool {
    let sections = SECTIONS.iter().map(|section| format!("[{section}]"));
    let inner = ["[package]", "[lib]", "[[bin]]", "[lints]"].map(str::to_owned);
    let platform = line.starts_with("[target.")
        && SECTIONS
            .iter()
            .any(|section| line.ends_with(&format!(".{section}]")));
    platform
        || inner
            .into_iter()
            .chain(sections)
            .any(|header| line == header)
}

fn commented(line: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for c in line.chars() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return true,
            _ => {}
        }
    }
    false
}

fn published(table: &toml::Table) -> Vec<String> {
    let workspace = |key: &str| {
        let table = table
            .get("workspace")
            .and_then(|workspace| workspace.get(key));
        table.and_then(toml::Value::as_table).into_iter().flatten()
    };
    let package = (workspace("package"))
        .filter(|(key, _)| *key != "edition")
        .map(|(key, _)| format!("`workspace.package.{key}`"));
    let versions = (workspace("dependencies"))
        .filter(|(_, entry)| entry.get("path").is_some() && entry.get("version").is_some())
        .map(|(name, _)| format!("`workspace.dependencies.{name}.version`"));
    package.chain(versions).collect()
}

fn leaves_of<'a>(
    key: &[&'a str],
    value: &'a toml::Value,
    leaves: &mut Vec<(Vec<&'a str>, &'a toml::Value)>,
) {
    let tables: Vec<&toml::Table> = match value {
        toml::Value::Table(table) if !table.is_empty() => vec![table],
        toml::Value::Array(items)
            if !items.is_empty() && items.iter().all(toml::Value::is_table) =>
        {
            items.iter().filter_map(toml::Value::as_table).collect()
        }
        _ => {
            leaves.push((key.to_vec(), value));
            return;
        }
    };
    for (part, value) in tables.into_iter().flatten() {
        leaves_of(&[key, &[part.as_str()]].concat(), value, leaves);
    }
}

fn fits(key: &[&str], value: &toml::Value) -> bool {
    let is = |expected: bool| value.as_bool() == Some(expected);
    match *key {
        ["package", "name" | "build"] | ["bin", "name"] => value.is_str(),
        ["package", "description"] => value
            .as_str()
            .is_some_and(|text| !text.is_empty() && !text.contains('\n')),
        ["package", "edition", "workspace"] | ["lints", "workspace"] => is(true),
        ["lib", "test" | "doctest"] | ["bin", "test"] => is(false),
        ["target", _, section, _, field] | [section, _, field] if SECTIONS.contains(&section) => {
            match field {
                "workspace" => is(true),
                "features" => value.is_array(),
                _ => false,
            }
        }
        _ => false,
    }
}

fn manifest_dir(path: &str) -> Option<&str> {
    let dir = path.strip_suffix("Cargo.toml")?;
    (dir.is_empty() || dir.ends_with('/')).then(|| dir.trim_end_matches('/'))
}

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
                    let dir = path(key, entry, inherited);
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

fn path(key: &str, entry: &toml::Value, inherited: Option<&toml::Table>) -> Option<String> {
    if !entry.get("workspace")?.as_bool()? {
        return None;
    }
    markdown::resolved("Cargo.toml", inherited?.get(key)?.get("path")?.as_str()?)
}
