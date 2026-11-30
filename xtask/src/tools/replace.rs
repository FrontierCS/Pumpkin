use std::path::{Path, PathBuf};
use std::{fs, io, process};

use crate::Result;

/// Stages the replacement next to `at` so readers see a complete file during the rename.
pub(crate) fn replace(at: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> Result<()> {
    let mut made = at.as_os_str().to_owned();
    made.push(format!(".{}", process::id()));
    let made = PathBuf::from(made);
    let replaced = write(&made).and_then(|()| fs::rename(&made, at));
    // rename(2) leaves both names when they already link to one file, and reports success.
    let removed = match fs::remove_file(&made) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    match replaced.and(removed) {
        Ok(()) => Ok(()),
        Err(error) => Err(format!("making {} failed: {error}", at.display()).into()),
    }
}
