//! The checks that the documents' relative links resolve and that citations of code on GitHub
//! name a commit.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::SOURCES;
use super::markdown::{Anchors, Link, anchors, links};
use crate::Result;
use crate::repo::Repo;
use crate::tidy::links::in_text;

/// The path from the repository's root of `target`, which `document` names relative to its own
/// directory, if it stays below the root.
pub(super) fn resolved(document: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = document.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The problems of the links in `files`, the repository's but for the vendored suites, to code on
/// GitHub at a revision that moves, a branch, a tag or a short SHA, where a citation must show the
/// code that was read. A link to a Markdown document may follow its branch, as the help's links to
/// the guides do.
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

/// Whether `target` is a URL with a scheme, such as `https:` or `mailto:`, which the checks don't
/// fetch, so that CI doesn't depend on the network.
pub(super) fn external(target: &str) -> bool {
    let scheme = target.split_once(':').map(|(scheme, _)| scheme);
    target.starts_with("//")
        || scheme.is_some_and(|scheme| {
            scheme.len() > 1
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
        })
}

/// `text` with each `%` and two hex digits replaced by the byte they encode, as a browser reads a
/// link's path and fragment, or `text` itself if they don't encode UTF-8.
fn decoded(text: &str) -> Cow<'_, str> {
    if !text.contains('%') {
        return Cow::Borrowed(text);
    }
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let hex = after.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(encoded) if byte == b'%' => {
                bytes.push(encoded);
                rest = &after[2..];
            }
            _ => {
                bytes.push(byte);
                rest = after;
            }
        }
    }
    String::from_utf8(bytes).map_or(Cow::Borrowed(text), Cow::Owned)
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
