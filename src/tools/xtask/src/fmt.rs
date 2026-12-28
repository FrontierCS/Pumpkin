//! Formats the checkout's Rust and Markdown.

use std::path::Path;
use std::process::Command;

use crate::checks::{self, Check};
use crate::tools::{NODE, PRETTIER, fetched};
use crate::{Result, read};

pub fn write() -> Result<()> {
    checks::run(vec![vec![rust(None)?], vec![markdown(Some("--write"))?]])?;
    for check in ["rustfmt", "prettier"] {
        // The files that it changed.
        eprint!("{}", checks::printed(check)?);
    }
    Ok(())
}

/// Names the Rust files that need formatting, and formats them unless told to `--check`.
/// `.rustfmt.toml` sets options that only a nightly rustfmt takes.
pub fn rust(mode: Option<&str>) -> Result<Check> {
    let nightly = "nightly-2026-12-25";
    let mut install = Command::new("rustup");
    install.args(["--quiet", "run", "--install", nightly]);
    // A contributor whose rustup has the minimal profile gets a nightly without it.
    install.args(["rustup", "--quiet", "component", "add", "rustfmt"]);
    read(&mut install)?;
    let mut rustfmt = Command::new("rustup");
    rustfmt.args(["run", nightly, "cargo", "fmt", "--all"]);
    rustfmt.args(["--", "--files-with-diff"]).args(mode);
    Ok(Check::new("rustfmt", rustfmt).next("cargo xtask fmt"))
}

/// Names the Markdown files that need formatting, and formats them if told to `--write`.
pub fn markdown(mode: Option<&str>) -> Result<Check> {
    let mut git = Command::new("git");
    git.args(["ls-files", "--cached", "--others", "--exclude-standard"]);
    let listed = read(git.arg("*.md"))?;
    let mut prettier = Command::new(fetched(NODE)?);
    prettier.arg(fetched(PRETTIER)?);
    // Settings above the checkout don't apply to it.
    prettier.args(["--list-different", "--no-config", "--no-editorconfig"]);
    // Git still lists a file that was just deleted.
    let listed = listed.lines().filter(|path| Path::new(path).exists());
    prettier.args(mode).args(listed);
    Ok(Check::new("prettier", prettier).next("cargo xtask fmt"))
}
