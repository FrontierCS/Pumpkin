//! The links of a Markdown document, as GitHub renders it, and the paths they lead to.
//!
//! Fenced code blocks and front matter hold no link, nor do a code span, an indented code block
//! and an HTML comment.

use std::borrow::Cow;
use std::ops::Range;

pub(crate) const SHIPPED: [&str; 2] = ["README.md", "docs"];

pub(crate) const UNSHIPPED: [&str; 1] = ["docs/dev"];

/// A link's target as the document writes it.
pub(crate) struct Link<'a> {
    pub(crate) line: usize,
    /// Where the target starts, counted in characters from 1.
    pub(crate) column: usize,
    pub(crate) target: &'a str,
    /// Whether an image embeds the target.
    pub(crate) image: bool,
}

/// The links of `text`: inline links and images, reference definitions, and the targets of
/// `<a href>` and `<img src>`, in the order they start.
pub(crate) fn links(text: &str) -> Vec<Link<'_>> {
    let mut links = Vec::new();
    let mut comment = None;
    for (line, content) in uncoded_lines(text) {
        let spans = code_spans(content);
        let hidden = comments(content, &spans, &mut comment);
        let outside = |at: usize| !spans.iter().chain(&hidden).any(|span| span.contains(&at));
        let mut found = Vec::new();
        for (at, _) in content.match_indices("](").filter(|&(at, _)| outside(at)) {
            let image =
                opener(content, at, &spans).is_some_and(|open| content[..open].ends_with('!'));
            found.push((destination(&content[at + 2..]), image));
        }
        let defined = definition(content).filter(|target| outside(offset(content, target)));
        found.extend(defined.map(|target| (target, false)));
        for (at, _) in content.match_indices('<').filter(|&(at, _)| outside(at)) {
            let tag = &content[at + 1..];
            let tag = &tag[..tag.find('>').unwrap_or(tag.len())];
            let (attributes, key) = if let Some(rest) = tag.strip_prefix("img") {
                (rest, "src")
            } else if let Some(rest) = tag.strip_prefix('a') {
                (rest, "href")
            } else {
                continue;
            };
            if attributes.starts_with(char::is_whitespace)
                && let Some(target) = attribute(attributes, key)
            {
                found.push((target, key == "src"));
            }
        }
        found.sort_by_key(|&(target, _)| offset(content, target));
        for (target, image) in found {
            links.push(Link {
                line,
                column: content[..offset(content, target)].chars().count() + 1,
                target,
                image,
            });
        }
    }
    links
}

/// The byte offset in `line` of `part`, a slice of it.
pub(crate) fn offset(line: &str, part: &str) -> usize {
    part.as_ptr() as usize - line.as_ptr() as usize
}

/// The path from the repository's root of `target`, which `document` names relative to its own
/// directory, if it stays below the root.
pub(crate) fn resolved(document: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = document.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Whether `target` is a URL with a scheme, such as `https:` or `mailto:`, which the checks don't
/// fetch, so that CI doesn't depend on the network.
pub(crate) fn external(target: &str) -> bool {
    let scheme = target.split_once(':').map(|(scheme, _)| scheme);
    target.starts_with("//")
        || scheme.is_some_and(|scheme| {
            scheme.len() > 1
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
        })
}

/// `text` with each `%` and two hex digits replaced by the byte they encode, as a browser reads a
/// link's path and fragment, or `text` itself if they don't encode UTF-8.
pub(crate) fn decoded(text: &str) -> Cow<'_, str> {
    if !text.contains('%') {
        return Cow::Borrowed(text);
    }
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let hex = after.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(encoded) if byte == b'%' => {
                bytes.push(encoded);
                rest = &after[2..];
            }
            _ => {
                bytes.push(byte);
                rest = after;
            }
        }
    }
    String::from_utf8(bytes).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// The value of the attribute `name` that `tag`, the inside of an HTML tag after its name, gives
/// in double quotes.
pub(crate) fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let opening = format!("{name}=\"");
    tag.match_indices(&opening).find_map(|(at, _)| {
        if !tag[..at].ends_with(char::is_whitespace) {
            return None;
        }
        let value = &tag[at + opening.len()..];
        value.find('"').map(|end| &value[..end])
    })
}

/// `line` without its indentation and blockquote markers, or its trailing whitespace.
pub(crate) fn unquoted(line: &str) -> &str {
    line.trim_start_matches(|c: char| c == '>' || c.is_whitespace())
        .trim_end()
}

/// Whether `line`, without its indentation, starts a list item.
pub(crate) fn item(line: &str) -> bool {
    let after_number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = if after_number.len() < line.len() {
        after_number.strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '*', '+'])
    };
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The target at the start of `rest`, which follows a link's `](`: in angle brackets, or up to
/// a space or the `)` that closes the link.
fn destination(rest: &str) -> &str {
    let rest = rest.trim_start();
    if let Some(inner) = rest.strip_prefix('<') {
        return &inner[..inner.find('>').unwrap_or(inner.len())];
    }
    let mut depth = 0_usize;
    for (at, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return &rest[..at],
            ')' => depth -= 1,
            c if c.is_whitespace() => return &rest[..at],
            _ => {}
        }
    }
    rest
}

