//! Bounded iterative XML parser for AWS Query and EC2 Query responses.
//!
//! Keeps zero crate-internal imports so integration tests can include this module directly.

use std::borrow::Cow;

pub(crate) const MAX_XML_DEPTH: usize = 64;

pub(crate) const MAX_XML_NODES: usize = 500_000;

/// A parsed XML element with its local name, untrimmed text, and child elements.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Element {
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) children: Vec<Self>,
}

impl Element {
    pub(crate) fn child(&self, name: &str) -> Option<&Self> {
        self.find_child(name)
    }

    pub(crate) fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// Returns the raw text of the first child named `name`, including `Some("")` for empty tags.
    pub(crate) fn text_of(&self, name: &str) -> Option<&str> {
        self.find_text(name)
    }

    /// Returns the text of child `name` only when present and containing non-whitespace characters.
    pub(crate) fn non_empty_text_of(&self, name: &str) -> Option<&str> {
        self.find_non_empty_text(name)
    }

    /// Returns non-empty, non-whitespace text of child `name` or a descriptive decode error.
    pub(crate) fn require_text(&self, name: &str) -> Result<&str, String> {
        self.find_non_empty_text(name)
            .ok_or_else(|| format!("missing or empty `<{name}>` inside `<{}>`", self.name))
    }

    fn find_child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    fn find_text(&self, name: &str) -> Option<&str> {
        self.find_child(name).map(|child| child.text.as_str())
    }

    fn find_non_empty_text(&self, name: &str) -> Option<&str> {
        self.find_text(name).filter(|text| !text.trim().is_empty())
    }
}

/// Parses a single-root XML document within [`MAX_XML_DEPTH`] and [`MAX_XML_NODES`].
pub(crate) fn parse(input: &str) -> Result<Element, String> {
    let normalized = normalize_input(input)?;
    let mut rest = normalized.as_ref();
    let mut stack: Vec<(String, Element)> = Vec::new();
    let mut root: Option<Element> = None;
    let mut nodes: usize = 0;

    while !rest.is_empty() {
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            let chunk = &rest[..end];
            rest = &rest[end..];
            if let Some((_, top)) = stack.last_mut() {
                decode_entities(chunk, &mut top.text)?;
            } else if !chunk.bytes().all(is_xml_space) {
                return Err("unexpected character data outside root XML element".to_owned());
            }
            continue;
        }
        rest = step_tag(rest, &mut stack, &mut root, &mut nodes)?;
    }

    if let Some((open, _)) = stack.last() {
        return Err(format!("unclosed XML element `<{open}>`"));
    }
    root.ok_or_else(|| "empty XML document".to_owned())
}

fn step_tag<'a>(
    rest: &'a str,
    stack: &mut Vec<(String, Element)>,
    root: &mut Option<Element>,
    nodes: &mut usize,
) -> Result<&'a str, String> {
    if let Some(after) = rest.strip_prefix("<?") {
        let end = after
            .find("?>")
            .ok_or_else(|| "unterminated XML processing instruction".to_owned())?;
        let target = after[..end].split(is_xml_space_char).next().unwrap_or("");
        if !is_valid_qname(target) {
            return Err("malformed XML processing instruction target".to_owned());
        }
        return Ok(&after[end + 2..]);
    }
    if let Some(after) = rest.strip_prefix("<!--") {
        let end = after
            .find("-->")
            .ok_or_else(|| "unterminated XML comment".to_owned())?;
        let inner = &after[..end];
        if inner.contains("--") || inner.ends_with('-') {
            return Err("XML comment cannot contain `--`".to_owned());
        }
        return Ok(&after[end + 3..]);
    }
    if let Some(after) = rest.strip_prefix("<![CDATA[") {
        let (_, top) = stack
            .last_mut()
            .ok_or_else(|| "CDATA section is not allowed outside root XML element".to_owned())?;
        let end = after
            .find("]]>")
            .ok_or_else(|| "unterminated XML CDATA section".to_owned())?;
        top.text.push_str(&after[..end]);
        return Ok(&after[end + 3..]);
    }
    if rest.starts_with("<!") {
        return Err("XML declarations (`<!...`) are not allowed".to_owned());
    }
    if let Some(after) = rest.strip_prefix("</") {
        return parse_end_tag(after, stack, root);
    }
    parse_start_tag(&rest[1..], stack, root, nodes)
}

fn parse_start_tag<'a>(
    after_lt: &'a str,
    stack: &mut Vec<(String, Element)>,
    root: &mut Option<Element>,
    nodes: &mut usize,
) -> Result<&'a str, String> {
    if stack.is_empty() && root.is_some() {
        return Err("XML document contains multiple root elements".to_owned());
    }
    let name_end = after_lt
        .find(|c: char| is_xml_space_char(c) || matches!(c, '/' | '>'))
        .ok_or_else(|| "unterminated XML start tag".to_owned())?;
    let qname = &after_lt[..name_end];
    if !is_valid_qname(qname) {
        return Err(format!("malformed XML start tag name `{qname}`"));
    }
    let (self_closing, rest) = scan_start_tag_tail(&after_lt[name_end..])?;

    *nodes += 1;
    if *nodes > MAX_XML_NODES {
        return Err(format!(
            "XML document exceeds limit of {MAX_XML_NODES} elements"
        ));
    }
    if stack.len() + 1 > MAX_XML_DEPTH {
        return Err(format!(
            "XML nesting depth exceeds limit of {MAX_XML_DEPTH}"
        ));
    }

    let local = qname.split_once(':').map_or(qname, |(_, local)| local);
    let element = Element {
        name: local.to_owned(),
        text: String::new(),
        children: Vec::new(),
    };
    if self_closing {
        attach_completed(element, stack, root)?;
    } else {
        stack.push((qname.to_owned(), element));
    }
    Ok(rest)
}

