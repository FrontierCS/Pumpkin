//! The files that contributor commands read.

use std::path::Path;

use crate::Result;
use crate::repo::Repo;

/// Files with the given extension that Git tracks or would add.
pub fn files(repo: &Repo<'_>, extension: &str) -> Result<Vec<String>> {
    let files = repo.git([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ])?;
    Ok(files
        .split('\0')
        .filter(|path| Path::new(path).extension() == Some(extension.as_ref()) && repo.has(path))
        .map(str::to_owned)
        .collect())
}

fn under_tests(file: &Path) -> bool {
    (file.parent()).is_some_and(|parent| {
        (parent.components()).any(|component| component.as_os_str() == "tests")
    })
}

/// The tracked Markdown documents outside test fixtures, each by its path from the root.
pub fn document_paths(repo: &Repo<'_>) -> Result<Vec<String>> {
    let tracked = repo.git(["ls-files", "-z", "--cached", "--deduplicate", "--", "*.md"])?;
    let mut documents = Vec::new();
    for path in tracked.split('\0').filter(|path| !path.is_empty()) {
        let file = Path::new(path);
        // Git still lists a tracked path when a symlink replaces its parent directory.
        let linked = file
            .ancestors()
            .any(|part| repo.root.join(part).is_symlink());
        if !under_tests(file) && !linked && repo.root.join(file).is_file() {
            documents.push(path.to_owned());
        }
    }
    Ok(documents)
}
