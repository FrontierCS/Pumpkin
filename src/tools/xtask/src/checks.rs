//! Runs checks. One that passes says nothing. Of one that fails, a reader sees how it ended, what
//! is wrong, where, and how to go on, and its log has all that it printed.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, IsTerminal as _};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;

use anstream::adapter::strip_str;
use anstream::{eprint, eprintln};
use stdx::Context as _;

use crate::Result;

const LOGS: &str = "target/ci";

/// Nextest's report, which also has each failed try of a test that then passed.
const FLAKY: &str = "target/nextest/default/junit.xml";

/// A paragraph, such as an error of the compiler, or a snapshot shows no more lines.
const PARAGRAPH: usize = 40;

/// Once a check has shown as many lines, it only names the tests that failed besides.
const CHECK: usize = 200;

/// How a line of a tool starts that only says what ran, or that something above is wrong.
const TOOLS: [&str; 10] = [
    "$ ",
    "error: command `",
    "error: could not compile `",
    "error: could not document `",
    "error: warnings are denied by ",
    "For more information about this error",
    "warning: build failed, waiting ",
    "xtask: `",
    "✔ ",
    "ℹ ",
];

/// The same for nextest and for Rust's test harness.
const HARNESS: [&str; 7] = [
    "error: test run failed",
    "failures:",
    "running 0 tests",
    "running 1 test",
    "test result: ",
    "────",
    "── std",
];

pub struct Check {
    pub name: &'static str,
    command: Command,
    next: Next,
}

/// The command to go on with once a check has failed.
enum Next {
    One(String),
    /// Followed by the package and the name of each test that nextest says failed.
    Test(&'static str),
}

/// How a command ended and what it printed, or why it couldn't.
type Ended = std::result::Result<(ExitStatus, String), String>;

/// Runs the checks of each lane in turn, beside the other lanes. It goes on when one fails, so
/// that one run shows all there is to fix.
pub fn run(lanes: Vec<Vec<Check>>) -> Result<()> {
    let mut left: Vec<_> = lanes.iter().flatten().map(|check| check.name).collect();
    let (ended, ends) = mpsc::channel();
    for lane in lanes {
        let ended = ended.clone();
        thread::spawn(move || {
            for mut check in lane {
                let end = check.run();
                let _ = ended.send((check, end));
            }
        });
    }
    let terminal = io::stderr().is_terminal();
    let (mut failed, mut told) = (Vec::new(), BTreeSet::new());
    while let Some(first) = left.first() {
        if terminal {
            eprint!("running {first}, {} left ({LOGS})", left.len());
        }
        let (check, end) = ends.recv()?;
        if terminal {
            eprint!("\r\u{1b}[K");
        }
        left.retain(|name| *name != check.name);
        if !check.passed(end, &mut told) {
            failed.push(check.name);
        }
    }
    if failed.is_empty() {
        return Ok(());
    }
    Err(format!("failed: {}", failed.join(", ")).into())
}

/// What the check of this name printed when it last ran.
pub fn printed(name: &str) -> Result<String> {
    Ok(short(&fs::read_to_string(format!("{LOGS}/{name}.log"))?))
}

/// Runs `tests`, which rewrite their snapshots, and names each that they rewrote. A test that
/// fails for another reason fails again when it is run to check.
pub fn update(tests: Command) -> Result<()> {
    eprintln!("updating snapshots ({LOGS}/update.log)");
    let (ended, printed) = Check::new("update", tests).run()?;
    let printed = short(&strip_str(&printed).to_string());
    let rewritten = printed
        .lines()
        .filter(|line| line.starts_with("updating: "));
    let rewritten: BTreeSet<_> = rewritten.collect();
    for line in &rewritten {
        eprintln!("{line}");
    }
    if rewritten.is_empty() && ended.success() {
        eprintln!("no snapshot was out of date");
    }
    Ok(())
}

impl Check {
    pub fn new(name: &'static str, command: Command) -> Self {
        let next = Next::One(format!("cargo xtask ci {name}"));
        Self {
            name,
            command,
            next,
        }
    }

