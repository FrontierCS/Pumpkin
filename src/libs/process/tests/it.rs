#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use expect_test::{Expect, expect};
use process::{Bound, Environment, Failure, Run};
use rustix::process::{Pid, Signal, WaitOptions};
use stdx::Deadline;

/// How long a stand-in that hangs first runs before its bound, which [`check`] doubles until the
/// stand-in has started its process by then.
// The floor: the doubling finds the bound by which `sh` starts on this machine.
const LIMIT: Duration = Duration::from_millis(1);

// Where the bound isn't what a test is about: one that no test comes near.
const LONG_BOUND: Bound = Bound::Within(Duration::from_mins(1));

#[derive(Clone, Copy)]
enum Caller<'a> {
    /// Within this long of the stand-in's start, or twice that, and so on, until the stand-in has
    /// started its process by then.
    Waits(Duration),
    /// By a deadline this long from now, or twice that, and so on, until the stand-in had started
    /// by then.
    Until(Duration),
    /// By a deadline that has passed, in a directory that doesn't exist, where the stand-in can't
    /// start.
    Late,
    Runs(Run<'a>),
}

#[expect(
    clippy::disallowed_methods,
    reason = "`test_support::TestDir` depends on process, so these tests use \
              `tempfile`"
)]
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Runs `script` with `sh`, from `caller`, in a directory of its own, and checks how it ended, and
/// how each process whose ID it wrote, a line each, to `pids` there ended, against `expect`. A
/// script writes an ID once it has started that process, so a test that waits for the ID never
/// rests on how slowly this machine starts `sh`. A script whose run kills its group, and that keeps
/// running after it starts a process, runs its last command with `exec`: a shell killed while it
/// waits for a child can reap that process before this one does. A process still running once the
/// run has ended is ended by SIGTERM.
fn check(script: &str, caller: Caller<'_>, expect: &Expect) {
    // Adopted, a process the script left can be waited for.
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let pids = || fs::read_to_string(dir.path().join("pids")).unwrap_or_default();
    let ended = match caller {
        Caller::Waits(mut limit) => loop {
            let how = Run::new(Bound::Within(limit));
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
            let how = Run::new(Bound::By(Deadline::after(limit)));
            match run(script, dir.path(), how) {
                Err(Failure::Unended { started: false, .. }) => limit = limit.saturating_mul(2),
                ran => break ended(&ran),
            }
        },
        Caller::Late => {
            let how = Run::new(Bound::By(Deadline::after(Duration::ZERO)));
            ended(&run(script, &dir.path().join("absent"), how))
        }
        Caller::Runs(how) => ended(&run(script, dir.path(), how)),
    };
    let started: Vec<String> = (pids().lines())
        .map(|pid| reaped(pid.parse().unwrap()))
        .collect();
    expect.assert_eq(&format!("{ended}\nthe processes it started: {started:?}"));
}

