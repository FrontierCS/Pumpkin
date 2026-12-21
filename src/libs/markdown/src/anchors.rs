//! The heading anchors of a Markdown document, as GitHub renders it.

use std::collections::{BTreeMap, BTreeSet};

use crate::{attribute, code_spans, item, offset, prose_lines, unquoted};

/// The anchors of a Markdown document: those GitHub gives its headings, and the `id` or `name`
/// of each `<a>` tag.
pub struct Anchors {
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
    pub fn may_name(&self, anchor: &str) -> bool {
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

pub fn anchors(text: &str) -> Anchors {
    index(text, |_, _| {})
}

/// Includes the heading and its subsections, up to the next heading of the same or higher rank.
/// Only headings with an unambiguous ASCII slug can be selected.
pub fn section<'a>(text: &'a str, anchor: &str) -> Option<&'a str> {
    let mut found = None;
    let mut end = text.len();
    index(text, |heading, name| {
        if let Some((_, level)) = found {
            if heading.level <= level {
                end = end.min(heading.start);
            }
        } else if name == Some(anchor) {
            found = Some((heading.start, heading.level));
        }
    });
    found.map(|(start, _)| &text[start..end])
}

fn index(text: &str, mut visit: impl FnMut(&Heading, Option<&str>)) -> Anchors {
    // The number of headings so far with each anchor, as github-slugger counts them:
    // https://github.com/Flet/github-slugger/blob/3461c4350868329c8530904d170358bca1d31448/index.js#L34-L47
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut bases = BTreeSet::new();
    let mut unsure = Vec::new();
    for heading in headings(text) {
        let slugged = slugged(&heading.title);
        let Some(base) = (slugged.iter())
            .map(|part| match part {
                Slugged::Kept(c) => Some(*c),
                Slugged::Either(_) => None,
            })
            .collect::<Option<String>>()
        else {
            visit(&heading, None);
            unsure.push(slugged);
            continue;
        };
        let mut anchor = base.clone();
        while seen.contains_key(&anchor) {
            let count = seen.entry(base.clone()).or_default();
            *count += 1;
            anchor = format!("{base}-{count}");
        }
        visit(&heading, Some(&anchor));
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
        for (at, _) in reached.iter().enumerate().filter(|(_, reached)| **reached) {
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

struct Heading {
    start: usize,
    level: usize,
    title: String,
}

fn headings(text: &str) -> Vec<Heading> {
    let mut headings = Vec::new();
    // The lines of the paragraph so far, which a setext underline makes a heading.
    let mut paragraph: Vec<&str> = Vec::new();
    // Whether the paragraph can be one: a list item, a table or HTML can't.
    let mut plain = true;
    let mut last = 0;
    let mut start = 0;
    for (number, line) in prose_lines(text) {
        if number != last + 1 {
            paragraph.clear();
        }
        last = number;
        let at = offset(text, line);
        let line = unquoted(line);
        let underline = !line.is_empty()
            && (line.bytes().all(|b| b == b'=') || line.bytes().all(|b| b == b'-'));
        if line.is_empty() {
            paragraph.clear();
        } else if let Some((level, content)) = atx(line) {
            headings.push(Heading {
                start: at,
                level,
                title: rendered(content),
            });
            paragraph.clear();
        } else if underline {
            if plain && !paragraph.is_empty() {
                headings.push(Heading {
                    start,
                    level: if line.starts_with('=') { 1 } else { 2 },
                    title: rendered(&paragraph.join("\n")),
                });
            }
            paragraph.clear();
        } else {
            if paragraph.is_empty() {
                start = at;
                plain = !(item(line) || line.starts_with(['|', '<']));
            }
            paragraph.push(line);
        }
    }
    headings
}

/// The content of `line` if it is an ATX heading, `## Content ##`, without its indentation.
fn atx(line: &str) -> Option<(usize, &str)> {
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
    Some((hashes, content.trim()))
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
