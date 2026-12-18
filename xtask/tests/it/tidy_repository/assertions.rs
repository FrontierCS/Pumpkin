//! The checks that an `unreachable!` says why only a bug reaches it, and that no assertion is one
//! that release builds skip.

use proc_macro2::{Delimiter, LineColumn, TokenStream, TokenTree};

/// What is wrong with the assertions in `tokens` and in each group of them, but in attributes.
pub(super) fn check(tokens: TokenStream) -> Vec<(LineColumn, String)> {
    let mut problems = Vec::new();
    walk(tokens, &mut problems);
    problems
}

fn walk(tokens: TokenStream, problems: &mut Vec<(LineColumn, String)>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut at = 0;
    while at < tokens.len() {
        if let Some(len) = attribute_len(&tokens[at..]) {
            at += len;
            continue;
        }
        if let [
            TokenTree::Ident(name),
            TokenTree::Punct(bang),
            TokenTree::Group(args),
            ..,
        ] = &tokens[at..]
            && bang.as_char() == '!'
        {
            let name_text = name.to_string();
            if name_text == "unreachable" && args.stream().is_empty() {
                problems.push((
                    name.span().start(),
                    "`unreachable!` has no message: say in one why only a bug can reach it"
                        .to_owned(),
                ));
            } else if let Some(kept) = name_text.strip_prefix("debug_")
                && matches!(kept, "assert" | "assert_eq" | "assert_ne")
            {
                problems.push((
                    name.span().start(),
                    format!(
                        "`{name_text}!` is skipped by release builds: use `{kept}!`, which \
                         guards the real run too"
                    ),
                ));
            }
        }
        if let TokenTree::Group(group) = &tokens[at] {
            walk(group.stream(), problems);
        }
        at += 1;
    }
}

/// How many tokens the attribute that `tokens` begin with takes, `#` and its bracketed group, with
/// a `!` between them for an inner one, if they begin with one.
fn attribute_len(tokens: &[TokenTree]) -> Option<usize> {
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
    (hash.as_char() == '#' && group.delimiter() == Delimiter::Bracket).then_some(len)
}