/// The byte offset of the `[` that opens the link text closed at `close` in `line`, outside the
/// code `spans`.
fn opener(line: &str, close: usize, spans: &[Range<usize>]) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, c) in line[..close].char_indices().rev() {
        if spans.iter().any(|span| span.contains(&at)) {
            continue;
        }
        match c {
            ']' => depth += 1,
            '[' if depth == 0 => return Some(at),
            '[' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The target of the reference definition `[label]: target` that `line` holds, if it holds one.
/// A footnote's definition, `[^label]: text`, isn't a link.
fn definition(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let label = line[indent..].strip_prefix('[').filter(|_| indent <= 3)?;
    let close = label.find("]:")?;
    if close == 0 || label.starts_with('^') || label[..close].contains(['[', ']']) {
        return None;
    }
    let target = destination(&label[close + 2..]);
    (!target.is_empty()).then_some(target)
}

/// The byte ranges of `line`'s code spans, backticks included: a run of backticks to the next
/// run of as many.
pub(crate) fn code_spans(line: &str) -> Vec<Range<usize>> {
    let run = |at: usize| line.len() - line[at..].trim_start_matches('`').len() - at;
    let mut spans = Vec::new();
    let mut at = 0;
    while let Some(found) = line[at..].find('`') {
        let start = at + found;
        let ticks = run(start);
        let mut search = start + ticks;
        at = search;
        while let Some(found) = line[search..].find('`') {
            let end = search + found;
            if run(end) == ticks {
                spans.push(start..end + ticks);
                at = end + ticks;
                break;
            }
            search = end + run(end);
        }
    }
    spans
}

/// The lines of [`prose_lines`] outside indented code blocks. A list item's content may be
/// indented as far as its text, so a code block in it is indented four columns further.
fn uncoded_lines(text: &str) -> Vec<(usize, &str)> {
    let mut lines = Vec::new();
    // The column of the text of the list item that the lines so far are in.
    let mut list = None;
    // Whether the line before may be followed by an indented code block: a blank line, or one of
    // the block itself.
    let mut opens = true;
    let mut previous = 0;
    for (number, line) in prose_lines(text) {
        // A fenced code block was between, which an indented one may follow.
        opens |= number != previous + 1;
        previous = number;
        if line.trim().is_empty() {
            opens = true;
            lines.push((number, line));
            continue;
        }
        let indent = columns(line);
        if opens && indent >= list.unwrap_or(0) + 4 {
            continue;
        }
        let blank = opens;
        opens = false;
        let rest = line.trim_start();
        if item(rest) {
            let marker = rest.find([' ', '\t']).unwrap_or(rest.len());
            let gap = columns(&rest[marker..]).clamp(1, 4);
            list = Some(indent + marker + gap);
        } else if blank && list.is_some_and(|list| indent < list) {
            list = None;
        }
        lines.push((number, line));
    }
    lines
}

/// The columns that `line`'s indentation spans, with a tab to the next multiple of four.
fn columns(line: &str) -> usize {
    let mut columns = 0;
    for c in line.chars() {
        match c {
            ' ' => columns += 1,
            '\t' => columns += 4 - columns % 4,
            _ => break,
        }
    }
    columns
}

/// The byte ranges of `line` that HTML comments hide, outside its code `spans`. `open` is whether
/// a comment is open where the line starts and, if so, whether that comment began its line, as
/// only such a comment continues past a blank line. This leaves `open` as it is where `line` ends.
fn comments(line: &str, spans: &[Range<usize>], open: &mut Option<bool>) -> Vec<Range<usize>> {
    let mut hidden = Vec::new();
    if line.trim().is_empty() && *open == Some(false) {
        *open = None;
    }
    let mut at = 0;
    loop {
        let (start, from) = if open.is_some() {
            (at, at)
        } else {
            let found = (line[at..].match_indices("<!--"))
                .map(|(found, _)| at + found)
                .find(|found| !spans.iter().any(|span| span.contains(found)));
            let Some(start) = found else {
                break;
            };
            *open = Some(line[..start].trim().is_empty());
            (start, start + 4)
        };
        let Some(end) = line[from..].find("-->").map(|end| from + end + 3) else {
            hidden.push(start..line.len());
            break;
        };
        hidden.push(start..end);
        *open = None;
        at = end;
    }
    hidden
}

/// The lines of `text` outside its front matter and fenced code blocks, each with its number
/// from 1.
pub(crate) fn prose_lines(text: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = text.lines().collect();
    // GitHub shows front matter, between two `---` lines at the top, as a table.
    let front = (lines.first() == Some(&"---"))
        .then(|| lines.iter().skip(1).position(|line| *line == "---"))
        .flatten()
        .map_or(0, |end| end + 2);
    let mut prose = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in lines.iter().enumerate().skip(front) {
        let line = *line;
        let stripped = unquoted(line);
        let mark = stripped.chars().next().filter(|c| matches!(c, '`' | '~'));
        let count = mark.map_or(0, |mark| {
            stripped.len() - stripped.trim_start_matches(mark).len()
        });
        match (fence, mark) {
            (Some((open, length)), Some(mark)) => {
                if mark == open && count >= length && stripped[count..].trim().is_empty() {
                    fence = None;
                }
            }
            (Some(_), None) => {}
            (None, Some(mark))
                if count >= 3 && !(mark == '`' && stripped[count..].contains('`')) =>
            {
                fence = Some((mark, count));
            }
            (None, _) => prose.push((index + 1, line)),
        }
    }
    prose
}
