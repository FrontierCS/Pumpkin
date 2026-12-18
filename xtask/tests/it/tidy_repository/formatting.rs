//! The checks of what Google's Rust guide asks of formatting beyond rustfmt's options: a literal
//! escapes each invisible character, and a `#[rustfmt::skip]` says why it skips.

use std::ops::RangeInclusive;

use proc_macro2::{Delimiter, Group, LineColumn, Literal, Spacing, TokenStream, TokenTree};

use super::position;

/// The characters that Unicode derives as `Default_Ignorable_Code_Point`, which a renderer shows
/// as nothing: zero-width and bidirectional controls, variation selectors, fillers and tags.
// https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt
const INVISIBLE: [RangeInclusive<char>; 17] = [
    '\u{ad}'..='\u{ad}',
    '\u{34f}'..='\u{34f}',
    '\u{61c}'..='\u{61c}',
    '\u{115f}'..='\u{1160}',
    '\u{17b4}'..='\u{17b5}',
    '\u{180b}'..='\u{180f}',
    '\u{200b}'..='\u{200f}',
    '\u{202a}'..='\u{202e}',
    '\u{2060}'..='\u{206f}',
    '\u{3164}'..='\u{3164}',
    '\u{fe00}'..='\u{fe0f}',
    '\u{feff}'..='\u{feff}',
    '\u{ffa0}'..='\u{ffa0}',
    '\u{fff0}'..='\u{fff8}',
    '\u{1bca0}'..='\u{1bca3}',
    '\u{1d173}'..='\u{1d17a}',
    '\u{e0000}'..='\u{e0fff}',
];

/// What is wrong in `tokens`, those of `file`, and in each group of them.
pub(super) fn check(file: &str, tokens: TokenStream) -> Vec<(LineColumn, String)> {
    let mut problems = Vec::new();
    walk(file, tokens, &mut problems);
    problems
}

fn walk(file: &str, tokens: TokenStream, problems: &mut Vec<(LineColumn, String)>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    // The lines that each attribute of the run of attributes the walk is in spans.
    let mut run: Vec<RangeInclusive<usize>> = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        if let Some((len, group)) = attribute(&tokens[at..]) {
            let start = tokens[at].span().start();
            run.push(start.line..=group.span().end().line);
            if skips(group.stream()) && !reasoned(file, start.line, &run) {
                problems.push((
                    start,
                    "`#[rustfmt::skip]` has no `//` comment above its attributes that says why: \
                     let rustfmt format the code, or skip it only to align a table by hand or \
                     for generated code, and say which in that comment"
                        .to_owned(),
                ));
            }
            walk(file, group.stream(), problems);
            at += len;
            continue;
        }
        run.clear();
        match &tokens[at] {
            TokenTree::Literal(literal) => invisible(file, literal, problems),
            TokenTree::Group(group) => walk(file, group.stream(), problems),
            TokenTree::Ident(_) | TokenTree::Punct(_) => {}
        }
        at += 1;
    }
}

/// The problems of `literal`, one of `file`'s: each character in it that shows as nothing.
fn invisible(file: &str, literal: &Literal, problems: &mut Vec<(LineColumn, String)>) {
    let range = literal.span().byte_range();
    let source = &file[range.clone()];
    // A doc comment is a literal too, which holds no escape.
    if source.starts_with('/') {
        return;
    }
    for (offset, c) in source.char_indices() {
        if INVISIBLE.iter().any(|invisible| invisible.contains(&c)) {
            let code = u32::from(c);
            problems.push((
                position(file, range.start + offset),
                format!(
                    "a literal holds U+{code:04X}, which shows as nothing: write it as the \
                     escape `\\u{{{code:x}}}`, in a literal that isn't raw"
                ),
            ));
        }
    }
}

/// How many tokens the attribute that `tokens` begin with takes, and its bracketed group, if
/// they begin with one.
fn attribute(tokens: &[TokenTree]) -> Option<(usize, &Group)> {
    let [TokenTree::Punct(hash), rest @ ..] = tokens else {
        return None;
    };
    let (len, group) = match rest {
        [TokenTree::Punct(bang), TokenTree::Group(group), ..] if bang.as_char() == '!' => {
            (3, group)
        }
        [TokenTree::Group(group), ..] => (2, group),
        _ => return None,
    };
    (hash.as_char() == '#' && group.delimiter() == Delimiter::Bracket).then_some((len, group))
}

/// Whether the first line of `file` above `line` that none of the `run` of attributes spans is a
/// `//` comment that gives a reason: not empty, not a doc, and not a `SAFETY:` comment.
fn reasoned(file: &str, line: usize, run: &[RangeInclusive<usize>]) -> bool {
    let mut above = line - 1;
    while above > 0 && run.iter().any(|lines| lines.contains(&above)) {
        above -= 1;
    }
    let Some(text) = above
        .checked_sub(1)
        .and_then(|index| file.lines().nth(index))
    else {
        return false;
    };
    let Some(comment) = text.trim_start().strip_prefix("//") else {
        return false;
    };
    let doc = (comment.starts_with('/') && !comment.starts_with("//")) || comment.starts_with('!');
    let comment = comment.trim();
    !doc && !comment.is_empty() && !comment.starts_with("SAFETY:")
}

/// Whether `tokens`, an attribute's, name rustfmt's `skip`, under a `cfg_attr` too.
fn skips(tokens: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    tokens.iter().enumerate().any(|(at, token)| match token {
        TokenTree::Ident(name) if name == "rustfmt_skip" => true,
        TokenTree::Ident(name) if name == "rustfmt" => matches!(
            &tokens[at + 1..],
            [TokenTree::Punct(first), TokenTree::Punct(second), TokenTree::Ident(skip), ..]
                if first.as_char() == ':'
                    && first.spacing() == Spacing::Joint
                    && second.as_char() == ':'
                    && skip == "skip"
        ),
        TokenTree::Group(group) => skips(group.stream()),
        TokenTree::Ident(_) | TokenTree::Punct(_) | TokenTree::Literal(_) => false,
    })
}
