//! The record's `sources/`: the text of each file that the workflow's evaluation read, from which
//! the run's bodies are evaluated, below `task/` or `library/` by its label's root, at its path.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use schema::ir::{Label, Root};
use stdx::Context;

/// Writes `sources` into `dir`'s `sources/`.
pub(super) fn write(dir: &Path, sources: &BTreeMap<Label, String>) -> Result<(), String> {
    for (label, text) in sources {
        let root = match label.root() {
            Root::Task => "task",
            Root::Library => "library",
        };
        let path = dir.join("sources").join(root).join(label.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context(parent.display())?;
        }
        fs::write(&path, text).context(path.display())?;
    }
    Ok(())
}
