#![expect(
    clippy::print_stderr,
    reason = "a command line reports on its standard error"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "a person at the terminal sees a command that hangs, and stops it"
)]

use std::error::Error;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::{env, iter};

use binaries::Embed;
use ci::Tests;
use flags::{LiveCmd, Test, XtaskCmd};
use stdx::Context as _;

mod binaries;
mod checks;
mod ci;
mod flags;
mod fmt;
mod live;
mod release;
mod tools;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    let done = done(flags::Xtask::from_env_or_exit().subcommand);
    let Err(error) = done else {
        return ExitCode::SUCCESS;
    };
    eprintln!("xtask: {error}");
    ExitCode::FAILURE
}

fn done(command: XtaskCmd) -> Result<()> {
    // Every path below starts at the checkout's root.
    env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.."))?;
    match command {
        XtaskCmd::Fmt(_) => fmt::write(),
        XtaskCmd::Ci(args) => ci::check(args.full, args.check.as_deref()),
        XtaskCmd::Test(args) => ci::test(&Tests::Ci, &args),
        XtaskCmd::Embed(args) if args.release => binaries::embed(Embed::Release),
        XtaskCmd::Embed(_) => binaries::embed(Embed::Debug),
        XtaskCmd::Build(_) => binaries::install(Path::new(".pumpkin")),
        XtaskCmd::Live(args) => match args.subcommand {
            LiveCmd::Containerd(live) => {
                let args = Test {
                    update: live.update,
                    package: live.package,
                    filter: live.filter,
                };
                ci::test(&Tests::Live, &args)
            }
            LiveCmd::Provider(live) => live::provider(&live.config),
            LiveCmd::Controller(_) => live::controller(),
        },
        XtaskCmd::Release(args) => release::make(&args.tag),
    }
}

/// Runs `command` on this terminal, after showing it.
fn run(command: &mut Command) -> Result<()> {
    eprintln!("$ {}", shown(command));
    let status = command.status().context(shown(command))?;
    ended(command, status)
}

/// What `command` prints, less its last newline.
fn read(command: &mut Command) -> Result<String> {
    let output = command.stderr(Stdio::inherit()).output();
    let output = output.context(shown(command))?;
    ended(command, output.status)?;
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn ended(command: &Command, status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    Err(format!("`{}` failed with {status}", shown(command)).into())
}

fn shown(command: &Command) -> String {
    let words = iter::once(command.get_program()).chain(command.get_args());
    let words: Vec<_> = words.map(OsStr::to_string_lossy).collect();
    words.join(" ")
}

fn cargo(args: &[&str]) -> Command {
    command("cargo", args)
}

/// A Cargo command without what Cargo sets for xtask. A build script may ask to run again when
/// one of these changes, as ring's does, and then each `cargo` from here would rebuild what the
/// last one from a shell built.
fn command(program: impl AsRef<OsStr>, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    for (name, _) in env::vars_os() {
        let own = name.to_string_lossy();
        if own.starts_with("CARGO_PKG_") || own.starts_with("CARGO_MANIFEST_") {
            command.env_remove(&name);
        }
    }
    // Else a run of the tests would rewrite stale snapshots and pass.
    command.env_remove("UPDATE_EXPECT");
    command.args(args);
    command
}

/// Cargo's target directory, which holds this program as `debug/xtask`.
fn target() -> Result<PathBuf> {
    let xtask = env::current_exe()?;
    let target = xtask.ancestors().nth(2);
    let target = target.ok_or("xtask runs outside a target directory")?;
    Ok(target.to_owned())
}
