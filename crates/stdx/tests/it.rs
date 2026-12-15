#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use expect_test::{Expect, expect};
use rustix::net::sockopt;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, WaitOptions};
use stdx::Deadline;
use stdx::process::{Bound, Echo, Environment, Failure, Run, Stream};
use stdx::terminal::{Relay, Text};

#[cfg(target_os = "linux")]
#[path = "it/dns.rs"]
mod dns;
#[path = "it/running.rs"]
mod running;

/// How long a stand-in that hangs first runs before its bound, which [`check`] doubles until the
/// stand-in has started its process by then.
// The floor: the doubling finds the bound by which `sh` starts on this machine.
const LIMIT: Duration = Duration::from_millis(1);

// Where the bound isn't what a test is about: one that no test comes near, as nextest ends each
// test within 5 s.
const LONG_BOUND: Bound = Bound::Within(Duration::from_mins(1));

#[derive(Clone, Copy)]
enum Caller<'a> {
    /// Silent, within this long of the stand-in's start, or twice that, and so on, until the
    /// stand-in has started its process by then, with its standard error sent as said.
    Waits(Duration, Stream),
    /// Silent, by a deadline this long from now, or twice that, and so on, until the stand-in
    /// had started by then.
    Until(Duration),
    /// Echoed, by a deadline that has passed, in a directory that doesn't exist, where the
    /// stand-in can't start.
    Late,
    Runs(Run<'a>),
}

#[expect(
    clippy::disallowed_methods,
    reason = "`test_support::TestDir` depends on stdx, so stdx's tests make their scratch with \
              `tempfile`"
)]
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Runs `script` with `sh`, from `caller`, in a directory of its own, and checks how it ended,
/// what this process printed meanwhile, and how each process whose ID it wrote, a line each, to
/// `pids` there ended, against `expect`. A script writes an ID once it has started that process,
/// so a test that waits for the ID never rests on how slowly this machine starts `sh`. A script
/// whose run kills its group, and that keeps running after it starts a process, runs its last
/// command with `exec`: a shell killed while it waits for a child can reap that process before
/// this one does. A process still running once the run has ended is ended by SIGTERM.
fn check(script: &str, caller: Caller<'_>, expect: &Expect) {
    // Adopted, a process the script left can be waited for.
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let pids = || fs::read_to_string(dir.path().join("pids")).unwrap_or_default();
    let printing = Printing::start();
    let ended = match caller {
        Caller::Waits(mut limit, stderr) => loop {
            let how = Run::new(Bound::Within(limit), Echo::Silent).stderr(stderr);
            match run(script, dir.path(), how) {
                // Killed before it wrote what it started, so this run says nothing of what the
                // kill reaches. A process it had started by then was killed with it.
                Err(Failure::Unended { .. }) if pids().is_empty() => {
                    limit = limit.saturating_mul(2);
                }
                Err(Failure::Unended { .. }) => break "killed at its bound".to_owned(),
                ran => break ended(&ran),
            }
        },
        Caller::Until(mut limit) => loop {
            let how = Run::new(Bound::By(Deadline::after(limit)), Echo::Silent);
            match run(script, dir.path(), how) {
                Err(Failure::Unended { started: false, .. }) => limit = limit.saturating_mul(2),
                ran => break ended(&ran),
            }
        },
        Caller::Late => {
            let how = Run::new(Bound::By(Deadline::after(Duration::ZERO)), Echo::Line);
            ended(&run(script, &dir.path().join("absent"), how))
        }
        Caller::Runs(how) => ended(&run(script, dir.path(), how)),
    };
    let printed = printing.stop();
    let started: Vec<String> = (pids().lines())
        .map(|pid| reaped(pid.parse().unwrap()))
        .collect();
    expect.assert_eq(&format!(
        "{ended}\n{printed}the processes it started: {started:?}"
    ));
}

fn run(script: &str, dir: &Path, how: Run<'_>) -> Result<Output, Failure> {
    let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
    command.args(["-c", script]).current_dir(dir);
    stdx::process::run(&mut command, how)
}

fn ended(ran: &Result<Output, Failure>) -> String {
    match ran {
        Ok(output) => written(output),
        Err(failure @ Failure::Exited { output, .. }) => format!("{failure}\n{}", written(output)),
        Err(failure) => failure.to_string(),
    }
}

fn written(output: &Output) -> String {
    format!(
        "exited with {}, with {} bytes of standard output and {} of standard error",
        output.status,
        output.stdout.len(),
        output.stderr.len()
    )
}

/// This process's standard output and error, sent to files of their own until [`Printing::stop`].
struct Printing {
    dir: tempfile::TempDir,
    stdout: OwnedFd,
    stderr: OwnedFd,
}

impl Printing {
    fn start() -> Self {
        let dir = scratch();
        let stdout = saved(rustix::stdio::stdout());
        let stderr = saved(rustix::stdio::stderr());
        rustix::stdio::dup2_stdout(File::create(dir.path().join("stdout")).unwrap()).unwrap();
        rustix::stdio::dup2_stderr(File::create(dir.path().join("stderr")).unwrap()).unwrap();
        Self {
            dir,
            stdout,
            stderr,
        }
    }

