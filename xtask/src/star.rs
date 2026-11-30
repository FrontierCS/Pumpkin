use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

use stdx::process::{self, Environment};

use crate::repo::Repo;
use crate::{Result, tidy, tools};

// Language fixtures pin source locations, and upstream conformance files retain their formatting.
const UNCHECKED: &str = "crates/lang/tests/";

// Tests find the formatter at the path set by `.cargo/config.toml`.
const LINK: &str = env!("PUMPKIN_BUILDIFIER");

pub(crate) fn buildifier() -> Result<PathBuf> {
    tools::fetched(tools::BUILDIFIER)
}

/// Installs the pinned buildifier at the tests' path.
pub(crate) fn link() -> Result<PathBuf> {
    let link = Path::new(LINK);
    let Some(dir) = link.parent() else {
        return Err(format!("PUMPKIN_BUILDIFIER names `{LINK}`: give the path of a file").into());
    };
    let buildifier = buildifier()?;
    fs::create_dir_all(dir).map_err(|error| format!("making {} failed: {error}", dir.display()))?;
    // The tests hard-link it again, so it must lie on the checkout's filesystem.
    tools::replace(link, |made| linked(&buildifier, made))?;
    Ok(link.to_owned())
}

fn linked(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Err(error) if error.kind() == ErrorKind::CrossesDevices => fs::copy(from, to).map(drop),
        linked => linked,
    }
}

/// Places buildifier next to the Pumpkin binary that runs it.
pub(crate) fn place(buildifier: &Path, pumpkin: &Path) -> Result<()> {
    let beside = pumpkin.with_file_name(install::File::Buildifier.name());
    match fs::remove_file(&beside) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("removing {} failed: {error}", beside.display()).into());
        }
        Ok(()) | Err(_) => {}
    }
    linked(buildifier, &beside)
        .map_err(|error| format!("linking {} failed: {error}", beside.display()).into())
}

pub(super) fn files(repo: &Repo<'_>) -> Result<Vec<String>> {
    let mut files = tidy::files(repo, "star")?;
    files.retain(|path| !path.starts_with(UNCHECKED));
    Ok(files)
}

pub(super) fn check(repo: &Repo<'_>, pumpkin: &Path, files: &[String]) -> Option<Command> {
    // Without explicit paths, `fmt` scans the working directory, including fixtures.
    if files.is_empty() {
        return None;
    }
    let mut fmt = process::command(pumpkin, Environment::Inherited);
    fmt.current_dir(repo.root)
        .args(["fmt", "--check", "--"])
        .args(files);
    Some(fmt)
}
