use std::path::Path;
use std::process::Command;

use stdx::process::{self, Environment};

use crate::repo::{Repo, STEP_TIMEOUT};
use crate::{Result, cargo, ran, step, tidy, tools};

pub(crate) fn run(repo: &Repo<'_>, check: bool) -> Result<()> {
    ran(&mut rustfmt(check)?, step(STEP_TIMEOUT).named("cargo fmt"))?;
    if let Some(mut command) = prettier(repo, check)? {
        ran(&mut command, step(STEP_TIMEOUT).named("prettier"))?;
    }
    Ok(())
}

pub(crate) fn rustfmt(check: bool) -> Result<Command> {
    tools::rustfmt()?;
    let toolchain = format!("+{}", tools::RUSTFMT_TOOLCHAIN);
    let mut rustfmt = cargo(&[&toolchain, "fmt", "--all"]);
    rustfmt
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env_remove("RUSTFMT");
    if check {
        rustfmt.arg("--check");
    }
    Ok(rustfmt)
}

pub(crate) fn prettier(repo: &Repo<'_>, check: bool) -> Result<Option<Command>> {
    let documents = tidy::document_paths(repo)?;
    if documents.is_empty() {
        return Ok(None);
    }
    let mut prettier = process::command(tools::fetched(tools::NODE)?, Environment::Only(&[]));
    prettier
        .current_dir(repo.root)
        .arg(tools::fetched(tools::PRETTIER)?)
        .arg(if check { "--check" } else { "--write" })
        .args([
            "--no-config",
            "--no-editorconfig",
            "--with-node-modules",
            "--ignore-path",
            "/dev/null",
        ])
        .args(documents.iter().map(|path| Path::new(".").join(path)));
    Ok(Some(prettier))
}
