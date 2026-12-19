//! Each file arrives in a scratch directory beside the copy and moves into it by rename, so a
//! reader of the copy never sees part of a file.

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use controller_link::record::{Destination, Received, Stamp};
use controller_protocol::link::MAX_REQUEST_BODY_BYTES;
use controller_protocol::link::copy::{CopiedRequest, RECORD_ENTRIES, stamp_of, walk};
use provider::RunTag;
use schema::ir::Mode;
use stdx::Context as _;
use tempfile::NamedTempFile;
use voice::{next, say};

use super::Reached;
use super::linking::Build;

// Match tempfile's default suffix so a copy recognizes scratch directories left by older copies.
// https://github.com/Stebalien/tempfile/blob/5c8fa12eb584931b4f1bccfde87eb72fbfa7dc61/src/lib.rs#L195
const SCRATCH_RANDOM: usize = 6;

impl Reached {
    pub(super) fn copy(&mut self, build: &Build, id: &str) -> Result<Option<String>, String> {
        let id = RunTag::try_from(id.to_owned())?;
        let runs = super::copies(&self.name)?;
        fs::create_dir_all(&runs).context(runs.display())?;
        let copy = directory(&runs, Path::new(id.as_str()))?;
        say(format_args!(
            "copying run {}'s record from controller `{}` to {}",
            id.as_str(),
            self.name,
            copy.display()
        ));
        let received = self.placed(build, &id, &runs, &copy)?;
        // Only once the copy is whole. The controller then removes its record in time.
        let what = format!("noting the copy of run {}'s record", id.as_str());
        let noted = self.asked(build, &what, |reached, linked| {
            let id = id.as_str().to_owned();
            linked.ask(
                reached,
                CopiedRequest {
                    id,
                    revision: received.revision.clone(),
                },
            )
        });
        if let Err(error) | Ok(Err(error)) = noted {
            say(format_args!(
                "controller `{}` didn't note the copy, so it keeps run {id}'s record until it \
                 notes one: {error}; to copy it again: {}",
                self.name,
                next::of_run(
                    "wait",
                    &next::At::Controller(self.name.to_string()),
                    id.as_str()
                ),
                id = id.as_str()
            ));
        }
        Ok(received.writer)
    }

    /// Places run `id`'s record from the controller in `copy`, below `runs`.
    fn placed(
        &mut self,
        build: &Build,
        id: &RunTag,
        runs: &Path,
        copy: &Path,
    ) -> Result<Received, String> {
        // A slower client must not overwrite another client's acknowledged refresh.
        let placing = File::open(copy).context(copy.display())?;
        let _placing = super::held(
            placing,
            copy,
            format_args!(
                "waiting for another command, which is copying run {} to {}",
                id.as_str(),
                copy.display()
            ),
        )?;
        // Under the lock on `runs`, which other builds also take, no copy clears another's
        // scratch before it holds its own.
        let runs_lock = File::open(runs).context(runs.display())?;
        runs_lock.lock().context(runs.display())?;
        cleared(runs, id)?;
        let scratch = tempfile::Builder::new()
            .prefix(&format!(".{}.", id.as_str()))
            .rand_bytes(SCRATCH_RANDOM)
            .tempdir_in(runs)
            .context(runs.display())?;
        let lock = File::open(scratch.path()).context(scratch.path().display())?;
        lock.lock().context(scratch.path().display())?;
        drop(runs_lock);
        let what = format!("copying run {}'s record", id.as_str());
        let mut disk = Disk {
            root: copy,
            scratch: scratch.path(),
        };
        let answer = self.carrying_on(build, &what, |reached, linked, _, progress| {
            linked.stream(reached, |link| link.receive_copy(id, &mut disk, progress))
        })?;
        answer.map_err(|message| {
            format!(
                "controller `{}` copying run {}: {message}",
                self.name,
                id.as_str()
            )
        })
    }
}

