use std::collections::BTreeSet;

use crate::Result;
use crate::repo::Repo;

const RULES_PATH: &str = "src/tools/xtask/tests/it/tidy_repository/root.rs";

const ROOT: [&str; 15] = [
    ".agents",
    ".cargo",
    ".clippy.toml",
    ".config",
    ".github",
    ".gitignore",
    ".rustfmt.toml",
    "AGENTS.md",
    "Cargo.lock",
    "Cargo.toml",
    "README.md",
    "deploy",
    "docs",
    "rust-toolchain.toml",
    "src",
];

pub(crate) fn check(repo: &Repo<'_>) -> Result<Vec<String>> {
    let tracked = repo.git(["ls-files", "-z", "--cached"])?;
    let entries: BTreeSet<&str> = (tracked.split_terminator('\0'))
        .map(|path| path.split_once('/').map_or(path, |(entry, _)| entry))
        .collect();
    Ok((entries.into_iter())
        .filter(|entry| !ROOT.contains(entry))
        .map(|entry| {
            format!(
                "{entry}: a new entry at the root, which holds only the files that Cargo, rustup \
                 and other tools look for there, `AGENTS.md`, `README.md`, `deploy/`, `docs/` and \
                 `src/`, so that each part of the repository has one place: move it into one of \
                 those, or, if a tool reads it only at the root, list it in {RULES_PATH}"
            )
        })
        .collect())
}
