//! Text for a person at a terminal.
//!
//! A program's own words hold no control character but a newline or a tab. The text it quotes,
//! such as a file's name or another program's output, may hold any, and a control character steers
//! the terminal: it can move the cursor, set the window's title, or clear the screen. So text
//! reaches a terminal only as a [`Text`], whose other control characters are escaped as
//! `char::escape_debug` writes them.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::{fmt, mem, str};

/// The bidi controls, which reorder the text around them: escaped too, as rustc replaces them in
/// the source that it quotes.
// https://github.com/rust-lang/rust/blob/58cf8f9c35b355199727627d07ae34a4e2846d67/compiler/rustc_errors/src/emitter.rs#L434-L480
const BIDI_CONTROLS: [char; 9] = [
    '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
    '\u{2069}',
];

/// Text that a terminal shows as it reads: it holds no control character but a newline, a tab,
/// and the styles that [`Text::styled`] keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text(String);

impl Text {
    /// `text` with each control character but a newline, a tab, or a carriage return before a
    /// newline escaped, and each bidi control.
    // OpenSSH escapes each message whole, once it is formatted, before it writes it:
    // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/log.c#L398
    pub fn escaped(text: &str) -> Self {
        Self(escaped(text, &['\n', '\t']))
    }

    /// `text` on one line: escaped as [`Text::escaped`] escapes it, and each newline as `\n`.
    pub fn line(text: &str) -> Self {
        Self(escaped(text, &['\t']))
    }

    /// `json` must be valid JSON, in which what this escapes stands only within strings.
    pub fn json(json: &str) -> Self {
        let mut shown = String::with_capacity(json.len());
        for c in json.chars() {
            if steers(c) && !c.is_ascii_whitespace() {
                let _ = write!(shown, "\\u{:04x}", u32::from(c));
            } else {
                shown.push(c);
            }
        }
        Self(shown)
    }

    /// `text`, styled by the program's own code, escaped as [`Text::escaped`] escapes it, but for
    /// each sequence that sets a colour or a style (SGR), which it keeps.
    pub fn styled(text: &str) -> Self {
        let mut shown = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('\u{1b}') {
            shown.push_str(&escaped(&rest[..at], &['\n', '\t']));
            let sgr = style_len(&rest[at..]);
            if sgr > 0 {
                shown.push_str(&rest[at..at + sgr]);
                rest = &rest[at + sgr..];
            } else {
                shown.extend('\u{1b}'.escape_debug());
                rest = &rest[at + 1..];
            }
        }
        shown.push_str(&escaped(rest, &['\n', '\t']));
        Self(shown)
    }

    // An untrusted message may contain lines that look like new diagnostics.
    // Indent continuations so only the real prefix can start in column one.
    fn said(prefix: &str, message: &Self) -> Self {
        let mut said = format!("{prefix}: ");
        let lines = message.0.trim_end_matches('\n').split('\n');
        for (index, line) in lines.enumerate() {
            if index > 0 {
                said.push('\n');
                if !line.is_empty() {
                    said.push_str("  ");
                }
            }
            said.push_str(line);
        }
        said.push('\n');
        Self(said)
    }

    fn write_stderr(&self) -> io::Result<()> {
        io::stderr().lock().write_all(self.0.as_bytes())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Write a diagnostic to stderr, indenting continuation lines.
pub fn say(prefix: &str, message: &Text) -> io::Result<()> {
    Text::said(prefix, message).write_stderr()
}

pub fn show(text: &Text) -> io::Result<()> {
    text.write_stderr()
}

pub fn print(text: &Text) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.0.as_bytes())?;
    stdout.flush()
}

/// Relays another program's output to `W` as [`Text::escaped`] shows it, holding back the start
/// of a character that a write splits, or a carriage return, until the rest arrives.
// A `Utf8Error` without `error_len` marks such a start, for decoding a stream as it comes:
// https://github.com/rust-lang/rust/blob/58cf8f9c35b355199727627d07ae34a4e2846d67/library/core/src/str/error.rs#L84-L102
pub struct Relay<W: Write> {
    to: W,
    split: Vec<u8>,
    /// Whether what went out last didn't end its line.
    mid_line: bool,
}

impl<W: Write> Relay<W> {
    pub fn new(to: W) -> Self {
        Self {
            to,
            split: Vec::new(),
            mid_line: false,
        }
    }

    /// Ends the line that the relayed output has begun, if any, so that what follows starts a line
    /// of its own.
    pub fn end_line(&mut self) -> io::Result<()> {
        let split = String::from_utf8_lossy_owned(mem::take(&mut self.split));
        self.show(&split)?;
        if self.mid_line {
            self.to.write_all(b"\n")?;
            self.mid_line = false;
        }
        Ok(())
    }

    fn show(&mut self, text: &str) -> io::Result<()> {
        if let Some(last) = text.chars().last() {
            self.mid_line = last != '\n';
        }
        self.to.write_all(Text::escaped(text).0.as_bytes())
    }
}

impl<W: Write> Write for Relay<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut held = mem::take(&mut self.split);
        held.extend_from_slice(bytes);
        let mut text = String::new();
        let mut chunks = held.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            text.push_str(chunk.valid());
            let invalid = chunk.invalid();
            let split = chunks.peek().is_none()
                && str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
            if split {
                self.split = invalid.to_vec();
            } else if !invalid.is_empty() {
                text.push(char::REPLACEMENT_CHARACTER);
            }
        }
        // A carriage return shows as it is only before a newline, which may come with the next
        // write.
        if text.ends_with('\r') {
            text.pop();
            self.split.insert(0, b'\r');
        }
        self.show(&text)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

fn steers(c: char) -> bool {
    c.is_control() || BIDI_CONTROLS.contains(&c)
}

fn escaped(text: &str, kept: &[char]) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        // A carriage return before a newline moves the cursor nowhere that the newline doesn't, so
        // text with CRLF line ends shows as written.
        let line_end = c == '\r' && kept.contains(&'\n') && chars.peek() == Some(&'\n');
        if steers(c) && !kept.contains(&c) && !line_end {
            shown.extend(c.escape_debug());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// The length of the SGR sequence that `text` starts with, `ESC [`, digits, `;` or `:`, then
/// `m`, as Git keeps one; 0 if it starts with none.
fn style_len(text: &str) -> usize {
    let Some(parameters) = text.strip_prefix("\u{1b}[") else {
        return 0;
    };
    let digits = parameters
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
        .count();
    if parameters.as_bytes().get(digits) == Some(&b'm') {
        "\u{1b}[".len() + digits + 1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::Text;

    #[test]
    fn continuation_lines_cannot_impersonate_a_new_diagnostic() {
        let message = Text::escaped("failed:\n  as indented\npumpkin: forged\n\nlast\n");
        assert_eq!(
            Text::said("pumpkin", &message).as_str(),
            "pumpkin: failed:\n    as indented\n  pumpkin: forged\n\n  last\n"
        );
    }
}
