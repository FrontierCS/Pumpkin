//! Runs the tests, and the other checks that a PR must pass.

use std::env;
use std::process::Command;

use crate::binaries::Embed;
use crate::checks::{self, Check};
use crate::flags::Test;
use crate::tools::{NEXTEST, NODE, TSC, fetched};
use crate::{Result, cargo, command, fmt, read};

/// Every package as its tests are built. Those of the guides read the schemas of the keys, which
/// other builds leave out.
pub const ALL: [&str; 3] = ["--workspace", "--features", "guides/schemars"];

/// Each runs a test that failed again.
const TEST: &str = "cargo xtask test";
const LIVE: &str = "cargo xtask live containerd";

/// Runs the checks that a PR must pass, and if `full` a release's too, or just the one that
/// `only` names.
pub fn check(full: bool, only: Option<&str>) -> Result<()> {
    let clippy = |packages: &[&str]| {
        let mut clippy = cargo(&["clippy", "--locked", "--keep-going", "--tests"]);
        clippy.args(packages).env("CARGO_BUILD_WARNINGS", "deny");
        clippy
    };
    let mut cargos = vec![
        embed(if full { Embed::Release } else { Embed::Debug })?,
        Check::new("clippy", clippy(&["--workspace", "--lib", "--bins"])),
        // By itself, as the schemas could hide a warning that a release's build has.
        Check::new("clippy-guides", clippy(&packages(Some("guides")))),
        Check::tests(nextest(None)?, TEST),
    ];
    if full || only.is_some() {
        let mut docs = cargo(&["doc", "--workspace", "--no-deps", "--locked"]);
        docs.arg("--keep-going");
        docs.env("RUSTDOCFLAGS", "--deny warnings");
        let mut examples = cargo(&["test", "--doc", "--locked", "--no-fail-fast"]);
        examples.args(ALL);
        cargos.extend([Check::new("docs", docs), Check::new("examples", examples)]);
    }
    let page = "src/app/view/src/page";
    let mut types = Command::new(fetched(TSC)?);
    types.args(["--project", page]);
    let mut page_tests = Command::new(fetched(NODE)?);
    page_tests.args(["--test", "--stack-trace-limit=1"]);
    page_tests.current_dir(page);
    let mut lanes = vec![
        cargos,
        vec![fmt::rust(Some("--check"))?],
        vec![fmt::markdown(None)?],
        vec![Check::new("page-types", types)],
        vec![Check::new("page-tests", page_tests)],
    ];
    if let Some(only) = only {
        let names: Vec<_> = lanes.iter().flatten().map(|check| check.name).collect();
        if !names.contains(&only) {
            let names = names.join(", ");
            return Err(format!("no check is named `{only}`: name one of {names}").into());
        }
        lanes.retain(|lane| lane.iter().any(|check| check.name == only));
        for lane in &mut lanes {
            // Cargo's others embed what it builds.
            lane.retain(|check| ["embed", only].contains(&check.name));
        }
    }
    checks::run(lanes)?;
    eprintln!("xtask: passed");
    Ok(())
}

pub enum Tests {
    Ci,
    /// Those that need containerd and BuildKit.
    Live,
}

/// Runs tests, after rewriting their snapshots on an update.
pub fn test(which: &Tests, args: &Test) -> Result<()> {
    let (package, filter) = (args.package.as_deref(), args.filter.as_deref());
    let live = &["--profile", "live", "--run-ignored", "only"];
    let (how, run, mode, ignored): (_, _, &[&str], _) = match which {
        Tests::Ci => (Embed::Debug, TEST, &["--retries", "0"], None),
        Tests::Live => (Embed::Release, LIVE, live, Some("--ignored")),
    };
    // A live test takes the release `sandboxd` from there, even if its package embeds nothing.
    if matches!(which, Tests::Live) || embeds(package)? {
        // By itself: with an earlier build, tests could pass, or write wrong snapshots.
        checks::run(vec![vec![embed(how)?]])?;
    }
    if args.update {
        // Not by nextest: `expect-test` finds a snapshot by its line in the file that was
        // compiled, and only the process that moved it knows where it went.
        let mut tests = cargo(&["test", "--locked", "--no-fail-fast", "--tests"]);
        tests.args(packages(package)).args(filter);
        // One thread, as some tests change their process's environment.
        tests.args(["--", "--test-threads=1", "--show-output"]);
        tests.args(ignored).env("UPDATE_EXPECT", "1");
        checks::update(tests)?;
    }
    let mut tests = nextest(package)?;
    tests.args(mode).args(filter);
    checks::run(vec![vec![Check::tests(tests, run)]])?;
    eprintln!("xtask: passed");
    Ok(())
}

/// Builds what the crates that the other checks build embed.
fn embed(how: Embed) -> Result<Check> {
    let mut embed = Command::new(env::current_exe()?);
    embed.arg("embed");
    if let Embed::Release = how {
        embed.arg("--release");
    }
    Ok(Check::new("embed", embed))
}

/// Whether the tests of `package`, or of every one, build the crate that embeds executables.
fn embeds(package: Option<&str>) -> Result<bool> {
    let Some(package) = package else {
        return Ok(true);
    };
    let mut tree = cargo(&["tree", "--locked", "--prefix", "none", "--package", package]);
    Ok(read(&mut tree)?
        .lines()
        .any(|line| line.starts_with("embedded ")))
}

fn nextest(package: Option<&str>) -> Result<Command> {
    let nextest = ["nextest", "run", "--locked", "--no-fail-fast"];
    let mut nextest = command(fetched(NEXTEST)?, &nextest);
    nextest.args(packages(package));
    Ok(nextest)
}

/// Cargo's arguments for `package`, or for every one.
fn packages(package: Option<&str>) -> Vec<&str> {
    match package {
        Some("guides") => vec!["--package", "guides", "--all-features"],
        Some(package) => vec!["--package", package],
        None => ALL.to_vec(),
    }
}
