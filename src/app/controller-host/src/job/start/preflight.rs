//! Pre-lock checks before starting a controller job.

use std::path::Path;

use super::OWN;

/// Written in the job's directory once systemd confirms the unit started.
pub const STARTED: &str = "started";

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    AlreadyStarted,
    Proceed,
}

pub fn check(job_dir: &Path, project: &str, keys_match: bool) -> Result<Decision, String> {
    if already_started(job_dir) {
        return Ok(Decision::AlreadyStarted);
    }
    if Path::new(project).file_name() != Some(project.as_ref()) {
        return Err("a job's project name must be a single directory name".to_owned());
    }
    if !keys_match {
        return Err("the job must send one key for each upstream in its configuration".to_owned());
    }
    Ok(Decision::Proceed)
}

pub fn already_started(job_dir: &Path) -> bool {
    job_dir.join(STARTED).is_file() || job_dir.join(OWN).is_symlink()
}

#[cfg(test)]
mod tests;
