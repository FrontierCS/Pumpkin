#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line reports on its standard output and error"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "a person at the terminal sees a command that hangs, and stops it"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Output, Stdio};
use std::time::Duration;
use std::{env, iter};

use flags::{LiveCmd, UpdateCmd, XtaskCmd};
use process::{Bound, Echo, Environment, Run, Stream, printed};
use repo::{Repo, STEP_TIMEOUT};
use stdx::Context as _;

mod ci;
mod embedded;
mod flags;
mod fmt;
mod live;
mod release;
mod repo;
mod star;
mod tidy;
mod tools;
mod wait;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    match try_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

fn try_main() -> Result<()> {
    tools::run_compiler_driver()?;
    env::set_current_dir(root())?;
    let repo = Repo { root: root() };
    match flags::Xtask::from_env_or_exit().subcommand {
        XtaskCmd::Fmt(args) => fmt::run(&repo, args.check),
        XtaskCmd::Ci(args) => ci::run(&repo, args.full),
        XtaskCmd::Test(args) => test(args.package.as_deref(), args.filter.as_deref()),
        XtaskCmd::Update(args) => match args.subcommand {
            UpdateCmd::Snapshots(args) => {
                snapshots(&args.package, args.filter.as_deref(), args.containerd)
            }
        },
        XtaskCmd::Live(args) => match args.subcommand {
            LiveCmd::Containerd(_) => live::containerd(),
            LiveCmd::Controller(_) => live::controller(),
        },
        XtaskCmd::Embed(args) => {
            let profile = if args.release {
                embedded::Profile::Release
            } else {
                embedded::Profile::Debug
            };
            println!("{}", embedded::build(profile)?.display());
            Ok(())
        }
        XtaskCmd::Build(args) => build(
            args.root,
            args.target.as_deref().unwrap_or(install::TARGET_TRIPLE),
        ),
        XtaskCmd::Release(args) => release::make(&args.tag),
    }
}

const BUILD_TIMEOUT: Duration = Duration::from_hours(6);

fn step(bound: Duration) -> Run<'static> {
    Run::new(Bound::Within(bound), Echo::Line)
        .stdout(Stream::Inherited)
        .stderr(Stream::Inherited)
}

fn ran(command: &mut Command, how: Run<'_>) -> Result<Output> {
    Ok(process::run(command, how).map_err(|failure| failure.to_string())?)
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
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches('\n')
        .to_owned())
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
    let mut cargo = process::command("cargo", Environment::Cargo);
    cargo.current_dir(root()).args(args);
    cargo
}

fn subcommand(release: tools::Release, args: &[&str]) -> Result<Command> {
    let mut command = process::command(tools::fetched(release)?, Environment::Cargo);
    command.current_dir(root()).args(args);
    Ok(command)
}

fn root() -> &'static Path {
    let xtask = Path::new(env!("CARGO_MANIFEST_DIR"));
    let Some(root) = xtask.ancestors().nth(3) else {
        unreachable!(
            "xtask's manifest directory {} has no workspace parent",
            xtask.display()
        )
    };
    root
}

fn metadata() -> Result<String> {
    let mut metadata = cargo(&["metadata", "--format-version", "1", "--no-deps", "--locked"]);
    read(&mut metadata)
}

fn target_dir() -> Result<PathBuf> {
    let metadata: serde_json::Value = serde_json::from_str(&metadata()?)?;
    match metadata["target_directory"].as_str() {
        Some(dir) => Ok(dir.into()),
        None => Err("`cargo metadata` reported no target directory: expected its path".into()),
    }
}

fn test(package: Option<&str>, filter: Option<&str>) -> Result<()> {
    if embeds(package)? {
        embedded::build(embedded::Profile::Debug)?;
    }
    let mut test = subcommand(tools::NEXTEST, &["nextest", "run", "--locked"])?;
    match package {
        Some(package) => test.args(["--package", package]),
        None => test.arg("--workspace"),
    };
    test.args(filter).env_remove("UPDATE_EXPECT");
    ran(&mut test, step(BUILD_TIMEOUT).named("cargo nextest run")).map(drop)
}

fn embeds(package: Option<&str>) -> Result<bool> {
    let Some(package) = package else {
        return Ok(true);
    };
    let metadata: serde_json::Value = serde_json::from_str(&metadata()?)?;
    let packages = metadata["packages"].as_array().into_iter().flatten();
    let dependencies: BTreeMap<&str, Vec<&str>> = packages
        .filter_map(|package| {
            let depends = package["dependencies"].as_array().into_iter().flatten();
            let names = depends.filter_map(|dependency| dependency["name"].as_str());
            Some((package["name"].as_str()?, names.collect()))
        })
        .collect();
    let mut seen = BTreeSet::new();
    let mut next = vec![package];
    while let Some(name) = next.pop() {
        if name == "embedded" {
            return Ok(true);
        }
        if seen.insert(name) {
            next.extend(dependencies.get(name).into_iter().flatten());
        }
    }
    Ok(false)
}

