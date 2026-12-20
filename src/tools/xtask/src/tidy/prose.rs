//! Code-link and retired-word checks for drafts outside the repository, such as a PR description.

use std::fs;
use std::path::PathBuf;

use stdx::Context as _;

use super::{links, retired};
use crate::Result;

/// Reports each problem with the path as supplied.
pub fn check(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Err("no file to check was given: name one or more".into());
    }
    let mut texts = Vec::new();
    for path in paths {
        let shown = path.display().to_string();
        let text = fs::read_to_string(path).context(format_args!("reading {shown} failed"))?;
        texts.push((shown, text));
    }
    let mut problems: Vec<String> = (texts.iter())
        .flat_map(|(path, text)| links::in_text(path, text))
        .collect();
    problems.extend(retired::in_texts(retired::RULES, &texts));
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n").into())
    }
}
