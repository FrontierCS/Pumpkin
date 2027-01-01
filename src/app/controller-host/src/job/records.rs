//! The runs' records on the controller, and their prune. A run's record is evidence, and the
//! controller's copy may be the only one. So no shortage of room removes a record.
//! `retention::records` says how long a record lasts. `COPIED` in the run's job's directory holds
//! the revision of the record that its member last copied, and its time says when.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use controller_link::record::Revision;
use jobs::JOBS;
use members::Member;
use provider::RunTag;
use retention::KEPT_DAYS;
use runtime::Record;
use schema::words::{counted, size};
use stdx::Context as _;
use voice::say;
use workspace::Workspace;

const COPIED: &str = "copied-revision";

/// Notes that `member` holds the copy of run `id`'s record whose mutable files `revision` names,
/// if `member` is the run's and the record still has those files. Notes nothing if no job
/// started the run, as such a run has no job directory.
// Another member's copy may be gone without the run's member knowing.
pub fn mark_copied(
    home: &Path,
    id: &RunTag,
    member: &Member,
    revision: &Revision,
) -> Result<(), String> {
    let job = home.join(JOBS).join(id.as_str());
    if jobs::run_member(&job)?.as_ref() != Some(member) {
        return Ok(());
    }
    let dir = workspace::runs_below(home).join(id.as_str());
    Record::released(&dir, || {
        if !current(&dir, revision)? {
            return Err(format!(
                "{} changed during the copy: copy the record again",
                dir.display()
            ));
        }
        let Ok(bytes) = serde_json::to_vec(revision) else {
            unreachable!("a revision of digests is always JSON")
        };
        stdx::whole::replace(&job.join(COPIED), &bytes, 0o644)
    })?
    .ok_or_else(|| format!("{} is still being written", dir.display()))?
}

fn current(dir: &Path, revision: &Revision) -> Result<bool, String> {
    revision.matches(|name| {
        let path = dir.join(name);
        match crate::serve::open_file(&path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context(path.display()),
        }
    })
}

fn remove(dir: &Path, job: &Path, marker: &Path, now: SystemTime) -> Result<Option<u64>, String> {
    let copied = match fs::metadata(marker).and_then(|meta| meta.modified()) {
        Ok(at) => Some(at),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context(marker.display()),
    };
    let seen = retention::records::Record {
        copied,
        running: job.try_exists().context(job.display())?,
        recorded: dir.try_exists().context(dir.display())?,
    };
    let Some(at) = seen.expired(now) else {
        return Ok(None);
    };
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

/// Removes the records of the jobs in `home` whose member's last copy `retention::records`
/// finds expired. A job that runs has its directory in `jobs`.
///
/// It leaves a record that something holds, or whose mutable files differ from those of its
/// copy (`Record::remove`). It also finishes each removal cut short. It says which records it
/// removed, and the room they took. It says why it couldn't remove a record, and goes on with
/// the others.
pub fn collect(home: &Path, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(Workspace::find()?.runs_utf8()?);
    let _locked = super::lock_jobs(jobs)?;
    for failed in Record::finish_removals(&runs) {
        say(format_args!("finishing the removal of a record: {failed}"));
    }
    let mut removed = Vec::new();
    let mut removed_bytes = 0;
    let now = SystemTime::now();
    for id in jobs::ids(&home.join(JOBS))? {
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
    collect_programs(&runs, now)
}

/// Removes the providers' programs in `runs` that no record names and no run of the last
/// `KEPT_DAYS` days began with, as such a run may not have written its record yet.
fn collect_programs(runs: &Path, now: SystemTime) -> Result<(), String> {
    let dir = runtime::programs(runs)?;
    let ids = Record::names(runs)?;
    for program in fs::read_dir(&dir).context(dir.display())?.flatten() {
        let (path, name) = (program.path(), program.file_name());
        let named = |id: &String| {
            let read = fs::read_to_string(runs.join(id).join("provider.json"));
            read.map_or_else(
                |error| error.kind() != io::ErrorKind::NotFound,
                |read| read.contains(&*name.to_string_lossy()),
            )
        };
        let kept = program.metadata().and_then(|it| it.modified()).ok();
        if retention::jobs::expired(kept, now) && !ids.iter().any(named) {
            fs::remove_file(&path).context(path.display())?;
        }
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

#[cfg(test)]
mod tests;
