//! The file lock that serializes publishes of one asset across runs on this machine.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;
use std::{fmt, thread};

// Check as often as the runtime checks for signals while waiting on its inbox.
const POLL: Duration = Duration::from_millis(50);

/// Why a provider stopped publishing an asset.
#[derive(Debug)]
pub enum PublishError {
    /// The caller asked to stop waiting for the asset.
    Interrupted,
    Failed(String),
}

impl From<String> for PublishError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupted => f.write_str("asset publish interrupted"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Locks an asset's file for the life of the returned descriptor. Leaves the lock file in place
/// so every publisher, including one already waiting, locks the same inode.
pub fn lock_asset(path: &Path, interrupted: &dyn Fn() -> bool) -> Result<File, PublishError> {
    let failed = |error| PublishError::Failed(format!("{}: {error}", path.display()));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(failed)?;
    // The driver's signal handler restarts blocking system calls. Bazel polls its file lock,
    // and gofrs/flock checks for cancellation between nonblocking attempts:
    // https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/cpp/blaze_util_posix.cc#L695-L776
    // https://github.com/gofrs/flock/blob/bfec60bb026171031050af631b6dec974f14e9fa/flock.go#L139-L169
    loop {
        let held = match file.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(error)) => return Err(failed(error)),
        };
        if interrupted() {
            return Err(PublishError::Interrupted);
        }
        if held {
            return Ok(file);
        }
        thread::sleep(POLL);
    }
}
