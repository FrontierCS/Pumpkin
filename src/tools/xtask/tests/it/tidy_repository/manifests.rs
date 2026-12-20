use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::repo::Repo;
use crate::tidy::listed as files_of;
use crate::{Result, markdown};

const GUIDE: &str = "docs/dev/architecture.md";

const RULES_PATH: &str = "src/tools/xtask/tests/it/tidy_repository/manifests.rs";

const CRATES: &str = "src/";

const LIBS: &str = "src/libs/";

const PROVIDERS: &str = "src/providers/";

const HOSTS: &str = "src/hosts/";

const LAYOUT: [&str; 5] = [LIBS, PROVIDERS, HOSTS, "src/app/", "src/tools/"];

const LIBS_REASON: &str = "any crate of the workspace can use them";

const PROVIDERS_REASON: &str =
    "the rest of the workspace knows providers only through `provider::Provider`";

const HOSTS_REASON: &str = "each host's code stays in its own crate";

const PROVIDER_USERS: [&str; 4] = ["config", "controller-host", "pumpkin", "reap"];

const TESTER: &str = "xtask";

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
        let (text, table) = read(repo, path)?;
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
    let users = provider_users();
    let host_users = host_users();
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
        let user = PROVIDER_USERS.contains(&package) || (dev && package == TESTER);
        if at.starts_with(PROVIDERS) && !user && !own && !deploys {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, a provider's crate under \
                 `{PROVIDERS}`, but only that provider's own crates, the hosts that deploy it and \
                 {users} may depend on it, so that {PROVIDERS_REASON}: move the code that needs \
                 `{on}` into one of those, or what it needs into a crate under `src/app/`, or, if \
                 both are one provider's crates or a host deploys that provider, list them \
                 together in {RULES_PATH}"
            ));
        }
        let tester = dev && package == TESTER;
        if at.starts_with(HOSTS) && !HOST_USERS.contains(&package) && !tester {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, a host's crate under `{HOSTS}`, but \
                 only {host_users} may depend on it, so that {HOSTS_REASON}: move the code that \
                 needs `{on}` into one of those, or what it needs into a crate under `src/app/`"
            ));
        }
        if manifest.starts_with(LIBS) && !at.starts_with(LIBS) && !dev {
            problems.insert(format!(
                "{manifest}: `{package}` depends on `{on}`, but the crates under `{LIBS}` depend \
                 on no crate outside it, so that {LIBS_REASON}: move the code that needs `{on}` \
                 out of `{package}`, or, if only its tests need it, list it under \
                 `[dev-dependencies]`"
            ));
        }
    }
    Ok(problems.into_iter().collect())
}

#[test]
fn code_map() {
    let repo = super::checkout();
    let mut crates = Vec::new();
    for path in files_of(&repo).unwrap() {
        let Some(dir) = manifest_dir(&path).filter(|dir| dir.starts_with(CRATES)) else {
            continue;
        };
        let (_, table) = read(&repo, &path).unwrap();
        let field = |key: &str| table["package"].get(key).and_then(toml::Value::as_str);
        let group = LAYOUT.iter().position(|group| dir.starts_with(group));
        let row = (
            group,
            dir.to_owned(),
            field("name").unwrap_or_default().to_owned(),
        );
        crates.push((row, field("description").unwrap_or_default().to_owned()));
    }
    crates.sort();
    let mut map = "| Crate | Directory | Purpose |\n| --- | --- | --- |\n".to_owned();
    for ((_, dir, name), description) in crates {
        writeln!(map, "| `{name}` | `{dir}` | {description} |").unwrap();
    }
    guide::assert_snapshot(GUIDE, "crates", &map);
    let own: Vec<String> = PROVIDER_CRATES.iter().map(|crates| names(crates)).collect();
    let deployed: Vec<String> = (DEPLOYED.iter())
        .map(|(host, providers)| format!("`{host}` deploys {}", names(providers)))
        .collect();
    let users = format!(
        "{}, their provider's other crates ({}) and the hosts that deploy them ({})",
        provider_users(),
        own.join("; "),
        deployed.join(", ")
    );
    let rules = [
        (
            LIBS,
            "only each other, but in their tests",
            "any crate",
            LIBS_REASON,
        ),
        (PROVIDERS, "any crate", &users, PROVIDERS_REASON),
        (HOSTS, "any crate", &host_users(), HOSTS_REASON),
    ];
    let mut table =
        "| Crates under | Depend on | May be used by | So that |\n| --- | --- | --- | --- |\n"
            .to_owned();
    for (dir, on, by, reason) in rules {
        writeln!(table, "| `{dir}` | {on} | {by} | {reason} |").unwrap();
    }
    guide::assert_snapshot(GUIDE, "dependency-rules", &table);
}

fn read(repo: &Repo<'_>, path: &str) -> Result<(String, toml::Table)> {
    let text = repo.read(path)?;
    let table = toml::from_str(&text)
        .map_err(|error| format!("{path} isn't a manifest cargo reads: {error}"))?;
    Ok((text, table))
}

fn host_users() -> String {
    let users = HOST_USERS.iter().map(|name| format!("`{name}`"));
    let tester = format!("`{TESTER}` in its tests");
    listed(&users.chain([tester]).collect::<Vec<_>>())
}

fn provider_users() -> String {
    let users = PROVIDER_USERS.iter().map(|name| format!("`{name}`"));
    let tester = format!("`{TESTER}` in its tests");
    listed(&users.chain([tester]).collect::<Vec<_>>())
}

fn names(names: &[&str]) -> String {
    listed(
        &names
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>(),
    )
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