    /// Gives this process's standard output and error back, and shows what each took meanwhile.
    fn stop(self) -> String {
        rustix::stdio::dup2_stdout(&self.stdout).unwrap();
        rustix::stdio::dup2_stderr(&self.stderr).unwrap();
        let shown = ["stdout", "stderr"].map(|stream| {
            let printed = fs::read_to_string(self.dir.path().join(stream)).unwrap();
            if printed.is_empty() {
                return String::new();
            }
            format!("this process's {stream}: {printed:?}\n")
        });
        shown.concat()
    }
}

/// A copy of `fd` that no child gets.
fn saved(fd: impl AsFd) -> OwnedFd {
    rustix::io::fcntl_dupfd_cloexec(fd, 0).unwrap()
}

/// How process `pid`, which [`check`] made this process's child, ended, once it has, as SIGTERM
/// ends it if it still runs.
fn reaped(pid: i32) -> String {
    let pid = Pid::from_raw(pid).unwrap();
    // One already killed, or exited, stays so.
    rustix::process::kill_process(pid, Signal::TERM).unwrap();
    let waited = rustix::process::waitpid(Some(pid), WaitOptions::empty()).unwrap();
    let (_, status) = waited.unwrap();
    ExitStatus::from_raw(status.as_raw()).to_string()
}

