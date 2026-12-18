//! File selection, code-link and retired-word checks shared by contributor commands and
//! repository tests.

use std::path::Path;

use crate::Result;
use crate::repo::Repo;

#[path = "tidy/links.rs"]
pub(crate) mod links;
#[path = "tidy/prose.rs"]
pub(crate) mod prose;
#[path = "tidy/retired.rs"]
pub(crate) mod retired;

/// Files with the given extension that Git tracks or would add.
pub(crate) fn files(repo: &Repo<'_>, extension: &str) -> Result<Vec<String>> {
    let mut files = listed(repo)?;
    files.retain(|path| Path::new(path).extension() == Some(extension.as_ref()));
    Ok(files)
}

/// The paths of the files that Git lists, tracked or untracked and not ignored, that exist.
pub(crate) fn listed(repo: &Repo<'_>) -> Result<Vec<String>> {
    let files = repo.git([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ])?;
    Ok(files
        .split('\0')
        .filter(|path| !path.is_empty() && repo.has(path))
        .map(str::to_owned)
        .collect())
}

pub(crate) fn under_tests(file: &Path) -> bool {
    (file.parent()).is_some_and(|parent| {
        (parent.components()).any(|component| component.as_os_str() == "tests")
    })
}

/// The tracked Markdown documents outside test fixtures, each by its path from the root.
pub(crate) fn document_paths(repo: &Repo<'_>) -> Result<Vec<String>> {
    let tracked = repo.git(["ls-files", "-z", "--cached", "--deduplicate", "--", "*.md"])?;
    let mut documents = Vec::new();
    let paths = tracked.split('\0').filter(|path| !path.is_empty());
    for path in paths {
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

/// The lowercase words of `identifier`, as written in snake or camel case: `HTTPServer2` gives
/// `http`, `server` and `2`.
pub(crate) fn split(identifier: &str) -> Vec<String> {
    let chars: Vec<char> = identifier.chars().collect();
    let mut parts = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let run = |from: usize, keep: fn(&char) -> bool| {
            from + chars[from..].iter().take_while(|c| keep(c)).count()
        };
        let c = chars[at];
        let end = if c.is_ascii_uppercase() {
            let upper = run(at, char::is_ascii_uppercase);
            match chars.get(upper) {
                // The last capital starts a word with the lowercase after it.
                Some(next) if next.is_ascii_lowercase() && upper - at > 1 => upper - 1,
                Some(next) if next.is_ascii_lowercase() => run(upper, char::is_ascii_lowercase),
                _ => upper,
            }
        } else if c.is_ascii_lowercase() {
            run(at, char::is_ascii_lowercase)
        } else if c.is_ascii_digit() {
            run(at, char::is_ascii_digit)
        } else {
            at += 1;
            continue;
        };
        parts.push(
            chars[at..end]
                .iter()
                .map(char::to_ascii_lowercase)
                .collect(),
        );
        at = end;
    }
    parts
}

/// Strips common suffixes so, for example, `listed` and `lists` match `list`.
pub(crate) fn stem(word: &str) -> &str {
    for suffix in ["ies", "es", "s", "ed", "ing", "er"] {
        if word.len() > suffix.len() + 2
            && let Some(stem) = word.strip_suffix(suffix)
        {
            return stem;
        }
    }
    word
}
