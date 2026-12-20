use std::path::Path;
use std::process::Command;

use stdx::process::{self, Environment};

use crate::repo::Repo;
use crate::{Result, tidy};

const UNCHECKED: &str = "src/app/lang/tests/";

pub(super) fn files(repo: &Repo<'_>) -> Result<Vec<String>> {
    let mut files = tidy::files(repo, "star")?;
    files.retain(|path| !path.starts_with(UNCHECKED));
    Ok(files)
}

pub(super) fn check(
    repo: &Repo<'_>,
    pumpkin: &Path,
    cache: &Path,
    files: &[String],
) -> Option<Command> {
    if files.is_empty() {
        return None;
    }
    let mut fmt = process::command(pumpkin, Environment::Inherited);
    fmt.current_dir(repo.root)
        .env("XDG_CACHE_HOME", cache)
        .args(["fmt", "--check", "--"])
        .args(files);
    Some(fmt)
}
