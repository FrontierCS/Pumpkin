//! CI starts each dependent check as soon as its prerequisite succeeds.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

use stdx::process::{self, Bound, Echo, Failure, Run, Runs, Stream};

use crate::repo::{Repo, STEP_TIMEOUT};
use crate::terraform::{EXAMPLE, MODULE, Terraform};
use crate::{BUILD_TIMEOUT, Result, cargo, doc_examples, fmt, root, star, tests_pumpkin, tools};

pub(super) fn run(repo: &Repo<'_>) -> Result<()> {
    let started = Instant::now();
    eprintln!("Running Clippy and repository checks…");
    let mut report = Report::default();
    report.record(doc_examples::check(repo));

    // Discover tracked files and fetch pinned tools before any children need supervision.
    let rustfmt = report.record(fmt::rustfmt(true));
    let prettier = report.record(fmt::prettier(repo, true)).flatten();
    let tsc = report.record(typescript(repo));
    let page = report.record(page_tests(repo));
    let terraform = report.record(Terraform::prepare());
    let star = report.record(star::link().and_then(|link| Ok((link, star::files(repo)?))));
    let mut nextest = report.record(tools::fetched(tools::NEXTEST));

    let mut runs = Runs::default();
    Check::Clippy.start(&mut runs, clippy());
    if let Some(tf) = &terraform {
        Check::TerraformFmt(tf).start(&mut runs, tf.fmt());
    }
    for (check, command) in [
        (Check::Rustfmt, rustfmt),
        (Check::Prettier, prettier),
        (Check::TypeScript, tsc),
        (Check::PageTests, page),
    ] {
        if let Some(command) = command {
            check.start(&mut runs, command);
        }
    }

    while let Some(((check, command), result)) = runs.next().or_else(|| {
        // The tests never started, as a check they wait on failed. Among them is the repository
        // lint, which needs only xtask's tests built. Run it alone once every other check has
        // ended, so it never waits on cargo's build lock, and this run reports its problems too.
        Check::Lint.start(&mut runs, lint(&nextest.take()?));
        runs.next()
    }) {
        let Some(output) = report.completed(&check, &command, result) else {
            continue;
        };
        match check {
            Check::TerraformFmt(tf) => {
                for directory in [MODULE, EXAMPLE] {
                    Check::TerraformInit(tf, directory).start(&mut runs, tf.init(directory));
                }
            }
            Check::TerraformInit(tf, directory) => {
                Check::TerraformValidate(directory).start(&mut runs, tf.validate(directory));
            }
            Check::Clippy => Check::Rustdoc.start(&mut runs, rustdoc()),
            Check::Rustdoc => {
                if let Some((buildifier, files)) = &star {
                    eprintln!("Building tests…");
                    Check::BuildTests(buildifier, files).start(&mut runs, test_build());
                }
            }
            Check::BuildTests(buildifier, files) => {
                match report.record(starlark(repo, buildifier, files, output)) {
                    Some(Some(command)) => Check::Starlark.start(&mut runs, command),
                    Some(None) => start_tests(&mut runs, nextest.take()),
                    None => {}
                }
            }
            Check::Starlark => start_tests(&mut runs, nextest.take()),
            Check::Rustfmt
            | Check::Prettier
            | Check::TypeScript
            | Check::PageTests
            | Check::TerraformValidate(_)
            | Check::Nextest
            | Check::Doctests
            | Check::Lint => {}
        }
    }
    report.finish()?;
    eprintln!("CI passed in {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}

fn nextest(program: &Path, selection: &[&str]) -> Command {
    let mut nextest = process::command(program, process::Environment::Cargo);
    nextest
        .current_dir(root())
        .args(["nextest", "run", "--locked", "--cargo-quiet"])
        .args(selection)
        .args(["--status-level", "slow", "--final-status-level", "flaky"])
        // A try that fails prints its output at once, so a test that then passes on a retry still
        // says why it failed.
        .args(["--failure-output", "immediate-final"])
        .env_remove("UPDATE_EXPECT");
    nextest
}

fn lint(program: &Path) -> Command {
    let filter = "package(xtask) & test(=tidy_repository::repository_tidy)";
    let selection = [
        "--package",
        "xtask",
        "--filterset",
        filter,
        "--no-tests",
        "fail",
    ];
    nextest(program, &selection)
}

fn clippy() -> Command {
    let mut clippy = cargo(&[
        "clippy",
        "--quiet",
        "--workspace",
        "--all-targets",
        "--locked",
    ]);
    clippy.args(["--", "--deny", "warnings"]);
    clippy
}

fn rustdoc() -> Command {
    let mut doc = cargo(&["doc", "--quiet", "--no-deps", "--workspace", "--locked"]);
    doc.env("RUSTDOCFLAGS", "--deny warnings");
    doc
}

fn typescript(repo: &Repo<'_>) -> Result<Command> {
    let mut tsc = process::command(tools::fetched(tools::TSC)?, process::Environment::Inherited);
    tsc.current_dir(repo.root)
        .arg("--project")
        .arg(repo.root.join("crates/view/src/page/tsconfig.json"));
    Ok(tsc)
}

/// The page script's tests that need no browser, each `*.test.js` beside it, which Node's own
/// runner finds and runs.
fn page_tests(repo: &Repo<'_>) -> Result<Command> {
    let node = tools::fetched(tools::NODE)?;
    let mut tests = process::command(node, process::Environment::Only(&[]));
    tests
        .current_dir(repo.root.join("crates/view/src/page"))
        .arg("--test");
    Ok(tests)
}

fn test_build() -> Command {
    cargo(&[
        "test",
        "--workspace",
        "--locked",
        "--no-run",
        "--quiet",
        "--message-format",
        "json-render-diagnostics",
    ])
}

fn starlark(
    repo: &Repo<'_>,
    buildifier: &Path,
    files: &[String],
    output: Output,
) -> Result<Option<Command>> {
    let pumpkin = tests_pumpkin(output)?;
    star::place(buildifier, &pumpkin)?;
    Ok(star::check(repo, &pumpkin, files))
}

fn start_tests(runs: &mut Runs<(Check<'_>, String)>, nextest: Option<PathBuf>) {
    if let Some(program) = nextest {
        Check::Nextest.start(runs, self::nextest(&program, &["--workspace"]));
    }
    let mut doc = cargo(&["test", "--doc", "--workspace", "--locked", "--quiet"]);
    doc.env_remove("UPDATE_EXPECT");
    Check::Doctests.start(runs, doc);
}

enum Check<'a> {
    Clippy,
    Rustdoc,
    BuildTests(&'a Path, &'a [String]),
    Starlark,
    Nextest,
    Doctests,
    Lint,
    Rustfmt,
    Prettier,
    TypeScript,
    PageTests,
    TerraformFmt(&'a Terraform),
    TerraformInit(&'a Terraform, &'static str),
    TerraformValidate(&'static str),
}

impl Check<'_> {
    fn name(&self) -> String {
        match self {
            Self::Clippy => "cargo clippy",
            Self::Rustdoc => "cargo doc",
            Self::BuildTests(..) => "cargo test --no-run",
            Self::Starlark => "pumpkin fmt",
            Self::Nextest => "cargo nextest run",
            Self::Doctests => "cargo test --doc",
            Self::Lint => "repository lint",
            Self::Rustfmt => "cargo fmt",
            Self::Prettier => "prettier",
            Self::TypeScript => "tsc",
            Self::PageTests => "node --test",
            Self::TerraformFmt(_) => "terraform fmt",
            Self::TerraformInit(_, dir) => return format!("terraform init {dir}"),
            Self::TerraformValidate(dir) => return format!("terraform validate {dir}"),
        }
        .to_owned()
    }

    fn start(self, runs: &mut Runs<(Self, String)>, mut command: Command) {
        let how = match self {
            Self::Nextest => Run::new(Bound::Within(BUILD_TIMEOUT), Echo::Silent)
                .stdout(Stream::Inherited)
                .stderr(Stream::Inherited),
            Self::Clippy | Self::Rustdoc | Self::BuildTests(..) | Self::Doctests | Self::Lint => {
                Run::new(Bound::Within(BUILD_TIMEOUT), Echo::Silent).foreground()
            }
            Self::Starlark => Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent).foreground(),
            Self::Rustfmt
            | Self::Prettier
            | Self::TypeScript
            | Self::PageTests
            | Self::TerraformFmt(_)
            | Self::TerraformInit(..)
            | Self::TerraformValidate(_) => Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent),
        };
        let shown = shown(&command);
        let name = self.name();
        runs.start((self, shown), &mut command, how.named(&name));
    }
}

/// `command` as a line for `sh`, run through `env` with each variable it removes or sets, so that
/// a failure report shows what its check changes. Variables that every cargo command removes, and
/// those set to this process's value, are left out, so the line holds nothing copied from this
/// process's environment. A command that clears its environment isn't shown doing so.
fn shown(command: &Command) -> String {
    let cargo = process::command("cargo", process::Environment::Cargo);
    let common: Vec<_> = cargo.get_envs().collect();
    let (mut unset, mut set) = (Vec::new(), Vec::new());
    for (name, value) in command.get_envs() {
        if common.contains(&(name, value)) {
            continue;
        }
        match value {
            None => unset.push([OsStr::new("--unset="), name].join(OsStr::new(""))),
            Some(value) if env::var_os(name).as_deref() == Some(value) => {}
            Some(value) => set.push([name, value].join(OsStr::new("="))),
        }
    }
    if unset.is_empty() && set.is_empty() {
        return process::shown(command);
    }
    let mut env = process::command("env", process::Environment::Inherited);
    env.args(unset)
        .args(set)
        .arg(command.get_program())
        .args(command.get_args());
    process::shown(&env)
}

#[derive(Default)]
struct Report {
    errors: Vec<String>,
    passed: Required,
}

/// Whether each check that CI cannot pass without has passed.
#[derive(Default)]
struct Required {
    tests: bool,
    doctests: bool,
}

impl Report {
    fn record<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.errors.push(error.to_string());
                None
            }
        }
    }

    fn completed(
        &mut self,
        check: &Check<'_>,
        command: &str,
        result: std::result::Result<Output, Failure>,
    ) -> Option<Output> {
        let failure = match result {
            Ok(output) => {
                match check {
                    Check::Nextest => self.passed.tests = true,
                    Check::Doctests => self.passed.doctests = true,
                    Check::Clippy
                    | Check::Rustdoc
                    | Check::BuildTests(..)
                    | Check::Starlark
                    | Check::Lint
                    | Check::Rustfmt
                    | Check::Prettier
                    | Check::TypeScript
                    | Check::PageTests
                    | Check::TerraformFmt(_)
                    | Check::TerraformInit(..)
                    | Check::TerraformValidate(_) => {}
                }
                return Some(output);
            }
            Err(failure) => failure,
        };
        let message = match failure {
            Failure::Exited { name, output, .. } => {
                let mut message = format!("{name} failed ({})\n$ {command}", output.status);
                // Cargo writes artifact metadata to stdout and build diagnostics to stderr.
                if !matches!(check, Check::BuildTests(..)) {
                    append_output(&mut message, &output.stdout);
                }
                append_output(&mut message, &output.stderr);
                if let Check::TerraformFmt(tf) = check {
                    append_output(&mut message, tf.format_error().as_bytes());
                }
                message
            }
            failure @ (Failure::Unstarted { .. }
            | Failure::Unwatched { .. }
            | Failure::Unended { .. }) => format!("{failure}\n$ {command}"),
        };
        self.errors.push(message);
        None
    }

    fn finish(mut self) -> Result<()> {
        if self.errors.is_empty() {
            let Required { tests, doctests } = self.passed;
            assert!(
                tests && doctests,
                "CI recorded no failure without both the tests and the doctests passing \
                 (tests: {tests}, doctests: {doctests}): a check that they wait on ended without \
                 starting its dependants or recording why"
            );
            return Ok(());
        }
        self.errors.sort();
        Err(self.errors.join("\n\n").into())
    }
}

fn append_output(message: &mut String, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\r', '\n']);
    if !text.is_empty() {
        message.push('\n');
        message.push_str(text);
    }
}
