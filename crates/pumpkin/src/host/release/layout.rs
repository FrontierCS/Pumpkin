//! Pure filesystem operations for the controller's versioned release layout: atomic symlink
//! convergence, active-release discovery, and safe keep-N pruning.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Component, Path};
use std::time::SystemTime;

use stdx::Context as _;

/// How many most-recently-used release directories are kept alongside protected active releases.
pub(crate) const KEEP_RELEASES: usize = 3;

pub(crate) const STAGE_PREFIX: &str = ".stage.";
pub(crate) const REMOVING_PREFIX: &str = ".removing.";

/// Extracts `<tag>` when `exe` lives at `<releases>/<tag>/bin/<file>`.
pub(crate) fn release_tag_of(exe: &Path, releases: &Path) -> Option<String> {
    let bin = exe.parent()?;
    if bin.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let dir = bin.parent()?;
    if dir.parent() != Some(releases) {
        return None;
    }
    let tag = dir.file_name()?.to_str()?;
    (!tag.is_empty() && !tag.starts_with('.')).then(|| tag.to_owned())
}

/// Extracts `<tag>` when `path` lies anywhere under `<releases_dir>/<tag>/...`.
pub(crate) fn release_tag_in(path: &Path, releases_dir: &Path) -> Option<String> {
    let relative = path.strip_prefix(releases_dir).ok()?;
    let Component::Normal(first) = relative.components().next()? else {
        return None;
    };
    let tag = first.to_str()?;
    (!tag.is_empty() && !tag.starts_with('.')).then(|| tag.to_owned())
}

/// Returns the release tag that `current_link` (e.g. `releases/<tag>`) points to, if readable.
pub(crate) fn current_release_tag(current_link: &Path) -> Option<String> {
    let target = fs::read_link(current_link).ok()?;
    let tag = target.file_name()?.to_str()?;
    (!tag.is_empty() && !tag.starts_with('.')).then(|| tag.to_owned())
}

/// Atomically converges `link` to a symlink pointing to `target`, replacing an existing regular
/// file or different symlink without a missing-path window. Returns true if `link` changed.
pub(crate) fn converge_symlink(link: &Path, target: &Path) -> Result<bool, String> {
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

/// Whether `path` exists as a regular file (following symlinks) with at least one execute bit set.
pub(crate) fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Atomically moves `path` into a sibling `.removing.*` directory in `releases_dir`, then deletes
/// it so a cut-short removal never leaves a half-deleted release at its live path.
pub(crate) fn remove_dir_aside(releases_dir: &Path, path: &Path) -> Result<(), String> {
    let aside = tempfile::Builder::new()
        .prefix(REMOVING_PREFIX)
        .tempdir_in(releases_dir)
        .context(releases_dir.display())?;
    let moved = aside.path().join("release");
    fs::rename(path, &moved).context(path.display())?;
    aside.close().context(moved.display())
}

/// Removes leftover `.stage.*` and `.removing.*` directories in `releases_dir`, returning any
/// non-fatal warnings.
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

/// Release tags referenced by `/proc/<pid>/exe` symlinks under `releases_dir`.
pub(crate) fn proc_exe_releases(proc_dir: &Path, releases_dir: &Path) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return tags;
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
            && let Some(tag) = release_tag_in(&target, releases_dir)
        {
            tags.insert(tag);
        }
    }
    tags
}

/// Release tags referenced by `<home>/jobs/<id>/pumpkin` for active jobs present in `runtime_jobs`.
pub(crate) fn active_job_releases(
    home: &Path,
    runtime_jobs: &Path,
    releases_dir: &Path,
) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    let Ok(entries) = fs::read_dir(runtime_jobs) else {
        return tags;
    };
    let jobs_dir = home.join("jobs");
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|id| id.starts_with(|c: char| c.is_ascii_digit()))
        {
            continue;
        }
        let link = jobs_dir.join(&name).join("pumpkin");
        if let Ok(target) = fs::read_link(&link)
            && let Some(tag) = release_tag_in(&target, releases_dir)
        {
            tags.insert(tag);
        }
    }
    tags
}

/// Sweeps staging/removal leftovers and removes releases in `releases_dir` that are neither in
/// `protected` nor among the `keep` most recently modified releases. Returns `(removed, warnings)`.
pub(crate) fn prune_releases_in(
    releases_dir: &Path,
    protected: &BTreeSet<String>,
    keep: usize,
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
    // Newest first, tie-broken deterministically by tag descending.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut removed = Vec::new();
    for (_, name) in candidates.into_iter().skip(keep) {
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
