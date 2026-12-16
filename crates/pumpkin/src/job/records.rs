//! The runs' records on the controller, and their prune. A run's record is evidence, and the
//! controller's copy may be the only one. So no shortage of room removes a record.
//! `retention::records` says how long a record lasts. `COPIED` in the run's job's directory notes
//! when its member last copied the record.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use controller_link::record::Revision;
use members::Member;
use provider::RunTag;
use retention::KEPT_DAYS;
use runtime::Record;
use stdx::Context as _;
use tempfile::NamedTempFile;

use super::{JOBS, ids};
use crate::{counted, say, size};

// Older builds prune on the timestamp of `copied` alone. They must
// never treat an acknowledgment of a pending revision as final.
const COPIED: &str = "copied-v2";

pub(crate) fn mark_copied(
    home: &Path,
    id: &RunTag,
    member: &Member,
    revision: &Revision,
) -> Result<(), String> {
    let job = home.join(JOBS).join(id.as_str());
    if super::run_member(&job)?.as_ref() != Some(member) {
        return Ok(());
    }
    let dir = home.join(super::runs()).join(id.as_str());
    Record::released(&dir, || {
        if !current(&dir, revision)? {
            return Err(format!(
                "{} changed during the copy: copy the record again",
                dir.display()
            ));
        }
        let path = job.join(COPIED);
        let mut temp = NamedTempFile::new_in(&job).context(job.display())?;
        serde_json::to_writer(&mut temp, revision).context(path.display())?;
        temp.persist(&path).context(path.display())?;
        Ok(())
    })?
    .ok_or_else(|| format!("{} is still being written", dir.display()))?
}

fn current(dir: &Path, revision: &Revision) -> Result<bool, String> {
    revision.matches(|name| {
        let path = dir.join(name);
        match crate::link::copy::open_file(&path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context(path.display()),
        }
    })
}

fn remove(dir: &Path, job: &Path, marker: &Path, now: SystemTime) -> Result<Option<u64>, String> {
    let at = match fs::metadata(marker).and_then(|meta| meta.modified()) {
        Ok(at) => at,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context(marker.display()),
    };
    let seen = retention::records::Record {
        copied: Some(at),
        running: job.try_exists().context(job.display())?,
        recorded: dir.try_exists().context(dir.display())?,
    };
    if !seen.expired(now) {
        return Ok(None);
    }
    // A new copy or a reap may have finished since we observed the job.
    let still_copied = || {
        let file = File::open(marker).context(marker.display())?;
        let modified = file
            .metadata()
            .and_then(|meta| meta.modified())
            .context(marker.display())?;
        if modified != at {
            return Ok(false);
        }
        let revision =
            serde_json::from_reader(io::BufReader::new(file)).context(marker.display())?;
        current(dir, &revision)
    };
    Record::remove(dir, still_copied, size_bytes)
}

pub(super) fn collect(home: &Path, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(crate::default_runs()?);
    let _locked = super::lock_jobs(jobs)?;
    for failed in Record::finish_removals(&runs) {
        say(format_args!("finishing the removal of a record: {failed}"));
    }
    let mut removed = Vec::new();
    let mut removed_bytes = 0;
    let now = SystemTime::now();
    for id in ids(&home.join(JOBS))? {
        let marker = home.join(JOBS).join(&id).join(COPIED);
        match remove(&runs.join(&id), &jobs.join(&id), &marker, now) {
            Ok(Some(size_bytes)) => {
                removed.push(id);
                removed_bytes += size_bytes;
            }
            Ok(None) => {}
            Err(error) => say(format_args!("removing run {id}'s record: {error}")),
        }
    }
    if !removed.is_empty() {
        say(format_args!(
            "the prune removed the records of {} copied over {KEPT_DAYS} days ago, {}: {}",
            counted(removed.len(), "run"),
            size(removed_bytes),
            removed.join(", ")
        ));
    }
    Ok(())
}

/// The room on its disk that what is below `dir` takes, counted by blocks as `du` counts it. It
/// counts as none what it can't read, or what another prune removes meanwhile.
fn size_bytes(dir: &Path) -> u64 {
    let mut size_bytes = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            // `st_blocks` counts 512-byte units, whatever the disk's block size.
            size_bytes += metadata.blocks() * 512;
            if metadata.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    size_bytes
}
