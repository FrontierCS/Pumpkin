use std::path::Path;

use crate::markdown::{Link, external, links, resolved};

const CONTRIBUTORS: &str = "docs/dev";

pub(super) fn check(documents: &[(String, String)]) -> Vec<String> {
    let users = documents.iter().filter(|(path, _)| {
        path == "README.md"
            || path.starts_with("docs/examples/")
            || path
                .strip_prefix("docs/")
                .is_some_and(|name| !name.contains('/'))
    });
    let mut problems = Vec::new();
    for (document, text) in users {
        for Link {
            line,
            column,
            target,
            image,
        } in links(text)
        {
            let path = &target[..target.find(['#', '?']).unwrap_or(target.len())];
            let file = resolved(document, path).filter(|_| !external(target));
            if file.is_some_and(|file| Path::new(&file).starts_with(CONTRIBUTORS)) {
                let what = if image { "an image of" } else { "a link to" };
                problems.push(format!(
                    "{document}:{line}:{column}: {what} `{target}`, a contributors' file in \
                     `{CONTRIBUTORS}/`, from a users' page: move what its readers need into the \
                     users' pages, or remove it"
                ));
            }
        }
    }
    problems
}
