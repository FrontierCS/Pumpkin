//! The checks that the documents' relative links resolve and that citations of code on GitHub
//! name a commit.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::SOURCES;
use super::anchors::{Anchors, anchors};
use crate::Result;
use crate::markdown::{Link, decoded, external, links, resolved};
use crate::repo::Repo;
use crate::tidy::links::in_text;

/// The problems of the links in `files`, the repository's but for the vendored suites, to code on
/// GitHub at a revision that moves, a branch, a tag or a short SHA, where a citation must show the
/// code that was read. A link to a Markdown document may follow its branch.
pub(super) fn check(repo: &Repo<'_>, files: &[String]) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for path in files {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str());
        let text = |extension| SOURCES.contains(&extension) || matches!(extension, "md" | "toml");
        if !extension.is_some_and(text) || path.starts_with(super::VENDORED) {
            continue;
        }
        problems.extend(in_text(path, &repo.read(path)?));
    }
    Ok(problems)
}

/// The problems of the relative links of `documents`, each a path and its text, as GitHub
/// resolves them: a target that isn't below the repository's root, one that Git doesn't track,
/// and an anchor that no heading of the Markdown document it names has.
pub(super) fn relative(repo: &Repo<'_>, documents: &[(String, String)]) -> Result<Vec<String>> {
    let tracked = repo.git(["ls-files", "-z", "--cached"])?;
    let files: BTreeSet<&str> = (tracked.split('\0'))
        .filter(|path| !path.is_empty() && repo.has(path))
        .collect();
    let directories: BTreeSet<&str> = (files.iter())
        .flat_map(|path| path.match_indices('/').map(|(at, _)| &path[..at]))
        .collect();
    let mut headings: BTreeMap<String, Anchors> = (documents.iter())
        .map(|(path, text)| (path.clone(), anchors(text)))
        .collect();
    let mut problems = Vec::new();
    for (document, text) in documents {
        for Link {
            line,
            column,
            target,
            ..
        } in links(text)
        {
            if external(target) {
                continue;
            }
            let at = format!("{document}:{line}:{column}: a link to `{target}`");
            let (path, anchor) = target.split_once('#').unwrap_or((target, ""));
            let path = decoded(&path[..path.find('?').unwrap_or(path.len())]);
            let anchor = decoded(anchor);
            let file = if path.is_empty() {
                document.clone()
            } else if let Some(file) = resolved(document, &path) {
                file
            } else {
                problems.push(format!(
                    "{at}, which isn't a path from this document to a file of the repository: \
                     write one relative to this document"
                ));
                continue;
            };
            // The root resolves to the empty path.
            let directory = file.is_empty() || directories.contains(file.as_str());
            if !directory && !files.contains(file.as_str()) {
                problems.push(format!(
                    "{at}, but Git tracks no `{file}`: correct the path, which is relative to \
                     this document, stage a new file with `git add`, or remove the link"
                ));
                continue;
            }
            if anchor.is_empty() || directory || Path::new(&file).extension() != Some("md".as_ref())
            {
                continue;
            }
            let anchors = match headings.entry(file.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(anchors(&repo.read(&file)?)),
            };
            if !anchors.may_name(&anchor) {
                problems.push(format!(
                    "{at}, but `{file}` has no heading whose anchor is `{anchor}`: link a \
                     heading by the anchor GitHub derives from its text, or remove the anchor"
                ));
            }
        }
    }
    Ok(problems)
}

/// The problems of the pages of `docs/` that the code names in `literals`, as `page.md` or
/// `page.md#anchor`, which a command's help and refusals show: a page that isn't one, and an anchor
/// that none of its headings has.
pub(super) fn named(documents: &[(String, String)], literals: &BTreeSet<String>) -> Vec<String> {
    let named = literals.iter().filter(|literal| {
        let (page, anchor) = literal.split_once('#').unwrap_or((literal, ""));
        let stem = page.strip_suffix(".md").unwrap_or_default();
        let word = |text: &str| text.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
        stem.starts_with(|c: char| c.is_ascii_lowercase()) && word(stem) && word(anchor)
    });
    let mut problems = Vec::new();
    for literal in named {
        let (page, anchor) = literal.split_once('#').unwrap_or((literal, ""));
        let path = format!("docs/{page}");
        let found = documents.iter().find(|(document, _)| *document == path);
        match found {
            None => problems.push(format!(
                "the code names the page `{literal}`, but `{path}` isn't a page: name one"
            )),
            Some((_, text)) if !anchor.is_empty() && !anchors(text).may_name(anchor) => {
                problems.push(format!(
                    "the code names `{literal}`, but no heading of `{path}` has the anchor \
                     `{anchor}`: name a heading's"
                ));
            }
            Some(_) => {}
        }
    }
    problems
}