struct Disk<'a> {
    root: &'a Path,
    scratch: &'a Path,
}

impl Destination for Disk<'_> {
    type File = NamedTempFile;

    fn held(&self) -> Vec<u8> {
        held(self.root, MAX_REQUEST_BODY_BYTES)
    }

    fn directory(&mut self, path: &Path) -> Result<(), String> {
        directory(self.root, path).map(drop)
    }

    fn create(&mut self) -> Result<NamedTempFile, String> {
        NamedTempFile::new_in(self.scratch).context(self.scratch.display())
    }

    fn has_record(&self) -> bool {
        fs::symlink_metadata(self.root.join("record.json")).is_ok_and(|m| m.is_file())
    }

    fn place(
        &mut self,
        below: &Path,
        file: NamedTempFile,
        stamp: Stamp,
        mode: Mode,
    ) -> Result<Option<Stamp>, String> {
        let delta = Duration::from_secs(stamp.modified_seconds.unsigned_abs());
        let at = if stamp.modified_seconds >= 0 {
            UNIX_EPOCH.checked_add(delta)
        } else {
            UNIX_EPOCH.checked_sub(delta)
        };
        let at = at.ok_or_else(|| "the file's modification time is out of range".to_owned())?;
        file.as_file()
            .set_modified(at)
            .and_then(|()| {
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(mode.bits()))
            })
            .context(file.path().display())?;
        let parent = below.parent().unwrap_or(Path::new(""));
        directory(self.root, parent)?;
        let to = self.root.join(below);
        let previous = fs::symlink_metadata(&to)
            .ok()
            .filter(fs::Metadata::is_file)
            .as_ref()
            .map(stamp_of);
        file.persist(&to).context(to.display())?;
        Ok(previous)
    }
}

/// Creates the directories below `root`, refusing a link in their place.
fn directory(root: &Path, below: &Path) -> Result<PathBuf, String> {
    let mut path = root.to_owned();
    for part in below {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&path)
                    .context(path.display())?
                    .is_dir()
                {
                    return Err(format!(
                        "{} is not a directory: expected a directory inside the copy",
                        path.display()
                    ));
                }
            }
            Err(error) => return Err(error).context(path.display()),
        }
    }
    Ok(path)
}

/// Removes the scratch directories that earlier copies of run `id` left in `runs`, but not one
/// that a copy running now holds.
fn cleared(runs: &Path, id: &RunTag) -> Result<(), String> {
    let prefix = format!(".{}.", id.as_str());
    for entry in fs::read_dir(runs).context(runs.display())? {
        let entry = entry.context(runs.display())?;
        let name = entry.file_name();
        let random = name.to_str().and_then(|name| name.strip_prefix(&prefix));
        let left = random.is_some_and(|random| {
            random.len() == SCRATCH_RANDOM
                && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        if !left || !entry.file_type().context(entry.path().display())?.is_dir() {
            continue;
        }
        let dir = File::open(entry.path()).context(entry.path().display())?;
        match dir.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(error)) => return Err(error).context(entry.path().display()),
        }
        fs::remove_dir_all(entry.path()).context(entry.path().display())?;
    }
    Ok(())
}

/// A JSON stream of the names and stamps found in the copy. A file left out is sent again.
fn held(root: &Path, limit: usize) -> Vec<u8> {
    let mut body = Vec::new();
    let mut left = RECORD_ENTRIES;
    let _ = walk(root, |entry| {
        left = left.checked_sub(1).ok_or(())?;
        if let Ok((path, meta)) = entry
            && meta.is_file()
        {
            let before = body.len();
            let pair = (path.as_os_str(), stamp_of(&meta));
            serde_json::to_writer(&mut body, &pair).unwrap_or_else(|error| {
                unreachable!("a Unix name and two integers written into a Vec are JSON: {error}")
            });
            if body.len() > limit {
                body.truncate(before);
                return Err(());
            }
        }
        Ok(())
    });
    body
}