/// Scans attributes and closing delimiter of a start tag while tracking single/double quotes.
fn scan_start_tag_tail(tail: &str) -> Result<(bool, &str), String> {
    let bytes = tail.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' | b'\'' => {
                quote = Some(byte);
                index += 1;
            }
            b'>' => return Ok((false, &tail[index + 1..])),
            b'/' => {
                if bytes.get(index + 1) == Some(&b'>') {
                    return Ok((true, &tail[index + 2..]));
                }
                return Err("unexpected `/` inside XML start tag".to_owned());
            }
            b'<' => return Err("unexpected `<` inside XML start tag".to_owned()),
            _ => index += 1,
        }
    }
    Err("unterminated XML start tag".to_owned())
}

fn parse_end_tag<'a>(
    after_slash: &'a str,
    stack: &mut Vec<(String, Element)>,
    root: &mut Option<Element>,
) -> Result<&'a str, String> {
    let name_end = after_slash
        .find(|c: char| is_xml_space_char(c) || c == '>')
        .ok_or_else(|| "unterminated XML closing tag".to_owned())?;
    let qname = &after_slash[..name_end];
    if !is_valid_qname(qname) {
        return Err(format!("malformed XML closing tag name `{qname}`"));
    }
    let trimmed = after_slash[name_end..].trim_start_matches(is_xml_space_char);
    let rest = trimmed
        .strip_prefix('>')
        .ok_or_else(|| format!("malformed XML closing tag `</{qname}>`"))?;
    let Some((expected, element)) = stack.pop() else {
        return Err(format!("unexpected closing tag `</{qname}>`"));
    };
    if expected != qname {
        return Err(format!(
            "mismatched closing tag `</{qname}>`: expected `</{expected}>`"
        ));
    }
    attach_completed(element, stack, root)?;
    Ok(rest)
}

fn attach_completed(
    element: Element,
    stack: &mut [(String, Element)],
    root: &mut Option<Element>,
) -> Result<(), String> {
    if let Some((_, parent)) = stack.last_mut() {
        parent.children.push(element);
        return Ok(());
    }
    if root.is_some() {
        return Err("XML document contains multiple root elements".to_owned());
    }
    *root = Some(element);
    Ok(())
}

/// Strips optional UTF-8 BOM, validates XML 1.0 §2.2 characters, and normalizes CR/CRLF to LF.
fn normalize_input(input: &str) -> Result<Cow<'_, str>, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut has_cr = false;
    for ch in input.chars() {
        if !is_xml_char(ch) {
            return Err(format!(
                "disallowed XML character U+{:04X} in document",
                u32::from(ch)
            ));
        }
        has_cr |= ch == '\r';
    }
    if !has_cr {
        return Ok(Cow::Borrowed(input));
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Ok(Cow::Owned(out))
}

/// Single-pass XML entity decoder; prevents double-unescaping (`&amp;lt;` stays `&lt;`).
fn decode_entities(mut text: &str, out: &mut String) -> Result<(), String> {
    while let Some(amp) = text.find('&') {
        out.push_str(&text[..amp]);
        let after_amp = &text[amp + 1..];
        let semi = after_amp
            .find(';')
            .ok_or_else(|| "unterminated XML entity reference".to_owned())?;
        let entity = &after_amp[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            numeric if numeric.starts_with('#') => out.push(decode_numeric_ref(&numeric[1..])?),
            other => return Err(format!("unknown XML entity `&{other};`")),
        }
        text = &after_amp[semi + 1..];
    }
    out.push_str(text);
    Ok(())
}

fn decode_numeric_ref(raw: &str) -> Result<char, String> {
    let (digits, radix) = if let Some(hex) = raw.strip_prefix('x') {
        (hex, 16_u32)
    } else {
        (raw, 10_u32)
    };
    if digits.is_empty() {
        return Err(format!("empty numeric XML character reference `&#{raw};`"));
    }
    let mut value: u32 = 0;
    for byte in digits.bytes() {
        let digit = match (radix, byte) {
            (_, b'0'..=b'9') => u32::from(byte - b'0'),
            (16, b'a'..=b'f') => u32::from(byte - b'a') + 10,
            (16, b'A'..=b'F') => u32::from(byte - b'A') + 10,
            _ => {
                return Err(format!(
                    "invalid numeric XML character reference `&#{raw};`"
                ));
            }
        };
        value = value
            .checked_mul(radix)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| format!("numeric XML character reference overflow `&#{raw};`"))?;
    }
    let ch = char::from_u32(value)
        .filter(|&c| is_xml_char(c))
        .ok_or_else(|| format!("disallowed XML character reference `&#{raw};`"))?;
    Ok(ch)
}

fn is_valid_qname(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    match name.split_once(':') {
        None => is_valid_ncname(name),
        Some((prefix, local)) => {
            !local.contains(':') && is_valid_ncname(prefix) && is_valid_ncname(local)
        }
    }
}

fn is_valid_ncname(part: &str) -> bool {
    let mut chars = part.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let start_ok = first.is_ascii_alphabetic() || first == '_' || !first.is_ascii();
    let rest_ok =
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') || !c.is_ascii());
    start_ok && rest_ok
}

const fn is_xml_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

const fn is_xml_space_char(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

const fn is_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\r' | '\u{0020}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
    )
}
