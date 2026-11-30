//! Contributor tasks behind the `cargo xtask` alias.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line reports on its standard output and error"
)]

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
mod flags;
mod fmt;
mod live;
mod release;
mod repo;
mod settings;
mod star;
mod terraform;
mod tidy;
mod tools;
mod wait;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const MUSL: &str = "x86_64-unknown-linux-musl";

fn main() -> ExitCode {
    if let Some(failed) = tools::run_as_musl_cc() {
        return failed;
    }
    match try_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

fn try_main() -> Result<()> {
    let repo = Repo { root: root() };
    match flags::Xtask::from_env_or_exit().subcommand {
        XtaskCmd::Fmt(args) => fmt::run(&repo, args.check),
        XtaskCmd::Ci(_) => ci::run(&repo),
        XtaskCmd::Prose(mut args) => {
            args.more_files.insert(0, args.file);
            tidy::prose::check(&args.more_files)
        }
        XtaskCmd::Test(args) => test(args.package.as_deref(), args.filter.as_deref()),
        XtaskCmd::Update(args) => match args.subcommand {
            UpdateCmd::Snapshots(args) => {
                snapshots(&args.package, args.filter.as_deref(), args.docker)
            }
            UpdateCmd::Excerpts(_) => doc_examples::write_excerpts(&repo),
        },
        XtaskCmd::AwsCertificates(_) => aws_certificates::write(),
        XtaskCmd::Live(args) => match args.subcommand {
            LiveCmd::Docker(_) | LiveCmd::Controller(_) | LiveCmd::Ec2(_)
                if args.gpu_model.is_some() =>
            {
                Err("`--gpu-model` is for `cargo xtask live modal` alone: leave it out".into())
            }
            LiveCmd::Docker(_) if args.lost => {
                Err("`--lost` is for `controller`, `ec2` and `modal`: leave it out".into())
            }
            LiveCmd::Docker(_) => live::docker(),
            LiveCmd::Controller(_) => live::controller(args.lost),
            LiveCmd::Ec2(_) => live::smoke(settings::Provider::Ec2, None, args.lost),
            LiveCmd::Modal(_) => live::smoke(
                settings::Provider::Modal,
                args.gpu_model.as_deref(),
                args.lost,
            ),
        },
        XtaskCmd::Sandboxd(_) => {
            println!("{}", sandboxd()?.display());
            Ok(())
        }
        XtaskCmd::Build(args) => build(args.root, args.target.as_deref().unwrap_or(MUSL)),
        XtaskCmd::Release(args) => release::run(&args.tag, args.publish),
        XtaskCmd::InstallTools(_) => {
            tools::install()?;
            star::link().map(drop)
        }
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
    let Some(root) = xtask.parent() else {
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
    star::link()?;
    let mut test = subcommand(tools::NEXTEST, &["nextest", "run", "--locked"])?;
    // A workspace build relinks every dependent's tests after an edit to a shared crate. Built
    // alone, a package gets the features its own dependencies select, apart from CI's artifacts.
    match package {
        Some(package) => test.args(["--package", package]),
        None => test.arg("--workspace"),
    };
    test.args(filter).env_remove("UPDATE_EXPECT");
    ran(&mut test, step(BUILD_TIMEOUT).named("cargo nextest run")).map(drop)
}

fn snapshots(package: &str, filter: Option<&str>, docker: bool) -> Result<()> {
    let mut test = if docker {
        live::docker_tests()?
    } else {
        star::link()?;
        subcommand(
            tools::NEXTEST,
            &["nextest", "run", "--workspace", "--locked"],
        )?
    };
    // Select tests after building so Cargo reuses CI's workspace-wide feature set.
    let selected = format!("package(={package})");
    test.args(["--filterset", &selected])
        .args(filter)
        .env("UPDATE_EXPECT", "1");
    let tested = ran(&mut test, step(BUILD_TIMEOUT).named("cargo nextest run"));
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

fn sandboxd() -> Result<PathBuf> {
    release_binary("ec2-boot", MUSL)?;
    release_binary("sandboxd", MUSL)
}

fn release_binary(package: &str, target: &str) -> Result<PathBuf> {
    let mut build = cargo(&["build", "--release", "--locked", "--package", package]);
    build.args(["--target", target]);
    // ring needs a C compiler for the musl target.
    if target == MUSL {
        tools::musl_cc(&mut build)?;
    }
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
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/modal/helper");
    let pumpkin = release_binary("pumpkin", target)?;
    let buildifier = star::buildifier()?;
    let sandboxd = sandboxd()?;
    fs::create_dir_all(&bin)
        .map_err(|error| format!("making {} failed: {error}", bin.display()))?;
    for file in install::File::ALL {
        let from = match file {
            install::File::Pumpkin => Some(pumpkin.clone()),
            install::File::PumpkinAdmin => None,
            install::File::Buildifier => Some(buildifier.clone()),
            install::File::Ec2Boot => Some(sandboxd.with_file_name(file.name())),
            install::File::Sandboxd => Some(sandboxd.clone()),
            install::File::ModalHelper | install::File::ModalLock => Some(helper.join(file.name())),
        };
        let mode = if file.is_executable() { 0o755 } else { 0o644 };
        let placed = match &from {
            Some(from) => Placed::Copy(from, mode),
            // The table lists `pumpkin` first, so the link has its target.
            None => Placed::HardLink(install::File::Pumpkin.name()),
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
    Copy(&'a Path, u32),
    HardLink(&'a str),
}

fn install_file(bin: &Path, name: &str, placed: Placed<'_>) -> Result<PathBuf> {
    let to = bin.join(name);
    // Linux refuses a write to a running executable. Rename the finished file into place.
    let staged = bin.join(format!(".{name}.xtask-build.{}", std::process::id()));
    let installed = match placed {
        Placed::Copy(from, mode) => fs::copy(from, &staged)
            .and_then(|_| fs::set_permissions(&staged, Permissions::from_mode(mode))),
        Placed::HardLink(target) => fs::hard_link(bin.join(target), &staged),
    };
    if let Err(error) = installed.and_then(|()| fs::rename(&staged, &to)) {
        let _ = fs::remove_file(&staged);
        return Err(format!("installing {} failed: {error}", to.display()).into());
    }
    Ok(to)
}
