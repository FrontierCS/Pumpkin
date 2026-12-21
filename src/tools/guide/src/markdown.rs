//! Finding the include and snapshot blocks of a guide.

use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Include,
    Snapshot,
}

pub struct Block<'a> {
    pub kind: Kind,
    pub name: &'a str,
    pub line: usize,
    pub region: Region,
}

const IGNORE: &str = "<!-- prettier-ignore -->\n";

pub struct Region {
    pub body: Range<usize>,
    pub missing_ignore: Option<usize>,
}

impl Region {
    pub fn replace(self, text: &mut String, body: &str) {
        text.replace_range(self.body, body);
        if let Some(at) = self.missing_ignore {
            text.insert_str(at, IGNORE);
        }
    }
}

pub fn blocks(text: &str) -> Result<Vec<Block<'_>>, String> {
    let mut blocks = Vec::new();
    let mut offset = 0;
    let mut fence: Option<&str> = None;
    let mut opening = None;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        let content = line.trim_end();
        let trimmed = content.trim_start_matches(' ');
        if content.len() - trimmed.len() > 3 {
            continue;
        }
        if fenced_line(&mut fence, trimmed) {
            continue;
        }
        if !trimmed.starts_with("<!-- ") {
            continue;
        }
        let marker = line.trim_suffix('\n');
        let number = index + 1;
        for (kind, keyword) in [(Kind::Include, "include"), (Kind::Snapshot, "snapshot")] {
            if trimmed.starts_with(&format!("<!-- {keyword}:")) {
                let name = marker
                    .strip_prefix(&format!("<!-- {keyword}: "))
                    .and_then(|s| s.strip_suffix(" -->"))
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("line {number}: malformed {keyword} marker"))?;
                if let Some((_, previous, _, _)) = opening {
                    return Err(format!(
                        "line {number}: close `{previous}` before opening `{name}`"
                    ));
                }
                opening = Some((kind, name, offset, number));
                break;
            }
            if trimmed.starts_with(&format!("<!-- end{keyword}")) {
                let Some((opened, name, from, line)) = opening.take() else {
                    return Err(format!("line {number}: end{keyword} has no opening marker"));
                };
                if opened != kind || marker != format!("<!-- end{keyword} -->") {
                    return Err(format!(
                        "line {number}: incorrect closing marker for `{name}`"
                    ));
                }
                let region = region(&text[from..start], from).ok_or_else(|| {
                    format!("line {number}: `{name}` must contain one fenced block or pipe table")
                })?;
                if kind == Kind::Snapshot
                    && blocks
                        .iter()
                        .any(|b: &Block<'_>| b.kind == kind && b.name == name)
                {
                    return Err(format!("line {number}: duplicate snapshot `{name}`"));
                }
                blocks.push(Block {
                    kind,
                    name,
                    line,
                    region,
                });
                break;
            }
        }
    }
    if let Some((_, name, _, _)) = opening {
        return Err(format!("missing closing marker for `{name}`"));
    }
    Ok(blocks)
}

fn fenced_line<'a>(fence: &mut Option<&'a str>, line: &'a str) -> bool {
    if let Some(delimiter) = *fence {
        if line.starts_with(delimiter) && line.bytes().all(|b| b == delimiter.as_bytes()[0]) {
            *fence = None;
        }
        return true;
    }
    if line.starts_with("```") || line.starts_with("~~~") {
        let width = line
            .bytes()
            .take_while(|b| *b == line.as_bytes()[0])
            .count();
        let (delimiter, info) = line.split_at(width);
        if delimiter.starts_with('~') || !info.contains('`') {
            *fence = Some(delimiter);
        }
        return true;
    }
    false
}

fn region(section: &str, from: usize) -> Option<Region> {
    let inner = section.strip_prefix('\n')?.strip_suffix('\n')?;
    let start = from + 1;
    let (content, start, missing_ignore) = match inner.strip_prefix(IGNORE) {
        Some(content) => (content, start + IGNORE.len(), None),
        None => (inner, start, Some(start)),
    };
    if content.starts_with('|') {
        let mut rows = content.lines();
        let row = |line: &str| line.starts_with('|') && line.ends_with('|');
        if !row(rows.next()?) {
            return None;
        }
        let separator = rows.next()?;
        if !row(separator)
            || !separator.trim_matches('|').split('|').all(|cell| {
                let dashes = cell.trim().trim_matches(':');
                dashes.len() >= 3 && dashes.bytes().all(|b| b == b'-')
            })
            || !row(rows.next()?)
            || !rows.all(row)
        {
            return None;
        }
        return Some(Region {
            body: start..start + content.len(),
            missing_ignore,
        });
    }
    let (opening, rest) = content.split_once('\n')?;
    let language = opening.strip_prefix("```")?;
    let body = rest.strip_suffix("```\n")?;
    if language.contains('`')
        || body
            .lines()
            .any(|line| line.trim_start().starts_with("```"))
    {
        return None;
    }
    let start = start + opening.len() + 1;
    Some(Region {
        body: start..start + body.len(),
        missing_ignore,
    })
}
