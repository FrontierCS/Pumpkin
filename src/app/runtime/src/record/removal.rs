//! Readers and removers coordinate through the directory lock. The driver
//! owns the PID file lock. Removal must leave that lock alone.

use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use stdx::Context as _;

use super::{RECORD_VERSION, Record};
use crate::record::read_error::read_optional;

// The suffix, after `.<id>`, of the name of a record's directory that its removal moved aside.
const REMOVED: &str = ".removed";

impl Record {
    /// Calls `read` while it holds the ended record in `dir`. It shares the lock on the record's
    /// directory, and waits for it while a reap or a removal holds it. [`Record::remove`] leaves
    /// the record be meanwhile. Returns `None`, and calls nothing, while the record's driver still
    /// holds it. Reads no `record.json`, so it holds a record of any build's.
    pub fn released<T>(dir: &Path, read: impl FnOnce() -> T) -> Result<Option<T>, String> {
        let locked = File::open(dir).context(dir.display())?;
        locked.lock_shared().context(dir.display())?;
        if !let_go(dir)? {
            return Ok(None);
        }
        Ok(Some(read()))
    }

    /// Removes the record in `dir`. Leaves it if its driver holds it, a reader holds it
    /// ([`Record::released`]) or a reap is under way. Also leaves it unless `copied` says that its
    /// copy is current, which it checks under the same lock, or if a v1 record still names a
    /// sandbox awaiting deletion. Before removal, calls `measure` on the record where no reader
    /// finds it. Returns what `measure` gave, or `None` if the record stayed or was already gone.
    pub fn remove<T>(
        dir: &Path,
        copied: impl FnOnce() -> Result<bool, String>,
        measure: impl FnOnce(&Path) -> T,
    ) -> Result<Option<T>, String> {
        let locked = match File::open(dir) {
            Ok(locked) => locked,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context(dir.display()),
        };
        match locked.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error).context(dir.display()),
        }
        if !let_go(dir)? || !copied()? || has_unreaped_sandboxes(dir)? {
            return Ok(None);
        }
        // Aside first, under a name that a reader of the runs directory skips, as it skips a record
        // in the making.
        let aside = aside(dir)?;
        fs::rename(dir, &aside).context(dir.display())?;
        let measured = measure(&aside);
        // The lock moves with the directory. So `finish_removals` can't take this removal for one
        // cut short.
        fs::remove_dir_all(&aside).context(aside.display())?;
        Ok(Some(measured))
    }

    /// Finishes each removal of a record in `runs` that was cut short ([`Record::remove`]). No
    /// reader finds the directory of such a record. Leaves each removal that is under way. Returns
    /// why it couldn't finish each removal that it couldn't.
    pub fn finish_removals(runs: &Path) -> Vec<String> {
        let entries = match fs::read_dir(runs) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => return vec![format!("{}: {error}", runs.display())],
        };
        let mut failed = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            if !(bytes.starts_with(b".") && bytes.ends_with(REMOVED.as_bytes())) {
                continue;
            }
            let path = entry.path();
            let finished = File::open(&path).and_then(|locked| match locked.try_lock() {
                Ok(()) => fs::remove_dir_all(&path),
                Err(TryLockError::WouldBlock) => Ok(()),
                Err(TryLockError::Error(error)) => Err(error),
            });
            match finished {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    failed.push(format!("{}: {error}", path.display()));
                }
                _ => {}
            }
        }
        failed
    }
}

/// Whether the driver of the record in `dir` has let go of its lock, which this only tests.
fn let_go(dir: &Path) -> Result<bool, String> {
    let path = dir.join("driver.pid");
    let pid = File::open(&path).context(path.display())?;
    match pid.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error).context(path.display()),
    }
}

fn has_unreaped_sandboxes(dir: &Path) -> Result<bool, String> {
    Ok(has_this_form(dir)? && !super::reap::undeleted(dir)?.is_empty())
}

fn has_this_form(dir: &Path) -> Result<bool, String> {
    let path = dir.join("record.json");
    let Some(bytes) = read_optional(&path)? else {
        return Ok(false);
    };
    let header: Value = serde_json::from_slice(&bytes).context(path.display())?;
    Ok(header["record_version"] == RECORD_VERSION)
}

pub fn left_nothing(dir: &Path) -> bool {
    has_this_form(dir) == Ok(true)
        && dir.join("outcome.json").exists()
        && super::reap::undeleted(dir).is_ok_and(|left| left.is_empty())
}

/// Where the removal of the record in `dir` moves it: `.<id>.removed` beside it.
fn aside(dir: &Path) -> Result<PathBuf, String> {
    let (Some(runs), Some(id)) = (dir.parent(), dir.file_name()) else {
        return Err(format!(
            "`{}` names no directory: expected the directory of a run's record",
            dir.display()
        ));
    };
    let mut name = OsStr::new(".").to_owned();
    name.push(id);
    name.push(REMOVED);
    Ok(runs.join(name))
}