// Each stream is more than the 64 KiB that a pipe holds, so the run reads both as it goes.
#[test]
fn captures() {
    check(
        "head --bytes=200000 /dev/zero; head --bytes=300000 /dev/zero >&2",
        Caller::Runs(Run::new(LONG_BOUND, Echo::Silent)),
        &expect![[r#"
            exited with exit status: 0, with 200000 bytes of standard output and 300000 of standard error
            the processes it started: []"#]],
    );
}

#[test]
fn a_completion_starts_work_while_another_child_waits() {
    let dir = scratch();
    let shell = |script: &str| {
        let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
        command.args(["-c", script]).current_dir(dir.path());
        command
    };
    // Both write more than a pipe holds. The first can finish only after the successor runs.
    let mut first = shell(
        "head --bytes=200000 /dev/zero; touch first; while test ! -e successor; do sleep 0.01; done; cat",
    );
    let mut second = shell(
        "head --bytes=300000 /dev/zero >&2; while test ! -e first; do sleep 0.01; done; exit 7",
    );
    let mut absent = stdx::process::command("pumpkin-absent", Environment::Only(&[]));
    let how = Run::new(LONG_BOUND, Echo::Silent);
    let brief =
        Run::new(Bound::Within(Duration::from_millis(10)), Echo::Silent).stderr(Stream::Inherited);
    let mut runs = stdx::process::Runs::default();
    runs.start("first", &mut first, how.input(b"hello"));
    runs.start("absent", &mut absent, how);
    runs.start("hanging", &mut shell("exec sleep 60"), brief);
    runs.start("second", &mut second, how);

    let mut ends = Vec::new();
    while let Some((tag, result)) = runs.next() {
        ends.push(tag);
        match tag {
            "first" => {
                let output = result.unwrap();
                assert_eq!(output.stdout.len(), 200_005);
                assert!(output.stdout.ends_with(b"hello"));
            }
            "absent" => assert!(matches!(result, Err(Failure::Unstarted { .. }))),
            "hanging" => assert!(matches!(
                result,
                Err(Failure::Unended { started: true, .. })
            )),
            "second" => {
                assert!(matches!(result, Err(Failure::Exited { output, .. })
                    if output.status.code() == Some(7) && output.stderr.len() == 300_000));
                runs.start("successor", &mut shell("touch successor"), how);
            }
            "successor" => assert!(result.is_ok()),
            _ => panic!("unexpected completion {tag}"),
        }
    }
    ends.sort_unstable();
    assert_eq!(ends, ["absent", "first", "hanging", "second", "successor"]);
}

#[test]
fn an_exit_first_observed_after_the_bound_times_out_unless_cancelled() {
    for cancel in [false, true] {
        let dir = scratch();
        let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
        command
            .current_dir(dir.path())
            .args(["-c", "echo $$ > pid"]);
        let how = Run::new(Bound::Within(LIMIT), Echo::Silent);
        let before_spawn = std::cell::Cell::new(true);
        let pid = dir.path().join("pid");
        let result = stdx::process::run_interruptible(&mut command, how, &|| {
            if before_spawn.replace(false) {
                return false;
            }
            // Resume the caller only once both the exit and the deadline are pending.
            rustix::process::waitid(
                WaitId::Pid(wait_for_pid(&pid)),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .unwrap();
            stdx::time::wait_until(Deadline::after(LIMIT)).unwrap();
            cancel
        });
        if cancel {
            assert!(result.unwrap().is_none());
        } else {
            assert!(matches!(
                result,
                Err(Failure::Unended { started: true, .. })
            ));
        }
        assert!(matches!(
            rustix::process::waitpid(Some(wait_for_pid(&pid)), WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
    }
}

#[test]
fn an_expired_run_sends_no_input() {
    let dir = scratch();
    let mut child = stdx::process::command("sh", Environment::Only(&["PATH"]));
    child
        .current_dir(dir.path())
        .args(["-c", "echo $$ > pid; kill -STOP $$"]);
    let how = Run::new(Bound::Within(LIMIT), Echo::Silent).input(b"request");
    let mut runs = stdx::process::Runs::default();
    runs.start((), &mut child, how);

    // Keep the read end so we can inspect every byte sent, even after the child dies.
    let pid = wait_for_pid(&dir.path().join("pid"));
    let input = File::open(format!("/proc/{pid}/fd/0")).unwrap();
    stdx::time::wait_until(Deadline::after(LIMIT)).unwrap();
    assert!(matches!(
        runs.next(),
        Some(((), Err(Failure::Unended { started: true, .. })))
    ));
    assert_eq!(std::io::read_to_string(input).unwrap(), "");
}

#[test]
fn a_child_that_exited_after_its_bound_times_out_when_next_polled() {
    let dir = scratch();
    let mut late = stdx::process::command("sh", Environment::Only(&["PATH"]));
    late.current_dir(dir.path())
        .args(["-c", "echo $$ > pid; exec sleep 0.05"]);
    let mut healthy = stdx::process::command("true", Environment::Only(&["PATH"]));
    let brief = Run::new(Bound::Within(Duration::from_millis(10)), Echo::Silent);
    let how = Run::new(LONG_BOUND, Echo::Silent);
    let mut runs = stdx::process::Runs::default();
    runs.start("late", &mut late, brief);
    runs.start("healthy", &mut healthy, how);

    // Leave the late child's exit waiting for the set to observe and reap.
    let output = run(
        "while test ! -s pid; do sleep 0.01; done; cat pid",
        dir.path(),
        how,
    )
    .unwrap();
    let pid = stdx::process::printed(output).unwrap().parse().unwrap();
    let pid = Pid::from_raw(pid).unwrap();
    rustix::process::waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
    let mut outcomes: std::collections::BTreeMap<_, _> = runs.collect();
    assert!(matches!(
        outcomes.remove("late"),
        Some(Err(Failure::Unended { started: true, .. }))
    ));
    assert!(outcomes.remove("healthy").unwrap().is_ok());
    assert!(matches!(
        rustix::process::waitpid(Some(pid), WaitOptions::NOHANG),
        Err(rustix::io::Errno::CHILD)
    ));
}

#[test]
fn dropping_the_set_reaps_a_running_child() {
    let dir = scratch();
    let mut waiting = stdx::process::command("sh", Environment::Only(&["PATH"]));
    waiting
        .current_dir(dir.path())
        .args(["-c", "echo $$ > pid; exec sleep 60"]);
    let mut ready = stdx::process::command("sh", Environment::Only(&["PATH"]));
    ready
        .current_dir(dir.path())
        .args(["-c", "while test ! -s pid; do sleep 0.01; done"]);
    let mut runs = stdx::process::Runs::default();
    let how = Run::new(LONG_BOUND, Echo::Silent);
    runs.start("waiting", &mut waiting, how);
    runs.start("ready", &mut ready, how);
    let (tag, output) = runs.next().unwrap();
    assert_eq!(tag, "ready");
    output.unwrap();
    drop(runs);
    let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    assert!(matches!(
        rustix::process::waitpid(Some(pid), WaitOptions::NOHANG),
        Err(rustix::io::Errno::CHILD)
    ));
}

#[test]
fn leaves() {
    check(
        "sleep 60 & echo $! >>pids",
        Caller::Waits(LIMIT, Stream::Captured),
        &expect![[r#"
            killed at its bound
            the processes it started: ["signal: 9 (SIGKILL)"]"#]],
    );
}

// What it started, with its output closed, ends with the run, though the run succeeds.
#[test]
fn leaves_closed() {
    check(
        "sleep 60 >/dev/null 2>&1 & echo $! >>pids",
        Caller::Runs(Run::new(LONG_BOUND, Echo::Silent)),
        &expect![[r#"
            exited with exit status: 0, with 0 bytes of standard output and 0 of standard error
            the processes it started: ["signal: 9 (SIGKILL)"]"#]],
    );
}

// In this process's group, the command alone is killed at the bound. Its sleep is short, as a
// run killed before it wrote its ID leaves one that no one ends.
#[test]
fn hangs_inherited() {
    check(
        "sleep 3 & echo $! >>pids; wait",
        Caller::Waits(LIMIT, Stream::Inherited),
        &expect![[r#"
            killed at its bound
            the processes it started: ["signal: 15 (SIGTERM)"]"#]],
    );
}

#[test]
fn unended() {
    let how = Run::new(Bound::Within(Duration::from_millis(1)), Echo::Silent);
    check(
        "exec sleep 60",
        Caller::Runs(how),
        &expect![[r#"
        `sh` didn't end within 0.001 s, so it was killed: expected it to end by then
        the processes it started: []"#]],
    );
}

#[test]
fn unended_by() {
    check(
        "exec sleep 60",
        Caller::Until(Duration::from_millis(1)),
        &expect![[r#"
            `sh` hadn't ended by its deadline, so it was killed: expected it to end by then
            the processes it started: []"#]],
    );
}

// A process it started holds its input open, unread, past the bound.
#[test]
fn unended_fed() {
    let input = vec![b'x'; 1 << 20];
    let how = Run::new(Bound::Within(Duration::from_millis(500)), Echo::Silent).input(&input);
    check(
        "exec 3<&0; sleep 5 <&3 >/dev/null 2>&1 3<&- & exit 0",
        Caller::Runs(how),
        &expect![[r#"
            `sh` didn't end within 0.5 s, so it was killed: expected it to end by then
            the processes it started: []"#]],
    );
}

#[test]
fn late() {
    check(
        "echo $$ >>pids",
        Caller::Late,
        &expect![[r#"
        `sh` didn't start, as its deadline had passed: expected one that leaves it time
        the processes it started: []"#]],
    );
}

#[test]
fn zero_bound() {
    let how = Run::new(Bound::Within(Duration::ZERO), Echo::Line);
    check(
        "echo $$ >>pids",
        Caller::Runs(how),
        &expect![[r#"
        `sh` didn't start, as its bound was 0 s: expected a bound that leaves it time
        the processes it started: []"#]],
    );
}

#[test]
fn at_cap() {
    check(
        "head --bytes=134217728 /dev/zero",
        Caller::Runs(Run::new(LONG_BOUND, Echo::Silent)),
        &expect![[r#"
            exited with exit status: 0, with 134217728 bytes of standard output and 0 of standard error
            the processes it started: []"#]],
    );
}

// One byte past the 128 MiB that a run captures, with a process started first, which the kill
// reaches.
#[test]
fn capped() {
    check(
        "sleep 60 & echo $! >>pids; exec head --bytes=134217729 /dev/zero",
        Caller::Runs(Run::new(LONG_BOUND, Echo::Silent)),
        &expect![[r#"
            running `sh` failed: its standard output passed the 128 MiB that a run captures, so it was killed: expected less
            the processes it started: ["signal: 9 (SIGKILL)"]"#]],
    );
}

// The input and the output are each more than the 64 KiB that a pipe holds, so the run writes
// and reads as it goes.
#[test]
fn fed() {
    let input = vec![b'x'; 300_000];
    let how = Run::new(LONG_BOUND, Echo::Silent).input(&input);
    check(
        "cat",
        Caller::Runs(how),
        &expect![[r#"
        exited with exit status: 0, with 300000 bytes of standard output and 0 of standard error
        the processes it started: []"#]],
    );
}

// More than the 64 KiB that a pipe holds, so the write is cut short when the command exits.
#[test]
fn fed_unread() {
    let input = vec![b'x'; 300_000];
    let how = Run::new(LONG_BOUND, Echo::Silent).input(&input);
    check(
        "exit 4",
        Caller::Runs(how),
        &expect![[r#"
        `sh` failed with exit status: 4 and wrote nothing to standard error: expected it to exit with 0
        exited with exit status: 4, with 0 bytes of standard output and 0 of standard error
        the processes it started: []"#]],
    );
}

#[test]
fn exited() {
    let how = Run::new(LONG_BOUND, Echo::Silent).named("the script");
    check(
        "echo some words; printf '  it broke.\\n\\n' >&2; exit 3",
        Caller::Runs(how),
        &expect![[r#"
            `the script` failed with exit status: 3: it broke: fix what it reports
            exited with exit status: 3, with 11 bytes of standard output and 13 of standard error
            the processes it started: []"#]],
    );
}

#[test]
fn signalled() {
    check(
        "kill -s KILL $$",
        Caller::Runs(Run::new(LONG_BOUND, Echo::Silent)),
        &expect![[r#"
            `sh` failed with signal: 9 (SIGKILL) and wrote nothing to standard error: expected it to exit with 0
            exited with signal: 9 (SIGKILL), with 0 bytes of standard output and 0 of standard error
            the processes it started: []"#]],
    );
}

#[test]
fn echoed_inherited() {
    let how = Run::new(LONG_BOUND, Echo::Line)
        .stdout(Stream::Inherited)
        .stderr(Stream::Inherited);
    check(
        "echo out; echo err >&2; exit 1",
        Caller::Runs(how),
        &expect![[r#"
            `sh` failed with exit status: 1: fix what it printed above
            exited with exit status: 1, with 0 bytes of standard output and 0 of standard error
            this process's stdout: "out\n"
            this process's stderr: "$ sh -c 'echo out; echo err >&2; exit 1'\nerr\n"
            the processes it started: []"#]],
    );
}

#[test]
fn discarded() {
    let how = Run::new(LONG_BOUND, Echo::Silent)
        .stdout(Stream::Discarded)
        .stderr(Stream::Discarded);
    check(
        "echo out; echo err >&2; exit 1",
        Caller::Runs(how),
        &expect![[r#"
            `sh` failed with exit status: 1, its standard error discarded: expected it to exit with 0
            exited with exit status: 1, with 0 bytes of standard output and 0 of standard error
            the processes it started: []"#]],
    );
}

/// Reports the shell's process group on stdout and copies its input to stderr.
fn group(how: Run<'_>) -> (String, Vec<u8>) {
    let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
    // The fifth field of `stat` is the process's group.
    command.args(["-c", "echo $$ $(cut -d ' ' -f 5 /proc/$$/stat); cat >&2"]);
    let output = stdx::process::run(&mut command, how).unwrap();
    let printed = str::from_utf8(&output.stdout).unwrap();
    let (pid, group) = printed.trim_end().split_once(' ').unwrap();
    let ours = rustix::process::getpgrp().as_raw_nonzero().to_string();
    let group = match (group == pid, group == ours) {
        (true, false) => "the group that it leads".to_owned(),
        (false, true) => "this process's group".to_owned(),
        (true, true) | (false, false) => format!("group {group}, as process {pid}"),
    };
    (group, output.stderr)
}

#[test]
fn own_group() {
    let how = Run::new(LONG_BOUND, Echo::Silent);
    expect!["the group that it leads"].assert_eq(&group(how).0);
}

#[test]
fn callers_group() {
    let how = Run::new(LONG_BOUND, Echo::Silent).stderr(Stream::Inherited);
    expect!["this process's group"].assert_eq(&group(how).0);
}

#[test]
fn foreground_captured() {
    let how = Run::new(LONG_BOUND, Echo::Silent)
        .foreground()
        .input(b"diagnostic");
    let (group, stderr) = group(how);
    expect!["this process's group"].assert_eq(&group);
    assert_eq!(stderr, b"diagnostic");
}

#[test]
fn echo_failed() {
    let stderr = saved(rustix::stdio::stderr());
    rustix::stdio::dup2_stderr(File::options().write(true).open("/dev/full").unwrap()).unwrap();
    let mut command = stdx::process::command("true", Environment::Only(&["PATH"]));
    let ran = stdx::process::run(&mut command, Run::new(LONG_BOUND, Echo::Line));
    rustix::stdio::dup2_stderr(&stderr).unwrap();
    expect![[r#"`true` didn't start: echoing it failed: No space left on device (os error 28): expected this process's standard error to take the echo"#]]
    .assert_eq(&ran.unwrap_err().to_string());
}

#[test]
fn cargo_environment() {
    // Cargo sets them for the test it runs.
    assert!(env::var_os("CARGO_PKG_NAME").is_some() && env::var_os("PATH").is_some());
    let mut command = stdx::process::command("sh", Environment::Cargo);
    let script = "echo ${CARGO_PKG_NAME-unset} ${CARGO_MANIFEST_DIR-unset} ${PATH+set}";
    command.args(["-c", script]);
    let ran = stdx::process::run(&mut command, Run::new(LONG_BOUND, Echo::Silent));
    expect!["unset unset set"].assert_eq(&stdx::process::printed(ran.unwrap()).unwrap());
}

// Its last 4096 bytes start within a character of two bytes, and it ends with a period.
#[test]
fn reported() {
    let mut input = "ü".repeat(2049).into_bytes();
    input.extend(b"x.\n");
    let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
    command.args(["-c", "cat >&2; exit 1"]);
    let how = Run::new(LONG_BOUND, Echo::Silent).input(&input);
    let failure = stdx::process::run(&mut command, how).unwrap_err();
    let reported = failure.reported();
    let chars: Vec<char> = reported.chars().collect();
    let shown = format!(
        "{} characters, {} of them ü, ending in {:?}",
        chars.len(),
        chars.iter().filter(|&&c| c == 'ü').count(),
        chars.last().unwrap()
    );
    expect!["2047 characters, 2046 of them ü, ending in 'x'"].assert_eq(&shown);
}

#[test]
fn unstarted() {
    let dir = scratch();
    let only = Environment::Only(&["PATH"]);
    let run = |command: &mut std::process::Command| {
        let failure = stdx::process::run(command, Run::new(LONG_BOUND, Echo::Silent));
        failure.unwrap_err().to_string()
    };
    let in_dir = |dir: &Path| {
        let mut command = stdx::process::command("true", only);
        command.current_dir(dir);
        command
    };
    let mut absent = stdx::process::command("pumpkin-absent", only);
    absent.args(["nextest", "run", "--workspace"]);
    let mut at = stdx::process::command(dir.path().join("absent"), only);
    let script = dir.path().join("script");
    fs::write(&script, "#!/absent/interpreter\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut interpreted = stdx::process::command(&script, only);
    let mut long = stdx::process::command("sh", only);
    // Past the 128 KiB that Linux takes of one argument.
    long.args(["-c".to_owned(), "x".repeat(200_000)]);
    let mut spawned = stdx::process::command("pumpkin-absent", only);
    let spawned = stdx::process::spawn(&mut spawned, Stdio::null(), Stdio::null(), Stdio::null());
    let shown = [
        run(&mut absent),
        run(&mut at),
        run(&mut interpreted),
        run(&mut in_dir(&dir.path().join("absent"))),
        run(&mut in_dir(&script)),
        run(&mut long),
        spawned.unwrap_err(),
    ];
    let shown = shown
        .join("\n")
        .replace(dir.path().to_str().unwrap(), "$DIR");
    expect![[r#"
        `pumpkin-absent nextest run` didn't start: No such file or directory (os error 2): install `pumpkin-absent` on `PATH`
        `$DIR/absent` didn't start: No such file or directory (os error 2): expected a program at `$DIR/absent`
        `$DIR/script` didn't start: No such file or directory (os error 2): expected the interpreter that the first line of `$DIR/script` names to exist
        `true` didn't start: No such file or directory (os error 2): expected its working directory `$DIR/absent` to exist
        `true` didn't start: Not a directory (os error 20): expected its working directory `$DIR/script` to be a directory
        `sh` didn't start: Argument list too long (os error 7): fix what the error says
        `pumpkin-absent` didn't start: No such file or directory (os error 2): install `pumpkin-absent` on `PATH`"#]]
    .assert_eq(&shown);
}

// Root enters a directory whatever its mode, which leaves nothing to show, as git's tests allow:
// https://github.com/git/git/blob/fb255012acbcbe81189cb8014da0280b09c66ecc/t/test-lib.sh#L1876-L1905
#[test]
fn unenterable() {
    let dir = scratch();
    let unsearchable = dir.path().join("unsearchable");
    fs::create_dir(&unsearchable).unwrap();
    fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600)).unwrap();
    if fs::metadata(unsearchable.join(".")).is_ok() {
        return;
    }
    let mut command = stdx::process::command("true", Environment::Only(&["PATH"]));
    command.current_dir(&unsearchable);
    let ran = stdx::process::run(&mut command, Run::new(LONG_BOUND, Echo::Silent));
    let shown = (ran.unwrap_err().to_string()).replace(dir.path().to_str().unwrap(), "$DIR");
    expect![[r#"`true` didn't start: Permission denied (os error 13): expected its working directory `$DIR/unsearchable` to be one that it may enter"#]]
    .assert_eq(&shown);
}

#[test]
fn shown() {
    let mut command = stdx::process::command("git", Environment::Only(&[]));
    let words: [&OsStr; 9] = [
        "-C".as_ref(),
        "a/b-c.d".as_ref(),
        "".as_ref(),
        "two words".as_ref(),
        "it's".as_ref(),
        "$HOME".as_ref(),
        "key=value,x@y:z%+".as_ref(),
        "ü".as_ref(),
        OsStr::from_bytes(b"\xff"),
    ];
    command.args(words).env("SECRET", "kept");
    let programs = ["a=b", "if", "done", "time"].map(|program| {
        let mut command = stdx::process::command(program, Environment::Only(&[]));
        stdx::process::shown(command.args(["if", "x=y"]))
    });
    let shown = format!(
        "{}\n{}",
        stdx::process::shown(&command),
        programs.join("\n")
    );
    expect![[r#"
        git -C a/b-c.d '' 'two words' 'it'"'"'s' '$HOME' key=value,x@y:z%+ 'ü' '�'
        'a=b' if x=y
        'if' if x=y
        'done' if x=y
        'time' if x=y"#]]
    .assert_eq(&shown);
}

#[test]
fn printed() {
    let output = |stdout: &[u8]| Output {
        status: ExitStatus::from_raw(0),
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    };
    let shown = [
        stdx::process::printed(output(b"two\nlines\n\n")),
        stdx::process::printed(output(b"crlf\r\n")),
        stdx::process::printed(output(b"none")),
        stdx::process::printed(output(b"not \xff")),
    ];
    let shown = format!("{shown:?}");
    expect![[r#"[Ok("two\nlines\n"), Ok("crlf"), Ok("none"), Err("the standard output isn't UTF-8: invalid utf-8 sequence of 1 bytes from index 4: expected text")]"#]].assert_eq(&shown);
}

#[test]
fn first_exited() {
    let spawn = |script: &str| {
        let mut command = stdx::process::command("sh", Environment::Inherited);
        command.args(["-c", script]);
        let (stdout, stderr) = (Stdio::inherit(), Stdio::inherit());
        stdx::process::spawn(&mut command, Stdio::piped(), stdout, stderr).unwrap()
    };
    // `cat` exits only once its input closes.
    let (mut waiting, mut exiting) = (spawn("cat >/dev/null; exit 4"), spawn("exit 3"));
    let mut shown = Vec::new();
    let (index, status) = stdx::process::wait_any(&mut [&mut waiting, &mut exiting]);
    shown.push(format!("child {index}: {}", status.unwrap()));
    drop(waiting.stdin.take());
    let (index, status) = stdx::process::wait_any(&mut [&mut waiting]);
    shown.push(format!("child {index}: {}", status.unwrap()));
    expect![[r#"
        child 1: exit status: 3
        child 0: exit status: 4"#]]
    .assert_eq(&shown.join("\n"));
}

#[test]
fn tcp_options() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    stdx::net::set_options(&stream).unwrap();
    let read = [
        format!("nodelay {}", sockopt::tcp_nodelay(&stream).unwrap()),
        format!("keepalive {}", sockopt::socket_keepalive(&stream).unwrap()),
        format!("idle {:?}", sockopt::tcp_keepidle(&stream).unwrap()),
        format!("interval {:?}", sockopt::tcp_keepintvl(&stream).unwrap()),
        format!("probes {}", sockopt::tcp_keepcnt(&stream).unwrap()),
    ];
    expect!["nodelay true, keepalive true, idle 15s, interval 15s, probes 9"]
        .assert_eq(&read.join(", "));
}

#[test]
fn until_bounds_io_without_mutating_socket() {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;

    struct FatalTimedOut(UnixStream);
    impl AsFd for FatalTimedOut {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl stdx::net::Socket for FatalTimedOut {
        fn try_read(&self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "fatal"))
        }
        fn try_write(&self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "fatal"))
        }
    }

    let (a, b) = UnixStream::pair().unwrap();
    let mut bounded_a = stdx::net::Until::new(&a, Deadline::after(Duration::from_secs(5)));
    let mut bounded_b = stdx::net::Until::new(&b, Deadline::after(Duration::from_secs(5)));
    bounded_a.write_all(b"hi").unwrap();
    let mut buf = [0; 2];
    bounded_b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");

    // Pre-existing non-blocking mode is preserved while Until still waits until its deadline.
    b.set_nonblocking(true).unwrap();
    let mut waiting = stdx::net::Until::new(&b, Deadline::after(Duration::from_millis(20)));
    let error = waiting.read(&mut [0; 1]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "timed out");
    assert_eq!(
        (&b).read(&mut [0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    // Until::write times out on a full send buffer while preserving O_NONBLOCK and socket timeouts.
    let mut stalled_write = stdx::net::Until::new(&b, Deadline::after(Duration::from_millis(20)));
    let chunk = [0u8; 16 << 10];
    let error = loop {
        if let Err(error) = stalled_write.write(&chunk) {
            break error;
        }
    };
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(
        (&b).write(&[0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(b.read_timeout().unwrap().is_none());
    assert!(b.write_timeout().unwrap().is_none());

    // An expired deadline fails even when bytes are already buffered.
    bounded_a.write_all(b"x").unwrap();
    let mut expired = stdx::net::Until::new(&b, Deadline::after(Duration::ZERO));
    assert_eq!(
        expired.read(&mut [0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );

    // Fatal socket `TimedOut` (e.g. TCP ETIMEDOUT) propagates immediately instead of retrying.
    let fatal = FatalTimedOut(a);
    let mut bounded = stdx::net::Until::new(&fatal, Deadline::after(Duration::from_secs(60)));
    assert_eq!(bounded.read(&mut [0; 1]).unwrap_err().to_string(), "fatal");
    assert_eq!(bounded.write(b"x").unwrap_err().to_string(), "fatal");
}

#[cfg(target_os = "linux")]
mod reactor {
    use std::io;
    use std::os::fd::AsFd as _;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use stdx::net::Socket as _;
    use stdx::reactor::{Interest, Poll};

    #[test]
    fn a_blocked_writer_can_still_receive() -> io::Result<()> {
        let (writer, peer) = UnixStream::pair()?;
        let (reader, sender) = UnixStream::pair()?;
        let mut sent = 0;
        loop {
            match writer.try_write(&[0; 4096]) {
                Ok(0) => panic!("no progress filling the send buffer"),
                Ok(n) => sent += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        let mut poll = Poll::epoll()?;
        poll.add(1, &writer, Interest::Write)?;
        poll.add(2, &reader, Interest::Read)?;
        assert_eq!(peer.try_write(b"a")?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        assert_eq!(sender.try_write(b"b")?, 1);
        assert_eq!(poll.wait(Duration::MAX)?, [2]);
        assert_eq!(poll.wait(Duration::ZERO)?, [2]);
        assert_eq!(reader.try_read(&mut [0])?, 1);

        poll.interest(1, Interest::Both)?;
        assert_eq!(poll.wait(Duration::ZERO)?, [1]);
        assert_eq!(writer.try_read(&mut [0])?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        while sent > 0 {
            let read = peer.try_read(&mut [0; 4096])?;
            assert!(read > 0);
            sent -= read;
        }
        assert_eq!(poll.wait(Duration::ZERO)?, [1]);
        assert_eq!(writer.try_write(b"c")?, 1);
        Ok(())
    }

    #[test]
    fn a_reused_descriptor_reports_only_its_new_token() -> io::Result<()> {
        let (old, sender) = UnixStream::pair()?;
        let slot = old.as_fd().try_clone_to_owned()?;
        let mut poll = Poll::epoll()?;
        poll.add(0, slot, Interest::Read)?;
        assert_eq!(sender.try_write(b"x")?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, [0]);
        let mut slot = poll.remove(0)?.unwrap();

        let (new, peer) = UnixStream::pair()?;
        rustix::io::dup2(&new, &mut slot)?;
        poll.add(u64::MAX, slot, Interest::Read)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        drop(peer);
        assert_eq!(poll.wait(Duration::ZERO)?, [u64::MAX]);
        assert_eq!(new.try_read(&mut [0])?, 0);
        assert_eq!(old.try_read(&mut [0])?, 1);
        Ok(())
    }
}

#[test]
fn try_lock_contends_and_releases_on_interrupt() {
    let dir = scratch();
    let slot = dir.path().join("lock");
    let first = File::create(&slot).unwrap();
    assert!(stdx::slots::try_lock(&first, &slot, &|| false).unwrap());

    let second = File::open(&slot).unwrap();
    assert!(!stdx::slots::try_lock(&second, &slot, &|| false).unwrap());
    assert!(matches!(
        stdx::slots::try_lock(&second, &slot, &|| true),
        Err(stdx::WaitError::Interrupted)
    ));

    drop(first);
    assert!(matches!(
        stdx::slots::try_lock(&second, &slot, &|| true),
        Err(stdx::WaitError::Interrupted)
    ));
    // Interruption unlocked the newly acquired descriptor so another caller can lock it.
    let third = File::open(&slot).unwrap();
    assert!(stdx::slots::try_lock(&third, &slot, &|| false).unwrap());
}

#[test]
fn escapes_text_for_a_terminal() {
    // A file's name that sets the window's title, moves to the line's start, reverses what
    // follows, and starts a style with the 8-bit CSI.
    let quoted = "a\u{1b}]0;title\u{7}\r\u{202e}b\nc\td\u{9b}1m\u{7f}";
    // Text that code styled, beside a screen cleared and a style that its end cuts.
    let styled = "\u{1b}[1;31merror:\u{1b}[0m \u{1b}[2J\u{1b}[31";
    let message = Text::escaped("failed:\n  as indented\npumpkin: forged\n\nlast\n");
    let shown = [
        Text::escaped(quoted),
        Text::escaped("a line that ends with CRLF\r\nand one that returns\r"),
        Text::line(quoted),
        Text::styled(styled),
        Text::said("pumpkin", &message),
    ];
    let shown: Vec<String> = (shown.iter())
        .map(|text| format!("{:?}", text.as_str()))
        .collect();
    expect![[r#"
        "a\\u{1b}]0;title\\u{7}\\r\\u{202e}b\nc\td\\u{9b}1m\\u{7f}"
        "a line that ends with CRLF\r\nand one that returns\\r"
        "a\\u{1b}]0;title\\u{7}\\r\\u{202e}b\\nc\td\\u{9b}1m\\u{7f}"
        "\u{1b}[1;31merror:\u{1b}[0m \\u{1b}[2J\\u{1b}[31"
        "pumpkin: failed:\n    as indented\n  pumpkin: forged\n\n  last\n""#]]
    .assert_eq(&shown.join("\n"));
}

#[test]
fn relays_whole_characters() {
    let mut relayed = Vec::new();
    let mut relay = Relay::new(&mut relayed);
    // A character that two writes split, a style, a byte that starts no character, a CRLF that
    // two writes split, then a line that ends only with the relay's end.
    relay.write_all(b"\xe2\x9c").unwrap();
    relay.write_all(b"\x94 \x1b[31mred\xff\r").unwrap();
    relay.write_all(b"\n\x1b]0;title\x07half").unwrap();
    relay.end_line().unwrap();
    relay.end_line().unwrap();
    // A character that the relay's end cuts.
    relay.write_all(b"cut\xe2\x9c").unwrap();
    relay.end_line().unwrap();
    expect![[r#""✔ \\u{1b}[31mred�\r\n\\u{1b}]0;title\\u{7}half\ncut�\n""#]]
        .assert_eq(&format!("{:?}", String::from_utf8(relayed).unwrap()));
}

#[test]
fn terminate_group_kills_child_and_grandchild() {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
    command
        .current_dir(dir.path())
        .args(["-c", "sleep 30 & echo $! > grandchild.pid; wait"]);
    let mut child =
        stdx::process::spawn_group(&mut command, Stdio::null(), Stdio::null(), Stdio::null())
            .unwrap();
    let grandchild = wait_for_pid(&dir.path().join("grandchild.pid"));

    let status = stdx::process::terminate_group(&mut child, Duration::from_secs(2)).unwrap();
    assert!(!status.success());
    assert_process_gone(grandchild);
}

#[test]
fn terminate_group_sigkills_stubborn_group_after_grace() {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
    command.current_dir(dir.path()).args([
        "-c",
        "trap '' TERM; sleep 30 & echo $! > grandchild.pid; wait",
    ]);
    let mut child =
        stdx::process::spawn_group(&mut command, Stdio::null(), Stdio::null(), Stdio::null())
            .unwrap();
    let grandchild = wait_for_pid(&dir.path().join("grandchild.pid"));

    let status = stdx::process::terminate_group(&mut child, Duration::from_millis(50)).unwrap();
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert_process_gone(grandchild);
}

#[test]
fn terminate_group_errors_without_killing_already_reaped_child() {
    let mut command = stdx::process::command("true", Environment::Only(&["PATH"]));
    let mut child =
        stdx::process::spawn_group(&mut command, Stdio::null(), Stdio::null(), Stdio::null())
            .unwrap();
    assert!(child.wait().unwrap().success());
    let error = stdx::process::terminate_group(&mut child, Duration::from_millis(50)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
}

#[test]
fn terminate_groups_shares_grace_deadline_across_stubborn_groups() {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let count = 4;
    let mut children = Vec::with_capacity(count);
    let mut grandchildren = Vec::with_capacity(count);
    for i in 0..count {
        let pid_file = dir.path().join(format!("grandchild-{i}.pid"));
        let mut command = stdx::process::command("sh", Environment::Only(&["PATH"]));
        command.current_dir(dir.path()).args([
            "-c",
            &format!(
                "trap '' TERM; sleep 30 & echo $! > {}; wait",
                pid_file.display()
            ),
        ]);
        let child =
            stdx::process::spawn_group(&mut command, Stdio::null(), Stdio::null(), Stdio::null())
                .unwrap();
        grandchildren.push(wait_for_pid(&pid_file));
        children.push(child);
    }

    let grace = Duration::from_millis(200);
    let started = std::time::Instant::now();
    let mut refs: Vec<&mut std::process::Child> = children.iter_mut().collect();
    let statuses = stdx::process::terminate_groups(&mut refs, grace);
    let elapsed = started.elapsed();

    assert_eq!(statuses.len(), count);
    for status in statuses {
        assert_eq!(status.unwrap().signal(), Some(Signal::KILL.as_raw()));
    }
    for grandchild in grandchildren {
        assert_process_gone(grandchild);
    }
    // Sequential cancellation would take >= 4 * 200ms = 800ms; shared grace finishes near 200ms.
    assert!(
        elapsed < grace * 3,
        "expected shared grace deadline (~{grace:?}), took {elapsed:?}"
    );
}

fn wait_for_pid(path: &Path) -> Pid {
    let deadline = Deadline::after(Duration::from_secs(5));
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(raw) = text.trim().parse::<i32>()
        {
            return Pid::from_raw(raw).unwrap();
        }
        assert!(deadline.remaining().is_some(), "timed out waiting for pid");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn assert_process_gone(pid: Pid) {
    let deadline = Deadline::after(Duration::from_secs(2));
    loop {
        let status = rustix::process::waitpid(Some(pid), WaitOptions::NOHANG);
        if matches!(status, Ok(Some(_)) | Err(rustix::io::Errno::CHILD)) {
            break;
        }
        assert!(status.is_ok(), "unexpected waitpid error: {status:?}");
        assert!(
            deadline.remaining().is_some(),
            "grandchild {pid:?} survived terminate_group"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
}
