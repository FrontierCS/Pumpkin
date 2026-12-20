//! Children that run on their own, which their caller follows to their end: their start, a wait
//! for the first of them to exit, and a kill of the process group one leads.

// A child that is to outlive a bounded run starts apart from one, as TigerBeetle's `spawn` does,
// beside its `exec`:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L587-L612

use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;
use std::{io, thread};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

use super::command::name;
use super::{FIRST_PAUSE, Failure, MAX_PAUSE};
use crate::Deadline;

/// Starts `command` with `stdin`, `stdout` and `stderr` as its standard input, output and error.
///
/// It runs until its caller has it end: no bound ends it. An error says why it didn't start, as a
/// [`Failure::Unstarted`] does.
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
    spawned.map_err(|error| Failure::unstarted(command, name(command), error).to_string())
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

/// Waits until one of `children` has exited, and gives its index in `children` and how it
/// exited, having reaped it; or the index of one that can't be waited for, and why.
///
/// # Panics
///
/// Panics if `children` is empty, as none of them would ever exit.
pub fn wait_any(children: &mut [&mut Child]) -> (usize, io::Result<ExitStatus>) {
    assert!(!children.is_empty(), "a wait for one of no children");
    let mut pause = FIRST_PAUSE;
    loop {
        if let Some(ended) = try_wait_any(children) {
            return ended;
        }
        thread::sleep(pause);
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Kills every process in the group that `child`, unreaped, leads, and reaps `child`, giving how
/// it exited.
pub(super) fn kill(child: &mut Child) -> io::Result<ExitStatus> {
    // `Child::id` casts the child's pid_t to the u32 it returns, which `cast_signed` undoes.
    kill_group(child.id().cast_signed())?;
    child.wait()
}

/// Terminates the process group led by `child`, which must not have been reaped yet.
///
/// Sends SIGTERM to the group, waits up to `grace` for `child` to exit without reaping it, then
/// sends SIGKILL to the group so no lingering descendants survive, and reaps `child`.
pub fn terminate_group(child: &mut Child, grace: Duration) -> io::Result<ExitStatus> {
    let mut results = terminate_groups(&mut [child], grace);
    let Some(status) = results.pop() else {
        unreachable!("`terminate_groups` returns one result for the one child given to it");
    };
    status
}

/// Terminates each process group led by an unreaped child in `children`, sharing one `grace`
/// deadline across all of them.
///
/// Sends SIGTERM to every live group upfront, waits until all leaders exit or `grace` expires,
/// then sends SIGKILL to every group that is still our unreaped child and reaps each child.
pub fn terminate_groups(
    children: &mut [&mut Child],
    grace: Duration,
) -> Vec<io::Result<ExitStatus>> {
    enum State {
        Running { group: i32, pid: Pid },
        Exited { group: i32 },
        Failed(io::Error),
    }

    if children.is_empty() {
        return Vec::new();
    }

    let mut states: Vec<State> = children
        .iter()
        .map(|child| {
            let group = child.id().cast_signed();
            let pid = group_pid(group);
            // Check `waitid` before signalling so an already-reaped child (ECHILD) never signals
            // a potentially recycled PGID.
            match waitid_exited_nowait(pid) {
                Ok(true) => State::Exited { group },
                Ok(false) => match rustix::process::kill_process_group(pid, Signal::TERM) {
                    Ok(()) | Err(Errno::SRCH) => State::Running { group, pid },
                    Err(error) => State::Failed(error.into()),
                },
                Err(error) => State::Failed(error),
            }
        })
        .collect();

    let deadline = Deadline::after(grace);
    let mut pause = FIRST_PAUSE;
    loop {
        let mut any_running = false;
        for state in &mut states {
            let State::Running { group, pid } = *state else {
                continue;
            };
            match waitid_exited_nowait(pid) {
                Ok(true) => *state = State::Exited { group },
                Ok(false) => any_running = true,
                Err(error) => *state = State::Failed(error),
            }
        }
        if !any_running {
            break;
        }
        let Some(remaining) = deadline.remaining() else {
            break;
        };
        thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(MAX_PAUSE);
    }

    children
        .iter_mut()
        .zip(states)
        .map(|(child, state)| match state {
            // `child` is still unreaped, so `group` cannot have been recycled; SIGKILL clears
            // both a leader that ignored SIGTERM and any descendants left after a leader exited.
            State::Running { group, .. } | State::Exited { group } => {
                kill_group(group)?;
                child.wait()
            }
            State::Failed(error) => Err(error),
        })
        .collect()
}

fn waitid_exited_nowait(pid: Pid) -> io::Result<bool> {
    loop {
        match rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => return Ok(false),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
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
    let pid = group_pid(group);
    // SIGKILL, with no SIGTERM first: a caller that kills a group gives up on it whole, so it
    // has nothing to flush.
    match rustix::process::kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn group_pid(group: i32) -> Pid {
    // For 1, `killpg` would kill every process this one may signal, and for 0 its own group.
    let Some(pid) = Pid::from_raw(group).filter(|_| group > 1) else {
        unreachable!(
            "process group {group} is no single group: expected an ID above 1, as a caller passes \
             the group that a child of its own leads, by the child's ID, and the kernel never \
             gives a child ID 0 or 1"
        )
    };
    pid
}