fn snapshots(package: &str, filter: Option<&str>, containerd: bool) -> Result<()> {
    // expect-test finds an expectation by its build-time line in the file as this process first
    // read it, so one process makes every update to a file; one thread, as some tests set `PATH` or
    // the umask.
    let mut test = cargo(&["test", "--locked", "--package", package, "--tests"]);
    test.args(["--", "--test-threads=1"]);
    if containerd {
        embedded::build(embedded::Profile::Release)?;
        test.arg("--ignored");
    } else {
        embedded::build(embedded::Profile::Debug)?;
    }
    test.args(filter).env("UPDATE_EXPECT", "1");
    let tested = ran(&mut test, step(BUILD_TIMEOUT).named("cargo test"));
    let repo = Repo { root: root() };
    ran(
        &mut repo.command(["--no-pager", "diff", "--stat"]),
        step(STEP_TIMEOUT),
    )?;
    tested.map(drop)
}

fn tests_pumpkin(output: Output) -> Result<PathBuf> {
    let artifacts = built_executables(&printed(output)?)?;
    built_binary(&artifacts, "pumpkin")
}

fn release_binary(package: &str, target: &str) -> Result<PathBuf> {
    let mut build = cargo(&["build", "--release", "--locked", "--package", package]);
    build.args(["--target", target]).envs(named_commit()?);
    if target == install::TARGET_TRIPLE {
        tools::musl_build(&mut build)?;
    }
    built_binary(&executables(build)?, package)
}

fn named_commit() -> Result<Option<(&'static str, String)>> {
    let repo = Repo { root: root() };
    // A copy of the source inside another project's checkout names no commit of Pumpkin's.
    if !repo.has(".git") {
        return Ok(None);
    }
    let commit = repo.git(["log", "--max-count=1", "--date=short", "--format=%H %cd"])?;
    Ok(Some(("PUMPKIN_COMMIT", commit)))
}

fn built_binary(artifacts: &[serde_json::Value], package: &str) -> Result<PathBuf> {
    let mut named = artifacts
        .iter()
        .filter(|built| built["target"]["name"] == package && built["target"]["kind"][0] == "bin");
    match named.find_map(|built| built["executable"].as_str()) {
        Some(path) => Ok(path.into()),
        None => Err(format!(
            "cargo reported no {package} executable: expected a compiler-artifact message for it"
        )
        .into()),
    }
}

fn executables(mut build: Command) -> Result<Vec<serde_json::Value>> {
    build.args(["--message-format", "json-render-diagnostics"]);
    built_executables(&read(&mut build)?)
}

fn built_executables(messages: &str) -> Result<Vec<serde_json::Value>> {
    let mut executables = Vec::new();
    for line in messages.lines() {
        let message: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("cargo printed `{line}`, which isn't JSON: {error}"))?;
        if message["reason"] == "compiler-artifact" && message["executable"].is_string() {
            executables.push(message);
        }
    }
    Ok(executables)
}

fn build(root: Option<PathBuf>, target: &str) -> Result<()> {
    let root = root.unwrap_or_else(|| self::root().join(".pumpkin"));
    let bin = root.join("bin");
    let bin = std::path::absolute(&bin)
        .map_err(|error| format!("making {} absolute failed: {error}", bin.display()))?;
    embedded::build(embedded::Profile::Release)?;
    let pumpkin = release_binary("pumpkin", target)?;
    fs::create_dir_all(&bin)
        .map_err(|error| format!("making {} failed: {error}", bin.display()))?;
    for file in install::File::ALL {
        let placed = match file {
            install::File::Pumpkin => Placed::Copy(&pumpkin),
            install::File::PumpkinAdmin => Placed::HardLink(install::File::Pumpkin.name()),
        };
        let to = install_file(&bin, file.name(), placed)?;
        println!("{}", to.display());
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Placed<'a> {
    Copy(&'a Path),
    HardLink(&'a str),
}

fn install_file(bin: &Path, name: &str, placed: Placed<'_>) -> Result<PathBuf> {
    let to = bin.join(name);
    let staged = bin.join(format!(".{name}.xtask-build.{}", std::process::id()));
    let installed = match placed {
        Placed::Copy(from) => fs::copy(from, &staged)
            .and_then(|_| fs::set_permissions(&staged, Permissions::from_mode(0o755))),
        Placed::HardLink(target) => fs::hard_link(bin.join(target), &staged),
    };
    if let Err(error) = installed.and_then(|()| fs::rename(&staged, &to)) {
        let _ = fs::remove_file(&staged);
        return Err(format!("installing {} failed: {error}", to.display()).into());
    }
    Ok(to)
}
