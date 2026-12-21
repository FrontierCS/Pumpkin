use std::path::Path;

use markdown::{Link, external, links, resolved};

use crate::repo::{SHIPPED, UNSHIPPED};

const DEPLOY: &str = "deploy";

pub fn check(documents: &[(String, String)]) -> Vec<String> {
    let users = documents.iter().filter(|(path, _)| {
        path == "README.md"
            || path.starts_with("docs/examples/")
            || path
                .strip_prefix("docs/")
                .is_some_and(|name| !name.contains('/'))
    });
    let shipped = |file: &Path| {
        let unshipped = UNSHIPPED.iter().any(|path| file.starts_with(path));
        let root = file.as_os_str().is_empty();
        root || file.starts_with(DEPLOY)
            || (SHIPPED.iter().any(|path| file.starts_with(path)) && !unshipped)
    };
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
            if file.is_some_and(|file| !shipped(Path::new(&file))) {
                let what = if image { "an image of" } else { "a link to" };
                problems.push(format!(
                    "{document}:{line}:{column}: {what} `{target}`, which a release doesn't ship, \
                     from a users' page, which stands without the source: link `README.md`, \
                     `{DEPLOY}/` or `docs/` but `{}/`, move what its readers need into the users' \
                     pages, or remove it",
                    UNSHIPPED.join("/`, `")
                ));
            }
        }
    }
    problems
}
