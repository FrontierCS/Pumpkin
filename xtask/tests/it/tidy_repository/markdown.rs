//! The links and heading anchors of a Markdown document, as GitHub renders it.
//!
//! Fenced code blocks and front matter hold neither, and a code span, an indented code block and
//! an HTML comment hold no link.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::figures::attribute;

/// A link's target as the document writes it.
pub(super) struct Link<'a> {
    pub(super) line: usize,
    /// Where the target starts, counted in characters from 1.
    pub(super) column: usize,
    pub(super) target: &'a str,
    /// Whether an image embeds the target.
    pub(super) image: bool,
}

/// The links of `text`: inline links and images, reference definitions, and the targets of
/// `<a href>` and `<img src>`, in the order they start.
pub(super) fn links(text: &str) -> Vec<Link<'_>> {
    let mut links = Vec::new();
    let mut comment = None;
    for (line, content) in uncoded_lines(text) {
        let spans = code_spans(content);
        let hidden = comments(content, &spans, &mut comment);
        let outside = |at: usize| !spans.iter().chain(&hidden).any(|span| span.contains(&at));
        let mut found = Vec::new();
        let openers = content.match_indices("](").filter(|&(at, _)| outside(at));
        for (at, _) in openers {
            let image =
                opener(content, at, &spans).is_some_and(|open| content[..open].ends_with('!'));
            found.push((destination(&content[at + 2..]), image));
        }
        let defined = definition(content).filter(|target| outside(offset(content, target)));
        found.extend(defined.map(|target| (target, false)));
        let tags = content.match_indices('<').filter(|&(at, _)| outside(at));
        for (at, _) in tags {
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
fn offset(line: &str, part: &str) -> usize {
    part.as_ptr() as usize - line.as_ptr() as usize
}

/// The anchors of a Markdown document: those GitHub gives its headings, and the `id` or `name`
/// of each `<a>` tag.
pub(super) struct Anchors {
    /// Each anchor, but for those of the headings in `unsure`.
    known: BTreeSet<String>,
    /// The anchor of each heading not in `unsure`, before a repeat's suffix.
    bases: BTreeSet<String>,
    /// The headings that hold a character outside ASCII, each as [`slugged`] gives it.
    unsure: Vec<Vec<Slugged>>,
}

impl Anchors {
    /// Whether `anchor` names one of them, or may name one of the headings in `unsure`. Such a
    /// heading may share its anchor with others, which shifts their suffixes, so while there is
    /// one, a known anchor with any suffix may name a heading too.
    pub(super) fn may_name(&self, anchor: &str) -> bool {
        if self.known.contains(anchor) {
            return true;
        }
        if self.unsure.is_empty() {
            return false;
        }
        let base = anchor
            .rsplit_once('-')
            .filter(|(_, count)| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
            .map(|(base, _)| base);
        [Some(anchor), base].into_iter().flatten().any(|name| {
            self.bases.contains(name) || self.unsure.iter().any(|heading| may_slug(heading, name))
        })
    }
}

pub(super) fn anchors(text: &str) -> Anchors {
    // The number of headings so far with each anchor, as github-slugger counts them:
    // https://github.com/Flet/github-slugger/blob/3461c4350868329c8530904d170358bca1d31448/index.js#L34-L47
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut bases = BTreeSet::new();
    let mut unsure = Vec::new();
    for heading in headings(text) {
        let slugged = slugged(&heading);
        let Some(base) = (slugged.iter())
            .map(|part| match part {
                Slugged::Kept(c) => Some(*c),
                Slugged::Either(_) => None,
            })
            .collect::<Option<String>>()
        else {
            unsure.push(slugged);
            continue;
        };
        let mut anchor = base.clone();
        while seen.contains_key(&anchor) {
            let count = seen.entry(base.clone()).or_default();
            *count += 1;
            anchor = format!("{base}-{count}");
        }
        seen.insert(anchor, 0);
        bases.insert(base);
    }
    let mut known: BTreeSet<String> = seen.into_keys().collect();
    for (_, line) in prose_lines(text) {
        for (at, _) in line.match_indices("<a") {
            let attributes = &line[at + 2..];
            let attributes = &attributes[..attributes.find('>').unwrap_or(attributes.len())];
            if attributes.starts_with(char::is_whitespace) {
                let named = ["id", "name"].map(|key| attribute(attributes, key));
                known.extend(named.into_iter().flatten().map(str::to_owned));
            }
        }
    }
    Anchors {
        known,
        bases,
        unsure,
    }
}

/// What becomes of a character of a heading's lowercase text in its anchor.
enum Slugged {
    /// It is kept as this, as a space becomes a hyphen.
    Kept(char),
    /// It is kept, or dropped.
    Either(char),
}

/// What becomes of each character of `text`, a heading's, in GitHub's anchor for it: lowercase,
/// an ASCII letter, digit, hyphen or underscore is kept, a space becomes a hyphen, and other ASCII
/// is dropped. A character outside ASCII may be either kept or dropped.
// github-slugger keeps the characters that Unicode 13.0 counts as alphabetic, and drops some
// general categories, such as `Other_Number` and `Symbol`. The standard library has neither
// table, and `char`'s methods follow a later Unicode:
// https://github.com/Flet/github-slugger/blob/3461c4350868329c8530904d170358bca1d31448/index.js#L73-L77
// https://github.com/Flet/github-slugger/blob/3461c4350868329c8530904d170358bca1d31448/script/generate-regex.js#L9-L54
fn slugged(text: &str) -> Vec<Slugged> {
    let lower = text.to_lowercase();
    let kept = |c: char| match c {
        ' ' => Some(Slugged::Kept('-')),
        c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') => Some(Slugged::Kept(c)),
        c if c.is_ascii() => None,
        c => Some(Slugged::Either(c)),
    };
    lower.chars().filter_map(kept).collect()
}

/// Whether `anchor` may be the anchor that `heading` slugs to.
fn may_slug(heading: &[Slugged], anchor: &str) -> bool {
    let anchor: Vec<char> = anchor.chars().collect();
    // Which prefixes of `anchor` the parts so far may slug to.
    let mut reached = vec![false; anchor.len() + 1];
    reached[0] = true;
    for part in heading {
        let mut next = vec![false; anchor.len() + 1];
        let positions = reached.iter().enumerate().filter(|(_, reached)| **reached);
        for (at, _) in positions {
            let (Slugged::Kept(c) | Slugged::Either(c)) = part;
            if anchor.get(at) == Some(c) {
                next[at + 1] = true;
            }
            if matches!(part, Slugged::Either(_)) {
                next[at] = true;
            }
        }
        reached = next;
    }
    reached[anchor.len()]
}

/// The text of each heading of `text`, ATX or setext, as GitHub renders it.
fn headings(text: &str) -> Vec<String> {
    let mut headings = Vec::new();
    // The lines of the paragraph so far, which a setext underline makes a heading.
    let mut paragraph: Vec<&str> = Vec::new();
    // Whether the paragraph can be one: a list item, a table or HTML can't.
    let mut plain = true;
    let mut last = 0;
    for (number, line) in prose_lines(text) {
        if number != last + 1 {
            paragraph.clear();
        }
        last = number;
        let line = unquoted(line);
        let underline = !line.is_empty()
            && (line.bytes().all(|b| b == b'=') || line.bytes().all(|b| b == b'-'));
        if line.is_empty() {
            paragraph.clear();
        } else if let Some(content) = atx(line) {
            headings.push(rendered(content));
            paragraph.clear();
        } else if underline {
            if plain && !paragraph.is_empty() {
                headings.push(rendered(&paragraph.join("\n")));
            }
            paragraph.clear();
        } else {
            if paragraph.is_empty() {
                plain = !(item(line) || line.starts_with(['|', '<']));
            }
            paragraph.push(line);
        }
    }
    headings
}

/// `line` without its indentation and blockquote markers, or its trailing whitespace.
fn unquoted(line: &str) -> &str {
    line.trim_start_matches(|c: char| c == '>' || c.is_whitespace())
        .trim_end()
}

/// The content of `line` if it is an ATX heading, `## Content ##`, without its indentation.
fn atx(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    let rest = &line[hashes..];
    if !(1..=6).contains(&hashes) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let rest = rest.trim();
    let open = rest.trim_end_matches('#');
    let content = if open.is_empty() || open.ends_with([' ', '\t']) {
        open
    } else {
        rest
    };
    Some(content.trim())
}

/// Whether `line`, without its indentation, starts a list item.
fn item(line: &str) -> bool {
    let after_number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = if after_number.len() < line.len() {
        after_number.strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '*', '+'])
    };
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The text that `content`, a heading's inline Markdown, renders: code spans' code, links'
/// text, no images or HTML tags, and an `_` only where it isn't emphasis.
fn rendered(content: &str) -> String {
    let spans = code_spans(content);
    let mut text = String::new();
    let mut at = 0;
    while let Some(c) = content[at..].chars().next() {
        let rest = &content[at..];
        let after = &rest[c.len_utf8()..];
        let before = content[..at].chars().next_back();
        let next = after.chars().next();
        let mut skip = c.len_utf8();
        if let Some(span) = spans.iter().find(|span| span.start == at) {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            text.push_str(code(&content[at + ticks..span.end - ticks]));
            skip = span.len();
        } else if c == '\\' && next.is_some_and(|next| next.is_ascii_punctuation()) {
            text.extend(next);
            skip += 1;
        } else if c == '!' && after.starts_with('[') {
            // An image renders no text, and its alt text is an attribute.
            let close = after.find("](").map(|close| close + 2);
            skip += close.map_or(0, |close| close + destination_len(&after[close..]));
        } else if c == ']' && after.starts_with('(') {
            skip += 1 + destination_len(&after[1..]);
        } else if c == ']' && after.starts_with('[') {
            skip += after.find(']').map_or(0, |close| close + 1);
        } else if c == '<' && after.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/') {
            let tag = &after[..after.find('>').unwrap_or(after.len())];
            // An autolink, `<https://…>`, renders its URL.
            if !tag.contains(char::is_whitespace) && tag.contains([':', '@']) {
                text.push_str(tag);
            }
            skip += (tag.len() + 1).min(after.len());
        } else if c == '&'
            && let Some(end) = after.find(';').filter(|&end| {
                end > 0
                    && after[..end]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'#')
            })
        {
            text.extend(entity(&after[..end]));
            skip += end + 1;
        } else if c == '_' {
            let run = rest.len() - rest.trim_start_matches('_').len();
            let next = rest[run..].chars().next();
            let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            // Emphasis has a word on one side only: `snake_case` and a lone ` _ ` are text.
            if word(before) == word(next) {
                text.push_str(&rest[..run]);
            }
            skip = run;
        } else if !matches!(c, '[' | ']' | '*') {
            text.push(c);
        }
        at += skip;
    }
    text
}

/// A code span's text from what its backticks enclose: one space at each end goes, if both
/// ends have one and the code isn't all spaces.
fn code(inner: &str) -> &str {
    match inner
        .strip_prefix(' ')
        .and_then(|inner| inner.strip_suffix(' '))
    {
        Some(stripped) if !inner.trim().is_empty() => stripped,
        _ => inner,
    }
}

/// The character a numeric reference, such as `#x20`, names. A named one, such as `amp`, names
/// punctuation or a space in the documents, which no anchor keeps.
fn entity(name: &str) -> Option<char> {
    let number = name.strip_prefix('#')?;
    let value = match number.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => number.parse(),
    };
    char::from_u32(value.ok()?)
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

/// The length of a link's destination and title at the start of `rest`, which follows the link's
/// `](`, with the `)` that closes them.
fn destination_len(rest: &str) -> usize {
    let mut depth = 0_usize;
    for (at, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return at + 1,
            ')' => depth -= 1,
            _ => {}
        }
    }
    rest.len()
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
fn code_spans(line: &str) -> Vec<Range<usize>> {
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
pub(super) fn prose_lines(text: &str) -> Vec<(usize, &str)> {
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
