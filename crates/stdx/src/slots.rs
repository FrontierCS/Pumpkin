//! Non-blocking exclusive file locks that check for interruption.

use std::fs::{File, TryLockError};
use std::path::Path;

use crate::{Context as _, WaitError};

/// Tries to acquire an exclusive lock through an unlocked descriptor for `path`.
///
/// Returns `false` if another descriptor holds the lock. Checks `interrupted` after the attempt
/// and releases a newly acquired lock if interrupted.
pub fn try_lock(
    file: &File,
    path: &Path,
    interrupted: &dyn Fn() -> bool,
) -> Result<bool, WaitError> {
    let held = match file.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(error)) => {
            return Err(WaitError::Failed(format!("{}: {error}", path.display())));
        }
    };
    if interrupted() {
        if held {
            file.unlock().context(path.display())?;
        }
        return Err(WaitError::Interrupted);
    }
    Ok(held)
}

/// A pending request owns the lock from acquisition through publication.
pub enum Claim<P, B> {
    Waiting(P),
    Cached(B),
    Held(P),
}

/// Another driver may have published while this request waited. Always probe
/// under the acquired lock before spending a builder slot.
pub fn claim<P, B>(
    mut pending: P,
    lock: impl FnOnce(&mut P) -> Result<bool, WaitError>,
    probe: impl FnOnce(&P) -> Result<Option<B>, WaitError>,
) -> Result<Claim<P, B>, WaitError> {
    if !lock(&mut pending)? {
        return Ok(Claim::Waiting(pending));
    }
    Ok(match probe(&pending)? {
        Some(cached) => Claim::Cached(cached),
        None => Claim::Held(pending),
    })
}
