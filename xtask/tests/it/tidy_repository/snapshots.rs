//! The check that a test asserts each snapshot block of the repository's Markdown documents.
//!
//! `guide::assert_snapshot` and `guide::assert_containerd_snapshot` take a block's name as a string
//! literal, so a block whose name no Rust file spells as one has no test to keep it current.

use std::collections::BTreeSet;

use proc_macro2::{TokenStream, TokenTree};

use super::markdown;

/// Adds to `literals` the text of each string literal in `tokens` and the groups in them.
pub(super) fn literals(tokens: TokenStream, literals: &mut BTreeSet<String>) {
    for token in tokens {
        match token {
            TokenTree::Literal(literal) => {
                let literal = literal.to_string();
                if let Some(text) = literal
                    .strip_prefix('"')
                    .and_then(|text| text.strip_suffix('"'))
                {
                    literals.insert(text.to_owned());
                }
            }
            TokenTree::Group(group) => self::literals(group.stream(), literals),
            TokenTree::Ident(_) | TokenTree::Punct(_) => {}
        }
    }
}

/// The problems of `documents`: each snapshot block, outside fenced code, whose name isn't among
/// `literals`.
pub(super) fn unclaimed(
    documents: &[(String, String)],
    literals: &BTreeSet<String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, text) in documents {
        for (line, content) in markdown::prose_lines(text) {
            let Some(name) = content
                .strip_prefix("<!-- snapshot: ")
                .and_then(|rest| rest.strip_suffix(" -->"))
            else {
                continue;
            };
            if !literals.contains(name) {
                problems.push(format!(
                    "{path}:{line}: no test asserts snapshot `{name}`, as no Rust file spells \
                     \"{name}\": pass that name to `guide::assert_snapshot` in the test whose \
                     output the block shows, or remove the block"
                ));
            }
        }
    }
    problems
}
