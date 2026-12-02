//! How `pumpkin` styles what it prints: in cargo's palette, on a stream that anstream finds
//! styled, and plain on any other.

use anstream::stream::RawStream;
use anstream::{AutoStream, ColorChoice};
use anstyle::{AnsiColor, Style};
use schema::workflow::{At, ParseError, Part};
use stdx::terminal::Text;

pub(crate) const HEAD: Style = Style::new().bold();
pub(crate) const DIM: Style = Style::new().dimmed();
// Cargo's palette: green for what went well, yellow for a warning, red for an error.
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/crates/cargo-util-terminal/src/style.rs#L4-L15
pub(crate) const LIVE: Style = AnsiColor::Cyan.on_default();
pub(crate) const GOOD: Style = AnsiColor::Green.on_default();
pub(crate) const WARN: Style = AnsiColor::Yellow.on_default();
pub(crate) const BAD: Style = AnsiColor::Red.on_default().bold();

/// Whether what goes to `stream` is styled, as anstream decides it for clap's help.
pub(crate) fn styled(stream: &impl RawStream) -> bool {
    match AutoStream::choice(stream) {
        ColorChoice::Never => false,
        ColorChoice::Auto | ColorChoice::AlwaysAnsi | ColorChoice::Always => true,
    }
}

/// Styles text where the lines are styled, and leaves it plain where they aren't.
pub(crate) struct Paint(pub(crate) bool);

impl Paint {
    /// `text` escaped, then styled where the lines are.
    // Styles come from code, never from the text styled, as in TigerBeetle's `echo`:
    // https://github.com/tigerbeetle/tigerbeetle/blob/0aeb306561365e21b97775c729bfc439f6c16d72/src/stdx/shell.zig#L150-L183
    pub(crate) fn on(&self, style: Style, text: &str) -> String {
        let text = Text::escaped(text);
        if self.0 && !text.as_str().is_empty() {
            format!("{style}{text}{style:#}")
        } else {
            text.to_string()
        }
    }

    /// `error`'s lines, styled in the palette.
    pub(crate) fn error(&self, error: &ParseError) -> String {
        let ParseError {
            at: At { ir, source },
            message,
            label,
            why,
            help,
        } = error;
        // `styled` passes only the parts it styles through `on`, so the rest are escaped here.
        let escaped = |text: &String| Text::escaped(text).to_string();
        let error = ParseError {
            at: At {
                ir: ir.clone(),
                source: source.as_ref().map(escaped),
            },
            message: message.clone(),
            label: label.as_ref().map(escaped),
            why: why.iter().map(escaped).collect(),
            help: help.iter().map(escaped).collect(),
        };
        // As rustc shows them: `error` red, what is wrong bold, and `help` cyan. Its margin is
        // blue, which the palette lacks, so it is dimmed here.
        // https://github.com/rust-lang/rust/blob/897e37553bba8b42751c67658967889d11ecd120/compiler/rustc_errors/src/lib.rs#L1586-L1605
        error.styled(|part, text| {
            let style = match part {
                Part::Error => BAD,
                Part::Message => HEAD,
                Part::Margin => DIM,
                Part::Help => LIVE,
            };
            self.on(style, text)
        })
    }
}
