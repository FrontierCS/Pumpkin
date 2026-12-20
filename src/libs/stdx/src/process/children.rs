use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;
use std::{io, thread};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

use super::command::name;
use super::{FIRST_PAUSE, MAX_PAUSE, failure};
use crate::Deadline;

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

/// Kills every process in the group that `child`, unreaped, leads, and reaps `child`, giving how
/// it exited.
pub fn kill(child: &mut Child) -> io::Result<ExitStatus> {
    // `Child::id` casts the child's pid_t to the u32 it returns, which `cast_signed` undoes.
    signal_group(group_pid(child.id().cast_signed()), Signal::KILL)?;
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
        Running(Pid),
        Exited(Pid),
        Failed(io::Error),
    }

    if children.is_empty() {
        return Vec::new();
    }

    let mut states: Vec<State> = children
        .iter()
        .map(|child| {
            let pid = group_pid(child.id().cast_signed());
            // Check `waitid` before signalling so an already-reaped child (ECHILD) never signals
            // a potentially recycled PGID.
            match waitid_exited_nowait(pid) {
                Ok(true) => State::Exited(pid),
                Ok(false) => match signal_group(pid, Signal::TERM) {
                    Ok(()) => State::Running(pid),
                    Err(error) => State::Failed(error),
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
            let State::Running(pid) = *state else {
                continue;
            };
            match waitid_exited_nowait(pid) {
                Ok(true) => *state = State::Exited(pid),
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
            // `child` is still unreaped, so `pid` cannot have been recycled; SIGKILL clears
            // both a leader that ignored SIGTERM and any descendants left after a leader exited.
            State::Running(pid) | State::Exited(pid) => {
                signal_group(pid, Signal::KILL)?;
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
    signal_group(group_pid(group), Signal::KILL)
}

fn signal_group(pid: Pid, signal: Signal) -> io::Result<()> {
    match rustix::process::kill_process_group(pid, signal) {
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
