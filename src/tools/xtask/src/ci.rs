use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

use stdx::process::{self, Bound, Echo, Failure, Run, Runs, Stream};

use crate::repo::{Repo, STEP_TIMEOUT};
use crate::terraform::{EXAMPLE, MODULE, Terraform};
use crate::{
    BUILD_TIMEOUT, Result, cargo, doc_examples, fmt, root, star, target_dir, tests_pumpkin, tools,
};

pub fn run(repo: &Repo<'_>, full: bool) -> Result<()> {
    let started = Instant::now();
    eprintln!("Running Clippy and repository checks…");
    let mut report = Report::new(full);
    report.record(doc_examples::check(repo));

    let terraform = full.then(|| report.record(Terraform::prepare())).flatten();
    let star = report.record(star::files(repo));
    let mut nextest = report.record(tools::fetched(tools::NEXTEST));

    let mut runs = Runs::default();
    if let Some(tf) = &terraform {
        Check::TerraformFmt(tf).start(&mut runs, tf.fmt());
    }
    Check::Embed.start(&mut runs, embed(full));
    let mut waiting = if full { 2 } else { 1 };
    repository_checks(repo, &mut report, &mut runs);

    while let Some(((check, command), result)) = runs.next().or_else(|| {
        Check::Lint.start(&mut runs, lint(&nextest.take()?));
        runs.next()
    }) {
        // Clippy reads the same embedded files as the test build. Checking the old files makes
        // Cargo check their dependants again on the next run.
        if matches!(check, Check::Embed) {
            Check::Clippy.start(&mut runs, clippy());
        }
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
            Check::Embed | Check::Rustdoc => {
                waiting -= 1;
                if waiting == 0 {
                    build_tests(&mut runs, star.as_ref());
                }
            }
            Check::Clippy if full => Check::Rustdoc.start(&mut runs, rustdoc()),
            Check::BuildTests(files) => match report.record(starlark(repo, files, output)) {
                Some(Some(command)) => Check::Starlark.start(&mut runs, command),
                Some(None) => start_tests(&mut runs, nextest.take(), full),
                None => {}
            },
            Check::Starlark => start_tests(&mut runs, nextest.take(), full),
            Check::Clippy
            | Check::Rustfmt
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

fn repository_checks(repo: &Repo<'_>, report: &mut Report, runs: &mut Runs<(Check<'_>, String)>) {
    let prettier = report.record(fmt::prettier(repo, true)).flatten();
    for (check, command) in [
        (Check::Rustfmt, report.record(fmt::rustfmt(true))),
        (Check::Prettier, prettier),
        (Check::TypeScript, report.record(typescript(repo))),
        (Check::PageTests, report.record(page_tests(repo))),
    ] {
        if let Some(command) = command {
            check.start(runs, command);
        }
    }
}

fn nextest(program: &Path, selection: &[&str]) -> Command {
    let mut nextest = process::command(program, process::Environment::Cargo);
    nextest
        .current_dir(root())
        .args(["nextest", "run", "--locked", "--cargo-quiet"])
        .args(selection)
        .args(["--status-level", "slow", "--final-status-level", "flaky"])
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

fn embed(full: bool) -> Command {
    let mut embed = cargo(&["xtask", "embed"]);
    if full {
        embed.arg("--release");
    }
    embed
}

fn clippy() -> Command {
    let mut clippy = cargo(&[
        "clippy",
        "--quiet",
        "--workspace",
        "--lib",
        "--bins",
        "--tests",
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
        .arg(repo.root.join("src/app/view/src/page/tsconfig.json"));
    Ok(tsc)
}

fn page_tests(repo: &Repo<'_>) -> Result<Command> {
    let node = tools::fetched(tools::NODE)?;
    let mut tests = process::command(node, process::Environment::Only(&[]));
    tests
        .current_dir(repo.root.join("src/app/view/src/page"))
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

fn starlark(repo: &Repo<'_>, files: &[String], output: Output) -> Result<Option<Command>> {
    let pumpkin = tests_pumpkin(output)?;
    let cache = target_dir()?.join("tmp/cache");
    Ok(star::check(repo, &pumpkin, &cache, files))
}

fn build_tests<'a>(runs: &mut Runs<(Check<'a>, String)>, files: Option<&'a Vec<String>>) {
    if let Some(files) = files {
        eprintln!("Building tests…");
        Check::BuildTests(files).start(runs, test_build());
    }
}

fn start_tests(runs: &mut Runs<(Check<'_>, String)>, nextest: Option<PathBuf>, full: bool) {
    if let Some(program) = nextest {
        let selection: &[&str] = if full {
            &["--workspace", "--ignore-default-filter"]
        } else {
            &["--workspace"]
        };
        Check::Nextest.start(runs, self::nextest(&program, selection));
    }
    if full {
        let mut doc = cargo(&["test", "--doc", "--workspace", "--locked", "--quiet"]);
        doc.env_remove("UPDATE_EXPECT");
        Check::Doctests.start(runs, doc);
    }
}

enum Check<'a> {
    Embed,
    Clippy,
    Rustdoc,
    BuildTests(&'a [String]),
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
            Self::Embed => "cargo xtask embed",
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
            Self::Embed
            | Self::Clippy
            | Self::Rustdoc
            | Self::BuildTests(..)
            | Self::Doctests
            | Self::Lint => Run::new(Bound::Within(BUILD_TIMEOUT), Echo::Silent).foreground(),
            Self::Starlark => Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent).foreground(),
            _ => Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent),
        };
        let shown = shown(&command);
        let name = self.name();
        runs.start((self, shown), &mut command, how.named(&name));
    }
}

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

struct Report {
    full: bool,
    errors: Vec<String>,
    passed: Required,
}

#[derive(Default)]
struct Required {
    tests: bool,
    doctests: bool,
}

impl Report {
    fn new(full: bool) -> Self {
        Self {
            full,
            errors: Vec::new(),
            passed: Required::default(),
        }
    }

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
                    Check::Embed
                    | Check::Clippy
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
                if !matches!(check, Check::BuildTests(..)) {
                    append_output(&mut message, &output.stdout);
                }
                append_output(&mut message, &output.stderr);
                if let Check::TerraformFmt(tf) = check {
                    append_output(&mut message, tf.format_error().as_bytes());
                }
                message
            }
            failure => format!("{failure}\n$ {command}"),
        };
        self.errors.push(message);
        None
    }

    fn finish(mut self) -> Result<()> {
        if self.errors.is_empty() {
            let Required { tests, doctests } = self.passed;
            assert!(
                tests && (doctests || !self.full),
                "CI recorded no failure without the tests, and in a full run the doctests, \
                 passing (tests: {tests}, doctests: {doctests}): a check that they wait on ended \
                 without starting its dependants or recording why"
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
