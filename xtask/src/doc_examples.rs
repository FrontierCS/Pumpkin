use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;

use crate::repo::Repo;
use crate::{Result, tidy};

pub(crate) fn check(repo: &Repo<'_>) -> Result<()> {
    let files = tracked(repo)?;
    let changes = stale_excerpts(repo, &files)?;
    if changes.is_empty() {
        return Ok(());
    }
    Err(format!(
        "stale excerpts in {}: run `cargo xtask update excerpts`",
        changes.join(", ")
    )
    .into())
}

pub(crate) fn write_excerpts(repo: &Repo<'_>) -> Result<()> {
    let files = tracked(repo)?;
    for path in stale_excerpts(repo, &files)? {
        guide::edit(&repo.root.join(path), |original| {
            refresh(repo, &files, original)
        })?;
    }
    Ok(())
}

fn tracked(repo: &Repo<'_>) -> Result<BTreeSet<String>> {
    let entries = repo.git(["ls-files", "--stage", "-z"])?;
    Ok(entries
        .split('\0')
        .filter_map(|entry| {
            let (index, path) = entry.split_once('\t')?;
            (index.starts_with("100644 ") || index.starts_with("100755 ")).then_some(path)
        })
        .map(str::to_owned)
        .collect())
}

fn stale_excerpts(repo: &Repo<'_>, files: &BTreeSet<String>) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    for path in tidy::document_paths(repo)? {
        let original = repo.read(&path)?;
        let text = refresh(repo, files, &original).map_err(|error| format!("{path}: {error}"))?;
        if text != original {
            changes.push(path);
        }
    }
    Ok(changes)
}

fn refresh(repo: &Repo<'_>, files: &BTreeSet<String>, text: &str) -> Result<String> {
    guide::refresh_includes(text, |target| source(repo, files, target))
}

fn tracked_file(repo: &Repo<'_>, files: &BTreeSet<String>, path: &str) -> Result<()> {
    if !files.contains(path)
        || Path::new(path)
            .ancestors()
            .any(|part| repo.root.join(part).is_symlink())
        || !repo.root.join(path).is_file()
    {
        return Err(format!(
            "{path}: expected a tracked regular file relative to the repository root"
        )
        .into());
    }
    Ok(())
}

fn source(repo: &Repo<'_>, files: &BTreeSet<String>, target: &str) -> Result<String> {
    let (path, anchor) = target
        .split_once('#')
        .map_or((target, None), |(path, name)| (path, Some(name)));
    tracked_file(repo, files, path)?;
    let text = repo.read(path)?;
    let Some(name) = anchor else {
        return Ok(text);
    };
    if name.is_empty() {
        return Err(format!("{target}: expected an anchor after `#`").into());
    }
    let (excerpt, indent) = section(
        &text,
        path,
        &format!("# section:{name}\n"),
        &format!("# endsection:{name}\n"),
    )?;
    let mut lines = Vec::new();
    for line in text[excerpt].lines() {
        let marker = line.trim();
        if marker.starts_with("# section:") || marker.starts_with("# endsection:") {
            return Err(format!(
                "{path}: excerpt {name} holds the marker `{marker}`: move that section out of \
                 {name}, or remove the marker"
            )
            .into());
        }
        let line = if line.is_empty() {
            ""
        } else {
            line.strip_prefix(indent).ok_or_else(|| {
                format!("{path}: a line of {name} starts to the left of its marker")
            })?
        };
        lines.push(line);
    }
    Ok(lines.join("\n"))
}

fn section<'a>(
    text: &'a str,
    path: &str,
    start: &str,
    end: &str,
) -> Result<(Range<usize>, &'a str)> {
    let offset = |marker: &str| -> Result<(Range<usize>, &str)> {
        let mut position = 0;
        let mut matches = text.split_inclusive('\n').filter_map(|line| {
            let from = position;
            position += line.len();
            let indent = line.strip_suffix(marker)?;
            indent
                .bytes()
                .all(|byte| byte == b' ')
                .then_some((from..position, indent))
        });
        match (matches.next(), matches.next()) {
            (Some(found), None) => Ok(found),
            _ => Err(format!("{path}: expected one line `{}`", marker.trim_end()).into()),
        }
    };
    let (opening, indent) = offset(start)?;
    let (closing, end_indent) = offset(end)?;
    if opening.end > closing.start || indent != end_indent {
        return Err(format!(
            "{path}: expected `{}` after `{}` at the same indentation",
            end.trim_end(),
            start.trim_end()
        )
        .into());
    }
    Ok((opening.end..closing.start, indent))
}
