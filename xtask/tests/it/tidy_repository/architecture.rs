//! The check that the architecture guide is there, and names code rather than linking it.

use std::path::Path;

use super::{links, markdown};

/// The problems of the architecture guide among `documents`: that it is missing, or that it links
/// code, which it names in backticks instead.
pub(super) fn check(documents: &[(String, String)]) -> Vec<String> {
    const PATH: &str = "docs/architecture.md";
    let Some((_, text)) = documents.iter().find(|(path, _)| path == PATH) else {
        return vec![format!(
            "{PATH}: the architecture guide is missing: restore it, or give this check its new path"
        )];
    };
    let mut problems = Vec::new();
    for markdown::Link {
        line,
        column,
        target,
        image,
    } in markdown::links(text)
    {
        let path = &target[..target.find(['#', '?']).unwrap_or(target.len())];
        let document = Path::new(path).extension() == Some("md".as_ref());
        // An image is the document's own content, which `figures` checks.
        if !image && !path.is_empty() && !document && !links::external(target) {
            problems.push(format!(
                "{PATH}:{line}:{column}: a link to `{target}`, code in the repository: name it \
                 instead, in backticks"
            ));
        }
    }
    problems
}