    /// Runs the tests of `nextest`, each of which `run` runs again.
    pub fn tests(mut nextest: Command, run: &'static str) -> Self {
        nextest.args(["--no-output-indent", "--show-progress=none"]);
        nextest.args(["--status-level=none", "--final-status-level=flaky"]);
        nextest.arg("--failure-output=final");
        let (name, next) = ("tests", Next::Test(run));
        Self {
            name,
            command: nextest,
            next,
        }
    }

    pub fn next(mut self, next: &str) -> Self {
        self.next = Next::One(next.to_owned());
        self
    }

    fn log(&self) -> String {
        format!("{LOGS}/{}.log", self.name)
    }

    /// Runs the command. Its log grows meanwhile, for a reader who wonders what it does, or who
    /// stops it.
    fn run(&mut self) -> Ended {
        let path = self.log();
        fs::create_dir_all(LOGS).context(LOGS)?;
        let log = File::create(&path).context(&path)?;
        let same = log.try_clone().context(&path)?;
        let terminal = io::stderr().is_terminal();
        let color = if terminal { "always" } else { "never" };
        let command = &mut self.command;
        command.stdin(Stdio::null()).stdout(log).stderr(same);
        command.envs([("CARGO_TERM_COLOR", color), ("CARGO_TERM_QUIET", "true")]);
        let ended = command.status();
        let ended = ended.context(command.get_program().display())?;
        let printed = fs::read(&path).context(&path)?;
        Ok((ended, String::from_utf8_lossy(&printed).into_owned()))
    }

