//! The check for words that Pumpkin avoids, which [`RULES`] lists with what to write instead and
//! where each is right. A word is a run of letters, digits and `_`, split as an
//! identifier is, so it is found alike in prose, a string and a name. A URL's words are left out,
//! because they name what the URL links.

use std::collections::BTreeSet;

use super::{split, stem};

#[path = "retired_words.rs"]
mod retired_words;
pub use retired_words::RULES;

pub const RULES_PATH: &str = "src/tools/xtask/src/tidy/retired_words.rs";

pub struct Retired {
    /// One lowercase word.
    pub word: &'static str,
    pub replacement: &'static str,
    /// Directories end in `/`. Other paths identify individual files.
    pub exceptions: &'static [&'static str],
}

fn covers(exception: &str, path: &str) -> bool {
    if exception.ends_with('/') {
        path.starts_with(exception)
    } else {
        path == exception
    }
}

/// Repository path exceptions do not apply to external texts.
pub fn in_texts(retired: &[Retired], texts: &[(String, String)]) -> Vec<String> {
    found(retired, texts, None)
}

/// Returns diagnostics and the pairs of rule and exception indices that matched.
#[cfg(test)]
pub fn in_repository(
    retired: &[Retired],
    files: &[(String, String)],
) -> (Vec<String>, BTreeSet<(usize, usize)>) {
    let mut used = BTreeSet::new();
    let problems = found(retired, files, Some(&mut used));
    (problems, used)
}

fn found(
    retired: &[Retired],
    files: &[(String, String)],
    mut exceptions: Option<&mut BTreeSet<(usize, usize)>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, text) in files {
        if exceptions.is_some() && path == RULES_PATH {
            continue;
        }
        // After ASCII case folding, each stem occurs verbatim in its original identifier.
        let lowercase = text.to_ascii_lowercase();
        if !retired
            .iter()
            .any(|rule| lowercase.contains(stem(rule.word)))
        {
            continue;
        }
        for (index, line) in text.lines().enumerate() {
            for (column, name, word) in words(line) {
                let word_stem = stem(&word);
                for (at, retired) in retired.iter().enumerate() {
                    if word_stem != stem(retired.word) {
                        continue;
                    }
                    if let Some(used) = &mut exceptions
                        && let Some(exception) = retired
                            .exceptions
                            .iter()
                            .position(|exception| covers(exception, path))
                    {
                        used.insert((at, exception));
                        continue;
                    }
                    let line = index + 1;
                    problems.push(format!(
                        "{path}:{line}:{column}: `{name}` holds the retired word `{}`: write `{}`, \
                         as docs/glossary.md does",
                        retired.word, retired.replacement
                    ));
                }
            }
        }
    }
    problems
}

/// Lowercase words with their original identifier and its one-based column.
fn words(line: &str) -> Vec<(usize, &str, String)> {
    let mut words = Vec::new();
    let mut column = 0;
    let mut start: Option<(usize, usize)> = None;
    let mut url = false;
    for (at, c) in line.char_indices().chain([(line.len(), ' ')]) {
        column += 1;
        if c.is_whitespace() {
            url = false;
        } else if line[at..].starts_with("://") {
            url = true;
            start = None;
        }
        let part = c.is_alphanumeric() || c == '_';
        match start {
            None if part && !url => start = Some((at, column)),
            Some((from, first)) if !part => {
                let name = &line[from..at];
                words.extend(split(name).into_iter().map(|word| (first, name, word)));
                start = None;
            }
            _ => {}
        }
    }
    words
}
