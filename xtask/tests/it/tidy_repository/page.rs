//! The check that the view's page sets text only through `h.js`, which shows the control
//! characters that a record quotes escaped.

use std::path::Path;

use crate::Result;
use crate::repo::Repo;

const PAGE: &str = "crates/pumpkin/src/view/page/";

const SETTER: &str = "crates/pumpkin/src/view/page/h.js";

/// The classic script, which runs before the page's modules, so it can't import [`SETTER`]. It
/// sets only the page's own words.
const CLASSIC: &str = "crates/pumpkin/src/view/page/scheme.js";

const ASSIGNED: [&str; 8] = [
    "textContent",
    "innerText",
    "innerHTML",
    "outerHTML",
    "nodeValue",
    "title",
    "placeholder",
    "ariaLabel",
];

const CALLED: [&str; 4] = [
    "fillText(",
    "strokeText(",
    "insertAdjacentHTML(",
    "document.write(",
];

const READ: [&str; 4] = ["title", "aria-label", "placeholder", "alt"];

pub(super) fn check(repo: &Repo<'_>, files: &[String]) -> Result<Vec<String>> {
    let script = |path: &&String| Path::new(path.as_str()).extension() == Some("js".as_ref());
    let exempt = |path: &&String| [SETTER, CLASSIC].contains(&path.as_str());
    let scripts =
        (files.iter()).filter(|path| path.starts_with(PAGE) && script(path) && !exempt(path));
    let mut problems = Vec::new();
    for path in scripts {
        let text = repo.read(path)?;
        let code =
            (text.lines().enumerate()).filter(|(_, line)| !line.trim_start().starts_with("//"));
        for (index, line) in code {
            for set in sets(line) {
                problems.push(format!(
                    "{path}:{}: `{set}` sets text, which would show a record's control \
                     characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` \
                     or `label`, which show them escaped",
                    index + 1
                ));
            }
        }
    }
    Ok(problems)
}

fn sets(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for property in ASSIGNED {
        let dotted = format!(".{property}");
        for (at, _) in line.match_indices(&dotted) {
            let after = &line[at + dotted.len()..];
            let whole = !after.starts_with(|c: char| c.is_alphanumeric() || c == '_');
            let rest = after.trim_start();
            let assigned =
                rest.starts_with("+=") || (rest.starts_with('=') && !rest.starts_with("=="));
            if whole && assigned {
                found.push(format!("{dotted} ="));
            }
        }
    }
    found.extend(
        (CALLED.iter())
            .filter(|call| line.contains(**call))
            .map(|call| (*call).to_owned()),
    );
    for name in READ {
        for quote in ['"', '\'', '`'] {
            let call = format!("setAttribute({quote}{name}{quote}");
            if line.contains(&call) {
                found.push(call);
            }
        }
    }
    found
}