fn run(script: &str, dir: &Path, how: Run<'_>) -> Result<Output, Failure> {
    let mut command = process::command("sh", Environment::Only(&["PATH"]));
    command.args(["-c", script]).current_dir(dir);
    process::run(&mut command, how)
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
        Caller::Runs(Run::new(LONG_BOUND)),
        &expect![[r#"
            exited with exit status: 0, with 200000 bytes of standard output and 300000 of standard error
            the processes it started: []"#]],
    );
}

#[test]
fn leaves() {
    check(
        "sleep 60 & echo $! >>pids",
        Caller::Waits(LIMIT),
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
        Caller::Runs(Run::new(LONG_BOUND)),
        &expect![[r#"
            exited with exit status: 0, with 0 bytes of standard output and 0 of standard error
            the processes it started: ["signal: 9 (SIGKILL)"]"#]],
    );
}

#[test]
fn unended() {
    let how = Run::new(Bound::Within(Duration::from_millis(1)));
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
    let how = Run::new(Bound::Within(Duration::from_millis(500))).input(&input);
    check(
        "exec 3<&0; sleep 60 <&3 >/dev/null 2>&1 3<&- & exit 0",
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
    let how = Run::new(Bound::Within(Duration::ZERO));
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
        Caller::Runs(Run::new(LONG_BOUND)),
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
        Caller::Runs(Run::new(LONG_BOUND)),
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
    let how = Run::new(LONG_BOUND).input(&input);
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
    let how = Run::new(LONG_BOUND).input(&input);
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
    let how = Run::new(LONG_BOUND).named("the script");
    check(
        "echo some words; printf '  it broke.\\n\\n' >&2; exit 3",
        Caller::Runs(how),
        &expect![[r#"
            `the script` failed with exit status: 3: it broke: fix what it reports
            exited with exit status: 3, with 11 bytes of standard output and 13 of standard error
            the processes it started: []"#]],
    );
}

/// Reports the shell's process group on stdout and copies its input to stderr.
fn group(how: Run<'_>) -> (String, Vec<u8>) {
    let mut command = process::command("sh", Environment::Only(&["PATH"]));
    // The fifth field of `stat` is the process's group.
    command.args(["-c", "echo $$ $(cut -d ' ' -f 5 /proc/$$/stat); cat >&2"]);
    let output = process::run(&mut command, how).unwrap();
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
    let how = Run::new(LONG_BOUND);
    expect!["the group that it leads"].assert_eq(&group(how).0);
}

// Its last 4096 bytes start within a character of two bytes, and it ends with a period.
#[test]
fn reported() {
    let mut input = "ü".repeat(2049).into_bytes();
    input.extend(b"x.\n");
    let mut command = process::command("sh", Environment::Only(&["PATH"]));
    command.args(["-c", "cat >&2; exit 1"]);
    let how = Run::new(LONG_BOUND).input(&input);
    let failure = process::run(&mut command, how).unwrap_err();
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
        let failure = process::run(command, Run::new(LONG_BOUND));
        failure.unwrap_err().to_string()
    };
    let in_dir = |dir: &Path| {
        let mut command = process::command("true", only);
        command.current_dir(dir);
        command
    };
    let mut absent = process::command("pumpkin-absent", only);
    absent.args(["nextest", "run", "--workspace"]);
    let mut at = process::command(dir.path().join("absent"), only);
    let script = dir.path().join("script");
    fs::write(&script, "#!/absent/interpreter\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut interpreted = process::command(&script, only);
    let mut long = process::command("sh", only);
    // Past the 128 KiB that Linux takes of one argument.
    long.args(["-c".to_owned(), "x".repeat(200_000)]);
    let mut spawned = process::command("pumpkin-absent", only);
    let spawned = process::spawn(&mut spawned, Stdio::null(), Stdio::null(), Stdio::null());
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

#[test]
fn printed() {
    let output = |stdout: &[u8]| Output {
        status: ExitStatus::from_raw(0),
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    };
    let shown = [
        process::printed(output(b"two\nlines\n\n")),
        process::printed(output(b"crlf\r\n")),
        process::printed(output(b"none")),
        process::printed(output(b"not \xff")),
    ];
    let shown = format!("{shown:?}");
    expect![[r#"[Ok("two\nlines\n"), Ok("crlf"), Ok("none"), Err("the standard output isn't UTF-8: invalid utf-8 sequence of 1 bytes from index 4: expected text")]"#]].assert_eq(&shown);
}

#[test]
fn first_exited() {
    let spawn = |script: &str| {
        let mut command = process::command("sh", Environment::Inherited("a test's child"));
        command.args(["-c", script]);
        let (stdout, stderr) = (Stdio::inherit(), Stdio::inherit());
        process::spawn(&mut command, Stdio::piped(), stdout, stderr).unwrap()
    };
    // `cat` exits only once its input closes.
    let (mut waiting, mut exiting) = (spawn("cat >/dev/null; exit 4"), spawn("exit 3"));
    let mut shown = Vec::new();
    let first = |children: &mut [&mut Child]| loop {
        if let Some(ended) = process::try_wait_any(children) {
            return ended;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let (index, status) = first(&mut [&mut waiting, &mut exiting]);
    shown.push(format!("child {index}: {}", status.unwrap()));
    drop(waiting.stdin.take());
    let (index, status) = first(&mut [&mut waiting]);
    shown.push(format!("child {index}: {}", status.unwrap()));
    expect![[r#"
        child 1: exit status: 3
        child 0: exit status: 4"#]]
    .assert_eq(&shown.join("\n"));
}

/// Starts `sh` on `script` as the leader of a process group. The script starts another process in
/// the group, and prints its ID, which this returns.
fn led_group(script: &str) -> (Child, Pid) {
    // This process adopts, and so can reap, what outlives the leader.
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let mut command = process::command("sh", Environment::Only(&["PATH"]));
    command.args(["-c", script]);
    let mut leader =
        process::spawn_group(&mut command, Stdio::null(), Stdio::piped(), Stdio::null()).unwrap();
    let mut started = String::new();
    BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut started)
        .unwrap();
    let started = Pid::from_raw(started.trim().parse().unwrap()).unwrap();
    (leader, started)
}

#[test]
fn a_group_that_heeds_sigterm_ends_before_the_grace_passes() {
    let (mut leader, started) = led_group("sleep 30 >/dev/null & echo $!; wait");
    process::terminate_groups(&mut [&mut leader], Duration::from_mins(1));
    assert!(!leader.try_wait().unwrap().unwrap().success());
    assert_process_gone(started);
}

#[test]
fn groups_that_ignore_sigterm_are_killed_once_they_shared_the_grace() {
    let mut groups: Vec<_> = (0..4)
        .map(|_| led_group("trap '' TERM; sleep 30 >/dev/null & echo $!; wait"))
        .collect();
    let grace = Duration::from_millis(200);
    let began = Instant::now();
    let mut leaders: Vec<_> = groups.iter_mut().map(|(leader, _)| leader).collect();
    process::terminate_groups(&mut leaders, grace);
    let took = began.elapsed();
    assert!(took >= grace && took < grace * 3, "took {took:?}");
    for (mut leader, started) in groups {
        let status = leader.try_wait().unwrap().unwrap();
        assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
        assert_process_gone(started);
    }
}

#[test]
fn a_group_whose_leader_was_reaped_is_left_alone() {
    let (mut leader, started) = led_group("sleep 0.5 >/dev/null & echo $!");
    assert!(leader.wait().unwrap().success());
    process::terminate_groups(&mut [&mut leader], Duration::ZERO);
    let ended = rustix::process::waitpid(Some(started), WaitOptions::empty()).unwrap();
    assert_eq!(ended.unwrap().1.exit_status(), Some(0));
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
            "process {pid:?} is still running"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
}
