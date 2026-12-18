//! The repository lint, `repository_tidy`. It walks the repository's files once and hands each to
//! the checks of the modules below, one for each rule or family of rules.
//!
//! Google's Rust guide asks that a module with submodules hold only their declarations and
//! re-exports. This one also holds the walk, the helpers its checks share and the list of checks,
//! because CI and the testing guide name the test by its path.

use std::collections::BTreeSet;
use std::path::Path;

use proc_macro2::{LineColumn, TokenStream, TokenTree};

use crate::Result;
use crate::repo::Repo;
use crate::tidy::{document_paths, files, listed, retired};

mod architecture;
mod assertions;
mod ceilings;
mod comments;
mod constructors;
mod docs;
pub(crate) mod exempt;
mod figures;
mod formatting;
mod inference;
pub(crate) mod limits;
mod links;
mod loops;
mod markdown;
mod page;
mod retired_words;
mod snapshots;
mod syntax;
mod test_layout;

const SOURCES: [&str; 8] = ["rs", "star", "js", "css", "html", "py", "sh", "tf"];

/// Where the suites that a third party wrote are vendored, which the checks leave as they are.
const VENDORED: &str = "crates/lang/tests/conformance/";

const INVALID: &str = "the file is not valid Rust here, so it can't be checked: make it valid Rust";

#[test]
fn repository_tidy() {
    let repo = Repo {
        root: Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap(),
    };
    let grown = exempt::grown(&repo, exempt::EXEMPT);
    let mut problems = grown.unwrap_or_else(|error| vec![error.to_string()]);
    if let Err(error) = check(&repo, ceilings::CEILINGS, retired::RULES, exempt::EXEMPT) {
        problems.push(error.to_string());
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

pub(crate) fn check(
    repo: &Repo<'_>,
    ceilings: limits::Ceilings<'_>,
    rules: &[retired::Retired],
    exempt: exempt::List<'_>,
) -> Result<()> {
    let mut problems = Vec::new();
    let mut names = BTreeSet::new();
    let mut literals = BTreeSet::new();
    let mut exempt = exempt::Exempt::new(exempt);
    for path in files(repo, "rs")? {
        let text = repo.read(&path)?;
        let tokens: TokenStream = match text.parse() {
            Ok(tokens) => tokens,
            Err(error) => {
                let LineColumn { line, column } = error.span().start();
                // proc-macro2 counts columns from 0, and editors from 1.
                let column = column + 1;
                problems.push(format!("{path}:{line}:{column}: {INVALID}"));
                continue;
            }
        };
        figures::defined(tokens.clone(), &mut names);
        snapshots::literals(tokens.clone(), &mut literals);
        let comments = comments::comments(&text, tokens.clone());
        let mut found = formatting::check(&text, tokens.clone());
        match syntax::parse(tokens.clone()) {
            Ok(file) => {
                let (mut checked, misused) = exempt::expectations(&file);
                checked.extend([
                    (exempt::Check::Constructors, constructors::check(&file)),
                    (exempt::Check::Inference, inference::check(&file)),
                    (exempt::Check::Loops, loops::check(&file)),
                ]);
                found.extend(exempt.kept(&path, checked));
                found.extend(misused);
            }
            Err(at) => found.push((at, INVALID.to_owned())),
        }
        problems.extend(rust_problems(&path, &text, tokens, &comments, found));
    }
    let listed = listed(repo)?;
    problems.extend(test_layout::test_data(&listed));
    problems.extend(test_layout::test_binaries(&listed));
    let documents = documents(repo)?;
    problems.extend(architecture::check(&documents));
    problems.extend(snapshots::unclaimed(&documents, &literals));
    problems.extend(links::relative(repo, &documents)?);
    problems.extend(limits::check(repo, ceilings, &listed)?);
    problems.extend(links::check(repo, &listed)?);
    problems.extend(page::check(repo, &listed)?);
    problems.extend(retired_words::check(
        rules,
        &texts(repo, &listed, documents)?,
    ));
    names.extend(literals);
    names.extend(figures::packages(repo, &listed)?);
    problems.extend(figures::check(repo, &listed, &names)?);
    problems.extend(exempt.problems());
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n").into())
    }
}

/// The problems of `text`, the Rust file at `path`, whose tokens are `tokens` and whose comments
/// are `comments`, with those `found` already, in the order of their lines.
fn rust_problems(
    path: &str,
    text: &str,
    tokens: TokenStream,
    comments: &[comments::Comment<'_>],
    found: Vec<(LineColumn, String)>,
) -> Vec<String> {
    let mut banned = Vec::new();
    for comment in comments {
        banned.extend(comment.problems(text));
    }
    let docs::Found {
        docs,
        banned: documented,
        tests,
    } = docs::scan(text, tokens.clone());
    banned.extend(documented);
    banned.extend(assertions::check(tokens));
    banned.extend(found);
    banned.extend(comments::test_comments(text, comments, &tests));
    let docs = docs.into_iter().map(|doc| doc.problem(path));
    let banned = banned
        .into_iter()
        .map(|(LineColumn { line, column }, what)| {
            let column = column + 1;
            (line, format!("{path}:{line}:{column}: {what}"))
        });
    let mut found: Vec<(usize, String)> = docs.chain(banned).collect();
    found.sort_by_key(|(line, _)| *line);
    found.into_iter().map(|(_, problem)| problem).collect()
}

fn documents(repo: &Repo<'_>) -> Result<Vec<(String, String)>> {
    document_paths(repo)?
        .into_iter()
        .map(|path| {
            let text = repo.read(&path)?;
            Ok((path, text))
        })
        .collect()
}

/// `documents`, and each of `paths` that is a source file ([`SOURCES`]) but for the vendored
/// suites, each with its text.
fn texts(
    repo: &Repo<'_>,
    paths: &[String],
    documents: Vec<(String, String)>,
) -> Result<Vec<(String, String)>> {
    let mut texts = documents;
    for path in paths {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str());
        let source = extension.is_some_and(|extension| SOURCES.contains(&extension));
        if source && !path.starts_with(VENDORED) {
            texts.push((path.clone(), repo.read(path)?));
        }
    }
    Ok(texts)
}

fn word(token: &TokenTree) -> String {
    match token {
        TokenTree::Ident(word) => word.to_string(),
        TokenTree::Group(_) | TokenTree::Punct(_) | TokenTree::Literal(_) => String::new(),
    }
}

/// The line, from 1, and the column, from 0 in characters, of the byte `at` of `text`.
fn position(text: &str, at: usize) -> LineColumn {
    let before = &text[..at];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    LineColumn {
        line: before.matches('\n').count() + 1,
        column: before[line_start..].chars().count(),
    }
}
