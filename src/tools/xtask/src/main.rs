#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line reports on its standard output and error"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::time::Duration;

use flags::{LiveCmd, UpdateCmd, XtaskCmd};
use repo::{Repo, STEP_TIMEOUT};
use stdx::Context as _;
use stdx::process::{self, Bound, Echo, Environment, Run, Stream, printed};

mod aws_certificates;
mod ci;
mod doc_examples;
mod embedded;
mod flags;
mod fmt;
mod live;
mod markdown;
mod release;
mod repo;
mod star;
mod terraform;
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
    let repo = Repo { root: root() };
    match flags::Xtask::from_env_or_exit().subcommand {
        XtaskCmd::Fmt(args) => fmt::run(&repo, args.check),
        XtaskCmd::Ci(args) => ci::run(&repo, args.full),
        XtaskCmd::Prose(mut args) => {
            args.more_files.insert(0, args.file);
            tidy::prose::check(&args.more_files)
        }
        XtaskCmd::Test(args) => test(args.package.as_deref(), args.filter.as_deref()),
        XtaskCmd::Update(args) => match args.subcommand {
            UpdateCmd::Snapshots(args) => {
                snapshots(&args.package, args.filter.as_deref(), args.containerd)
            }
            UpdateCmd::Excerpts(_) => doc_examples::write_excerpts(&repo),
        },
        XtaskCmd::AwsCertificates(_) => aws_certificates::write(),
        XtaskCmd::Live(args) => match args.subcommand {
            LiveCmd::Containerd(_) if args.lost => {
                Err("`--lost` is for `controller`: leave it out".into())
            }
            LiveCmd::Containerd(_) => live::containerd(),
            LiveCmd::Controller(_) => live::controller(args.lost),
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
        XtaskCmd::Release(args) => release::run(&args.tag, args.publish, args.reproduce),
        XtaskCmd::InstallTools(_) => tools::install(),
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

fn read(command: &mut Command, bound: Duration) -> Result<String> {
    let how = Run::new(Bound::Within(bound), Echo::Silent).stderr(Stream::Inherited);
    let output = ran(command, how)?;
    let shown = process::shown(command);
    Ok(printed(output).context(format_args!("reading what `{shown}` printed failed"))?)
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
    read(&mut metadata, STEP_TIMEOUT)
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
    let mut test = subcommand(
        tools::NEXTEST,
        &["nextest", "run", "--locked", "--ignore-default-filter"],
    )?;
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
    let mut named = artifacts.iter().filter(|built| {
        built["target"]["name"] == "pumpkin" && built["target"]["kind"][0] == "bin"
    });
    match named.find_map(|built| built["executable"].as_str()) {
        Some(pumpkin) => Ok(pumpkin.into()),
        None => Err("cargo reported no pumpkin executable for the tests: expected one".into()),
    }
}

fn release_binary(package: &str, target: &str) -> Result<PathBuf> {
    let mut build = cargo(&["build", "--release", "--locked", "--package", package]);
    build.args(["--target", target]);
    if target == install::TARGET_TRIPLE {
        tools::musl_build(&mut build)?;
    }
    built_binary(build, package)
}

fn debug_binary(package: &str) -> Result<PathBuf> {
    built_binary(cargo(&["build", "--locked", "--package", package]), package)
}

fn built_binary(build: Command, package: &str) -> Result<PathBuf> {
    let artifacts = executables(build)?;
    let mut named = artifacts
        .iter()
        .filter(|built| built["target"]["name"] == package);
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
    built_executables(&read(&mut build, BUILD_TIMEOUT)?)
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
    let default_root = root.is_none();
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
    let path = env::var_os("PATH").unwrap_or_default();
    if default_root && !env::split_paths(&path).any(|dir| dir == bin) {
        eprintln!(
            "xtask: {} is not on PATH: add it there to run `pumpkin` by its name",
            bin.display()
        );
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
