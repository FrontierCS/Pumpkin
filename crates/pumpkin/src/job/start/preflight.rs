//! Pre-lock checks for starting a controller job: retry idempotency, request shape, and fail-fast
//! drain refusal before acquiring `$XDG_RUNTIME_DIR/pumpkin`'s global lock.

use std::path::Path;

/// In the job's persistent directory once systemd has confirmed the start.
pub(crate) const STARTED: &str = "started";

/// Outcome of the pre-lock checks before acquiring the jobs lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// A previous start already started this job (`started` file or `pumpkin` symlink exists).
    AlreadyStarted,
    /// Acquire the jobs lock and proceed to create the job's directories and launch its unit.
    Proceed,
}

/// Checks retry idempotency, request shape, and drain status before acquiring the global jobs
/// lock or creating any job directories.
pub(crate) fn check(
    job_dir: &Path,
    own_link: &str,
    repo: &str,
    key_bytes_len: usize,
    key_files_len: usize,
    drain_refusal: impl FnOnce() -> Option<String>,
) -> Result<Decision, String> {
    if already_started(job_dir, own_link) {
        return Ok(Decision::AlreadyStarted);
    }
    if Path::new(repo).file_name() != Some(repo.as_ref()) {
        return Err("a job's repository name must be a single directory name".to_owned());
    }
    if key_bytes_len != key_files_len {
        return Err("the job must send one key for each upstream in its configuration".to_owned());
    }
    if let Some(refusal) = drain_refusal() {
        return Err(refusal);
    }
    Ok(Decision::Proceed)
}

pub(crate) fn already_started(job_dir: &Path, own_link: &str) -> bool {
    job_dir.join(STARTED).is_file() || job_dir.join(own_link).is_symlink()
}
