//! How `pumpkin` speaks to the person at the terminal.
//!
//! What a command says about itself goes to the standard error as lines that start `pumpkin: `
//! ([`say`]). What it prints for a person to read, such as its help, goes to the standard output
//! as text for a terminal ([`print_painted`]). What it prints for a program to read, such as a
//! run's id or outcome, goes there as it is ([`print()`]).

use std::io::{self, Write as _};
use std::{env, fmt};

use stdx::terminal::{self, Text};

mod exit;
pub mod next;
pub mod paint;

pub use exit::Exit;

/// Whether the standard output is styled, and how many columns a line there may take.
///
/// It is styled as anstream decides it. A line may take as many columns as
/// `COLUMNS` says, else as many as its terminal has, else no bound.
// `COLUMNS` comes first, as POSIX has it override the terminal's width, and as git reads it:
// https://github.com/git/git/blob/73876f4861cd3d187a4682290ab75c9dccadbc56/pager.c#L158-L187
pub fn terminal() -> (bool, Option<usize>) {
    let stdout = io::stdout();
    let styled = paint::styled(&stdout);
    #[expect(clippy::disallowed_methods, reason = "POSIX defines COLUMNS")]
    let columns = env::var("COLUMNS");
    let columns = columns.ok().and_then(|columns| columns.parse().ok());
    let width = columns.filter(|&columns: &usize| columns > 0).or_else(|| {
        let size = rustix::termios::tcgetwinsize(&stdout).ok()?;
        (size.ws_col > 0).then_some(usize::from(size.ws_col))
    });
    (styled, width)
}

pub fn print(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

pub fn print_painted(painted: &str) -> io::Result<()> {
    terminal::print(&Text::styled(painted))
}

pub fn advise(to: &str, command: &str) {
    said(&Text::escaped(&format!("to {to}: {command}")));
}

pub fn say(message: impl fmt::Display) {
    said(&Text::escaped(&message.to_string()));
}

pub fn say_painted(painted: &str) {
    said(&Text::styled(painted));
}

fn said(message: &Text) {
    // Writing to a terminal that has hung up fails, and `eprintln!` would panic; the exit
    // status and the run's record still say how it ended.
    let _ = terminal::say("pumpkin", message);
}

pub fn show(text: &Text) {
    let _ = terminal::show(text);
}
