//! The checks of Rust comments: a marker of unfinished work, code, a line over [`WIDTH`], and a
//! test's `//` block over [`TEST_COMMENT_CAP`].
//!
//! Rust tokens distinguish comments from string literals. A doc comment is a token.
//! Other comments occupy the gaps between tokens.

use std::collections::BTreeMap;
use std::ops::Range;

use proc_macro2::{LineColumn, TokenStream, TokenTree};

const TEST_COMMENT_CAP: usize = 2;

// Rustfmt's `max_width` for code.
const WIDTH: usize = 100;

/// The problems of the `comments` in `tests`, ranges of lines of tests, or right above them: a
/// block of `//` lines over `TEST_COMMENT_CAP`.
pub(super) fn test_comments(
    file: &str,
    comments: &[Comment<'_>],
    tests: &[Range<usize>],
) -> Vec<(LineColumn, String)> {
    let own_line: BTreeMap<usize, LineColumn> = comments
        .iter()
        .filter(|comment| !comment.doc && comment.text.starts_with("//") && comment.alone)
        .map(|comment| {
            let start = position(file, comment.at);
            (start.line, start)
        })
        .collect();
    let mut problems = Vec::new();
    for lines in tests {
        let mut top = lines.start;
        while own_line.contains_key(&(top - 1)) {
            top -= 1;
        }
        // The item's own line holds no `//` comment that starts it, so it ends the last run.
        let mut run: Option<(LineColumn, usize)> = None;
        for line in top..=lines.end {
            if let Some(&start) = own_line.get(&line) {
                run.get_or_insert((start, 0)).1 += 1;
            } else if let Some((start, count)) = run.take()
                && count > TEST_COMMENT_CAP
            {
                problems.push((
                    start,
                    format!(
                        "a test has a `//` block of {count} lines, over the cap of \
                         {TEST_COMMENT_CAP}: keep to a why of a line or two, at the line it \
                         explains"
                    ),
                ));
            }
        }
    }
    problems
}

const MARKERS: [&str; 3] = ["TODO", "FIXME", "XXX"];

/// A comment of a file, with where it starts in the text and whether it documents an item.
pub(super) struct Comment<'a> {
    at: usize,
    text: &'a str,
    doc: bool,
    /// Whether it starts its line, but for indentation.
    alone: bool,
}

impl Comment<'_> {
    /// What is wrong in the comment: a marker of unfinished work, code, and a line over `WIDTH`.
    /// `file` is the text it lies in.
    pub(super) fn problems(&self, file: &str) -> Vec<(LineColumn, String)> {
        let mut problems = Vec::new();
        let part = |c: char| c.is_alphanumeric() || c == '_';
        for marker in MARKERS {
            for (at, _) in self.text.match_indices(marker) {
                let (before, after) = (&self.text[..at], &self.text[at + marker.len()..]);
                // The marker as a word of its own, not inside another.
                if !before.ends_with(part) && !after.starts_with(part) {
                    problems.push((
                        position(file, self.at + at),
                        format!(
                            "a comment holds `{marker}`: open an issue for the work left, and \
                             say a known limit as a why at its code"
                        ),
                    ));
                }
            }
        }
        if let Some(line) = self.text.strip_prefix("//")
            && !self.doc
        {
            // Prose breaks its lines after a `;` too, but not after a call or an index, and
            // doesn't start a line with `let`.
            let line = line.trim();
            let statement = line
                .strip_suffix(';')
                .is_some_and(|code| code.starts_with("let ") || code.ends_with([')', ']', '?']));
            if statement || line.ends_with(['{', '}']) {
                problems.push((
                    position(file, self.at),
                    "a `//` comment holds code: remove it, as Git keeps what was there".to_owned(),
                ));
            }
        }
        let mut at = self.at;
        for line in self.text.split('\n') {
            let start = file[..at].rfind('\n').map_or(0, |newline| newline + 1);
            let end = file[at..]
                .find('\n')
                .map_or(file.len(), |newline| at + newline);
            let columns = file[start..end].chars().count();
            let prose = line.trim_start().trim_start_matches(['/', '*', '!']).trim();
            // Neither a Markdown table's row nor a word, such as a URL, can be wrapped.
            if columns > WIDTH && !prose.starts_with('|') && prose.contains(char::is_whitespace) {
                let line = position(file, start).line;
                problems.push((
                    LineColumn {
                        line,
                        column: WIDTH,
                    },
                    format!(
                        "a line of a comment is {columns} columns, over the cap of {WIDTH}: \
                         wrap it"
                    ),
                ));
            }
            at += line.len() + 1;
        }
        problems
    }
}

/// Each comment in `text`, whose tokens are `tokens`, in order. A doc comment is a token. Any
/// other lies between tokens and starts at a slash there, as a slash outside literals and comments
/// is a punctuation token of its own.
pub(super) fn comments(text: &str, tokens: TokenStream) -> Vec<Comment<'_>> {
    let mut spans = Vec::new();
    literal_and_slash_spans(tokens, &mut spans);
    // Include comments after the last token.
    spans.push(text.len()..text.len());
    let mut comments = Vec::new();
    let comment = |span: Range<usize>, doc: bool| {
        let at = span.start;
        let before = text[..at].rsplit('\n').next();
        Comment {
            at,
            text: &text[span],
            doc,
            alone: before.is_some_and(|before| before.trim().is_empty()),
        }
    };
    let mut end = 0;
    for span in spans {
        let mut between = &text[end..span.start];
        while let Some(start) = between.find('/') {
            let rest = &between[start..];
            let len = if rest.starts_with("/*") {
                block_len(rest)
            } else {
                rest.find('\n').unwrap_or(rest.len())
            };
            let at = span.start - between.len() + start;
            comments.push(comment(at..at + len, false));
            between = &rest[len..];
        }
        let token = &text[span.clone()];
        if token.starts_with("//") || token.starts_with("/*") {
            comments.push(comment(span.clone(), true));
        }
        end = span.end;
    }
    comments
}

/// Visit literals and slash tokens in source order. A doc comment becomes a doc attribute
/// whose string literal spans the original comment.
fn literal_and_slash_spans(tokens: TokenStream, spans: &mut Vec<Range<usize>>) {
    for token in tokens {
        match token {
            TokenTree::Literal(literal) => spans.push(literal.span().byte_range()),
            TokenTree::Punct(punct) if punct.as_char() == '/' => {
                spans.push(punct.span().byte_range());
            }
            TokenTree::Group(group) => literal_and_slash_spans(group.stream(), spans),
            _ => {}
        }
    }
}

/// The length of the block comment that `text` begins with, in which block comments nest.
fn block_len(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(next) = text[at..].find(['/', '*']) {
        at += next;
        if text[at..].starts_with("/*") {
            depth += 1;
            at += 2;
        } else if text[at..].starts_with("*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    unreachable!("the lexer took the text as tokens, so each block comment in it ends")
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
