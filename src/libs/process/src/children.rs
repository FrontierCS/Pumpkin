use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;
use std::{io, thread};

use rustix::io::Errno;
use rustix::process::{Pid, Signal};
use stdx::Deadline;

use super::command::name;
use super::{FIRST_PAUSE, MAX_PAUSE, failure, waitid_exited_nowait};

/// Start a child without a deadline. The caller is responsible for waiting for it.
pub fn spawn(
    command: &mut Command,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> Result<Child, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the start that `.clippy.toml` names, which makes its caller state each stream"
    )]
    let spawned = command.stdin(stdin).stdout(stdout).stderr(stderr).spawn();
    spawned.map_err(|error| failure::unstarted(command, name(command), error).to_string())
}

/// Starts `command` as the leader of a new process group (`process_group(0)`).
pub fn spawn_group(
    command: &mut Command,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> Result<Child, String> {
    command.process_group(0);
    spawn(command, stdin, stdout, stderr)
}

/// Checks each of `children` once without blocking, returning the index and status of the first
/// that has exited (reaped) or failed to be waited for.
pub fn try_wait_any(children: &mut [&mut Child]) -> Option<(usize, io::Result<ExitStatus>)> {
    for (index, child) in children.iter_mut().enumerate() {
        match child.try_wait() {
            Ok(Some(status)) => return Some((index, Ok(status))),
            Ok(None) => {}
            Err(error) => return Some((index, Err(error))),
        }
    }
    None
}

/// Ends the process group that each of `children` leads, and reaps each child, none of which the
/// caller has reaped yet.
///
/// Sends each group SIGTERM, waits until every child has exited or `grace` has passed, then kills
/// what is left of each group.
pub fn terminate_groups(children: &mut [&mut Child], grace: Duration) {
    // Once something else reaps a child, its ID may name another group, so look before each signal.
    let mut unreaped: Vec<_> = (children.iter_mut())
        .filter(|child| waitid_exited_nowait(Pid::from_child(child)).is_ok())
        .collect();
    for child in &unreaped {
        let _ = signal_group(Pid::from_child(child), Signal::TERM);
    }
    let by = Deadline::after(grace);
    let mut pause = FIRST_PAUSE;
    while (unreaped.iter())
        .any(|child| matches!(waitid_exited_nowait(Pid::from_child(child)), Ok(false)))
        && let Some(left) = by.remaining()
    {
        thread::sleep(pause.min(left));
        pause = (pause * 2).min(MAX_PAUSE);
    }
    for child in &mut unreaped {
        let pid = Pid::from_child(child);
        // Waiting for a child that can't be killed could take forever.
        if waitid_exited_nowait(pid).is_ok() && signal_group(pid, Signal::KILL).is_ok() {
            let _ = child.wait();
        }
    }
}

/// Kills every process left in the process group `group`, by SIGKILL; finding none left is no
/// failure.
///
/// # Panics
///
/// Panics if `group` is 1 or less, which names no single process group.
pub fn kill_group(group: i32) -> io::Result<()> {
    // For 1, `killpg` would kill every process this one may signal, and for 0 its own group.
    let Some(pid) = Pid::from_raw(group).filter(|_| group > 1) else {
        unreachable!(
            "process group {group} is no single group: expected an ID above 1, as a caller passes \
             the group that a child of its own leads, by the child's ID, and the kernel never \
             gives a child ID 0 or 1"
        )
    };
    signal_group(pid, Signal::KILL)
}

fn signal_group(pid: Pid, signal: Signal) -> io::Result<()> {
    match rustix::process::kill_process_group(pid, signal) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