    /// Whether the check passed. Tells what is wrong if not, but for what it `told` before.
    fn passed(&self, ended: Ended, told: &mut BTreeSet<String>) -> bool {
        let (how, passed, printed) = match ended {
            Ok((status, printed)) => (status.to_string(), status.success(), printed),
            Err(error) => (error, false, String::new()),
        };
        let mut findings = match self.next {
            Next::Test(run) => tests(&printed, run),
            Next::One(_) => Vec::new(),
        };
        if passed {
            for (test, _) in &findings {
                eprint!("{test}");
            }
            if !findings.is_empty() {
                eprintln!("What a failed try printed is in {FLAKY}.\n");
            }
            return true;
        }
        let mut above = "";
        if findings.is_empty() {
            let idle = [&TOOLS[..], &HARNESS].concat();
            let mut paragraphs = paragraphs(&short(&printed), &idle);
            let said = !paragraphs.is_empty();
            // Each check that compiles meets the same error.
            paragraphs.retain(|paragraph| told.insert(strip_str(paragraph).to_string()));
            if said && paragraphs.is_empty() {
                above = ", as above";
            }
            let unnamed = |paragraph| (String::new(), paragraph);
            findings = paragraphs.into_iter().map(unnamed).collect();
        }
        let log = self.log();
        let failed = format!("\u{1b}[1;31mFAILED {}\u{1b}[0m", self.name);
        eprintln!("{failed}: {how}{above} ({log})");
        let mut lines = 0;
        for (test, said) in &findings {
            if lines < CHECK {
                eprintln!("{test}{said}\n");
            } else if test.is_empty() {
                eprintln!("The rest is in {log}.\n");
                break;
            } else {
                eprint!("{test}");
            }
            lines += said.lines().count() + 1;
        }
        if let (Next::One(next), "") = (&self.next, above) {
            eprintln!("next: {next}\n");
        }
        false
    }
}

/// `text`, in which each path below the checkout starts there.
fn short(text: &str) -> String {
    let checkout = env!("CARGO_MANIFEST_DIR").trim_end_matches("src/tools/xtask");
    let text = text.replace(&format!("file://{checkout}"), "");
    text.replace(checkout, "")
}

/// What `text` says, by paragraph, without the lines that start as an `idle` one does.
fn paragraphs(text: &str, idle: &[&str]) -> Vec<String> {
    let mut kept = Vec::new();
    for line in text.lines() {
        let plain = strip_str(line).to_string();
        let failed = plain.starts_with("test ") && plain.ends_with(" ... FAILED");
        if failed || idle.iter().any(|start| plain.starts_with(start)) {
            continue;
        }
        if plain.starts_with("error: `") {
            // Cargo counts a crate's lints right below the last one, where another may follow.
            kept.extend(["", line, ""]);
        } else {
            // A terminal's line may hold colors alone.
            kept.push(if plain.is_empty() { "" } else { line });
        }
    }
    let mut paragraphs = Vec::new();
    for paragraph in kept.join("\n").split("\n\n") {
        let paragraph = paragraph.trim_matches('\n');
        if paragraph.is_empty() {
            continue;
        }
        paragraphs.push(cut(paragraph));
    }
    paragraphs
}

/// The first lines of `text`, and how many more it has.
fn cut(text: &str) -> String {
    let mut lines: Vec<_> = text.lines().take(PARAGRAPH).collect();
    let more = text.lines().count() - lines.len();
    let rest = format!("… {more} more lines");
    if more > 0 {
        lines.push(&rest);
    }
    lines.join("\n")
}

/// Each test that failed or passed on a retry, as nextest `printed` them: a line with how it
/// ended and the command that runs it again, and what it said.
fn tests(printed: &str, run: &str) -> Vec<(String, String)> {
    let mut tests: Vec<(String, String, String)> = Vec::new();
    for line in printed.lines() {
        let plain = strip_str(line).to_string();
        if let Some((how, which)) = ended(&plain) {
            tests.push((how, which, String::new()));
        } else if let Some((_, which, said)) = tests.last_mut() {
            // The harness lists the name of each test that failed, below `failures:`.
            let listed = plain.strip_prefix("    ");
            if !listed.is_some_and(|name| which.ends_with(&format!(" {name}"))) {
                said.push_str(line);
                said.push('\n');
            }
        }
    }
    // The shortest first, so that a long one hides the fewest.
    tests.sort_by_key(|(_, _, said)| said.len());
    let told = tests.into_iter().map(|(how, which, said)| {
        let test = format!("{how} {run} {which}\n");
        let said = match snapshot(&strip_str(&said).to_string()) {
            Some(diff) => format!("{diff}\nif `+` is right: {run} --update {which}"),
            // It may quote a tool's lines.
            None => paragraphs(&said, &HARNESS).join("\n\n"),
        };
        (test, said)
    });
    told.collect()
}

/// How a test ended, and its package and name, as in
/// `  TRY 3 FAIL [   0.016s] stdx::it relays_whole_characters`.
fn ended(line: &str) -> Option<(String, String)> {
    let (how, test) = line.strip_prefix(' ')?.split_once(" [")?;
    let (_, test) = test.split_once("s] ")?;
    let (binary, name) = test.split_once(' ')?;
    let package = binary.split("::").next()?;
    let how = how.trim_start();
    let status = !how.contains(|c: char| c.is_ascii_lowercase());
    status.then(|| (how.to_owned(), format!("--package {package} {name}")))
}

/// The lines that differ in a failed snapshot. `expect-test` prints the old text, the new one,
/// and both in one, told apart by colors alone.
fn snapshot(said: &str) -> Option<String> {
    let (at, texts) = said.split_once("\nExpect:\n----\n")?;
    let (old, texts) = texts.split_once("\n----\n\nActual:\n----\n")?;
    let (new, _) = texts.split_once("\n----\n\nDiff:\n----\n")?;
    let at = short(at.lines().find(|line| line.contains("-->"))?);
    let dir = tempfile::tempdir().ok()?;
    let paths = [("old", old), ("new", new)].map(|(name, text)| {
        let path = dir.path().join(name);
        fs::write(&path, format!("{text}\n")).map(|()| path)
    });
    let mut git = Command::new("git");
    // Else a hunk's header quotes a line above it.
    git.args(["-c", "diff.default.xfuncname=^$", "diff", "--no-index"]);
    git.args(["--no-ext-diff", "--color=always", "--unified=1"]);
    let diff = git.args(paths.into_iter().flatten()).output().ok()?;
    // Its first lines name the two files.
    let diff: Vec<_> = str::from_utf8(&diff.stdout).ok()?.lines().skip(4).collect();
    Some(format!("{at}\n{}", cut(&diff.join("\n"))))
}
