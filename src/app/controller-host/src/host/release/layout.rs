use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::SystemTime;

use stdx::Context as _;

const KEEP_RELEASES: usize = 3;

pub const STAGE_PREFIX: &str = ".stage.";
const REMOVING_PREFIX: &str = ".removing.";

/// The release that `path` lies in, by the name of its directory below `releases`.
pub fn release_in(path: &Path, releases: &Path) -> Option<String> {
    let mut below = path.strip_prefix(releases).ok()?.iter();
    Some(below.next()?.to_str()?.to_owned())
}

/// Atomically replaces `link` with a symlink to `target` without a missing-path window. Returns
/// `true` if `link` changed.
pub fn converge_symlink(link: &Path, target: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if fs::read_link(link).context(link.display())? == target {
                return Ok(false);
            }
        }
        Ok(meta) if meta.is_dir() => {
            return Err(format!(
                "{} is a directory, not a symlink or file",
                link.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context(link.display()),
    }
    let dir = link.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).context(dir.display())?;
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    let aside = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .tempdir_in(dir)
        .context(dir.display())?;
    let staged = aside.path().join("link");
    symlink(target, &staged).context(staged.display())?;
    fs::rename(&staged, link).context(link.display())?;
    aside.close().context(dir.display())?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .context(dir.display())?;
    Ok(true)
}

/// Moves `path` into a sibling `.removing.*` directory before deleting it so a cut-short removal
/// never leaves a half-deleted release at its live path.
fn remove_dir_aside(releases_dir: &Path, path: &Path) -> Result<(), String> {
    let aside = tempfile::Builder::new()
        .prefix(REMOVING_PREFIX)
        .tempdir_in(releases_dir)
        .context(releases_dir.display())?;
    let moved = aside.path().join("release");
    fs::rename(path, &moved).context(path.display())?;
    aside.close().context(moved.display())
}

fn sweep_temp_dirs(releases_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(releases_dir) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(STAGE_PREFIX) && !name.starts_with(REMOVING_PREFIX) {
            continue;
        }
        let path = entry.path();
        if let Err(error) = fs::remove_dir_all(&path) {
            warnings.push(format!("removing {}: {error}", path.display()));
        }
    }
    warnings
}

pub fn proc_exe_releases(proc_dir: &Path, releases_dir: &Path) -> BTreeSet<String> {
    let mut releases = BTreeSet::new();
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return releases;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if let Ok(target) = fs::read_link(entry.path().join("exe"))
            && let Some(release) = release_in(&target, releases_dir)
        {
            releases.insert(release);
        }
    }
    releases
}

pub fn prune_releases_in(
    releases_dir: &Path,
    protected: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let mut warnings = sweep_temp_dirs(releases_dir);
    let entries = match fs::read_dir(releases_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (Vec::new(), warnings),
        Err(error) => {
            warnings.push(format!("reading {}: {error}", releases_dir.display()));
            return (Vec::new(), warnings);
        }
    };
    let mut candidates: Vec<(SystemTime, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((modified, name.to_owned()));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut removed = Vec::new();
    for (_, name) in candidates.into_iter().skip(KEEP_RELEASES) {
        if protected.contains(&name) {
            continue;
        }
        match remove_dir_aside(releases_dir, &releases_dir.join(&name)) {
            Ok(()) => removed.push(name),
            Err(error) => warnings.push(format!("removing release {name}: {error}")),
        }
    }
    (removed, warnings)
}

#[cfg(test)]
mod tests;
