//! Where a controller's jobs live, and what each job's directory holds.
//!
//! A job's directory is `jobs/<id>` below the controller's home, and its tmpfs, while it runs, is
//! below the runtime directory of the controller's user. `ls`, the view and `serve` list a job
//! whose run has no record yet from these.

use std::path::{Path, PathBuf};
use std::{fs, io};

use stdx::Context as _;

mod member;

pub use member::{member, run_member, write_member};

pub const JOBS: &str = "jobs";

const RUNTIME_SUBDIR: &str = "pumpkin";

/// Per-job tmpfs root under `$XDG_RUNTIME_DIR/pumpkin/`.
pub fn tmpfs() -> Result<PathBuf, String> {
    tmpfs_root()
}

/// Whether job `id`'s tmpfs directory is there, as it is while the job's unit runs.
pub fn running(id: &str) -> Result<bool, String> {
    is_dir(&tmpfs_root()?.join(id))
}

fn tmpfs_root() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join(RUNTIME_SUBDIR))
}

pub fn runtime_dir_for(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

pub fn runtime_jobs_for(uid: u32) -> PathBuf {
    runtime_dir_for(uid).join(RUNTIME_SUBDIR)
}

pub fn runtime_dir() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty());
    let Some(runtime) = runtime else {
        return Err(
            "XDG_RUNTIME_DIR is unset or empty: run the job in a unit of the user's systemd, as \
             the controller target starts it"
                .to_owned(),
        );
    };
    Ok(runtime.into())
}

/// The ids of the jobs in `jobs`, a home's [`JOBS`], which may be missing.
pub fn job_ids(jobs: &Path) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(jobs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context(jobs.display()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry.context(jobs.display())?.file_name();
        // As `ls` lists them, which leaves out a name that starts with a dot.
        if let Some(id) = name.to_str().filter(|id| !id.starts_with('.')) {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

fn is_dir(path: &Path) -> Result<bool, String> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context(path.display()),
    }
}
