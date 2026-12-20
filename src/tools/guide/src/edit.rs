//! Updating a guide that several processes can rewrite at once.

use std::error::Error;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Replaces the guide at `path` with what `change` makes of its text.
///
/// Each call holds a lock that every other call takes too, so concurrent edits of different
/// blocks all land. A reader sees the whole old text or the whole new one.
pub fn edit(path: &Path, change: impl FnOnce(&str) -> Result<String>) -> Result<()> {
    // Replacing the guide changes its inode. Its parent stays the same for every writer.
    let parent = File::open(path.parent().ok_or("guide has no parent directory")?)?;
    parent.lock()?;
    let original = fs::read_to_string(path)?;
    let updated = change(&original)?;
    if original == updated {
        return Ok(());
    }

    let permissions = fs::metadata(path)?.permissions();
    let temporary = path.with_added_extension(format!("{}.tmp", process::id()));
    // Under the lock, a file already at this name is one that a killed process with this ID left.
    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = file
        .write_all(updated.as_bytes())
        .and_then(|()| file.set_permissions(permissions))
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}
