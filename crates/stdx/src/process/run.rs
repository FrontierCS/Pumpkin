//! Commands run to their ends within the bounds that their callers state, each killed at its
//! bound, or once a captured stream passes what a run holds: with what it started, where it has a
//! process group of its own.
//!
//! [`run`] waits for one command. [`Runs`] watches several at once on the calling thread and hands
//! back each as it ends, so that the caller can start what depends on it while the rest run on.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::ops::ControlFlow::{Break, Continue};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Output, Stdio};
use std::rc::Rc;
use std::time::Duration;

use super::children::{exit_descriptor, kill};
use super::command::{name, shown};
use super::watch::{Channel, Group, Pipes, Waited, Watched, wait_one};
use super::{Failure, MAX_PAUSE};
use crate::Deadline;
use crate::reactor::Interest;
use crate::terminal::{self, Text};

// Every run states its bound, as each of TigerBeetle's `exec` and `exec_options` runs within a
// timeout, which `exec_options` lets its caller change:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L401-L415
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L462-L469
/// When [`run`] kills a command that hasn't ended.
#[derive(Clone, Copy, Debug)]
pub enum Bound {
    /// This long after it starts.
    Within(Duration),
    /// At this deadline, however late the command starts: one whose deadline has passed never
    /// starts.
    By(Deadline),
}

/// Whether [`run`] first writes the command to this process's standard error, as `$ ` and what
/// [`shown`](super::shown) shows.
#[derive(Clone, Copy, Debug)]
pub enum Echo {
    Line,
    Silent,
}

/// Where [`run`] sends the command's standard output or error.
///
/// By default, a run with neither stream inherited leads its own process group. When the run
/// ends, it kills all processes still in that group. A terminal interrupt sent to the caller's
/// group does not reach the command.
/// A run with an inherited stream or with [`Run::foreground`] stays in the caller's group. So a
/// terminal interrupt reaches the command, and it is not stopped for using the terminal while that
/// group is in the foreground. At its bound, only the command is killed, so its descendants may
/// outlive it.
#[derive(Clone, Copy, Debug)]
pub enum Stream {
    /// Into the [`Output`] that the run gives, up to 128 MiB, past which the command is killed.
    Captured,
    /// To this process's own.
    Inherited,
    /// To `/dev/null`.
    Discarded,
}

/// How [`run`] runs a command.
#[must_use]
#[derive(Clone, Copy, Debug)]
pub struct Run<'a> {
    bound: Bound,
    echo: Echo,
    input: Option<&'a [u8]>,
    stdout: Stream,
    stderr: Stream,
    foreground: bool,
    name: Option<&'a str>,
}

impl<'a> Run<'a> {
    /// A run killed at `bound`, echoed as `echo` says, with no standard input, and both its
    /// standard output and error captured.
    pub fn new(bound: Bound, echo: Echo) -> Self {
        Self {
            bound,
            echo,
            input: None,
            stdout: Stream::Captured,
            stderr: Stream::Captured,
            foreground: false,
            name: None,
        }
    }

    /// With `input` on the command's standard input, which then closes, though the command may
    /// read none of it.
    pub fn input(self, input: &'a [u8]) -> Self {
        Self {
            input: Some(input),
            ..self
        }
    }

    pub fn stdout(self, to: Stream) -> Self {
        Self { stdout: to, ..self }
    }

    pub fn stderr(self, to: Stream) -> Self {
        Self { stderr: to, ..self }
    }

    /// Keeps the command in the caller's process group so terminal interrupts reach it even
    /// when both streams are captured. At its bound, only the command is killed.
    pub fn foreground(self) -> Self {
        Self {
            foreground: true,
            ..self
        }
    }

    /// Named `name` by its [`Failure`], in place of the command's program and the words after it,
    /// up to two, before the first option.
    pub fn named(self, name: &'a str) -> Self {
        Self {
            name: Some(name),
            ..self
        }
    }
}

/// Runs `command` as `how` says. Returns its output if it observes exit 0 and closed pipes in time.
///
/// The command is killed at its bound, or once a captured stream passes 128 MiB, with what it
/// started where [`Stream`] says; a stream not captured is empty in the output. A command whose
/// bound leaves it no time neither starts nor echoes, and one outlives this process if it dies.
///
/// # Panics
///
/// Panics if `how`'s bound is never reached, as one past what the clock can hold is.
pub fn run(command: &mut Command, how: Run<'_>) -> Result<Output, Failure> {
    let Some(output) = run_one(command, how, &|| false)? else {
        unreachable!("a run without a cancellation request cannot be cancelled")
    };
    Ok(output)
}

/// Like [`run`], checking `interrupted` before spawning and between polls.
/// Cancellation returns `Ok(None)` once the child has been stopped and reaped.
/// A failure to stop it is still an error.
pub fn run_interruptible(
    command: &mut Command,
    how: Run<'_>,
    interrupted: &dyn Fn() -> bool,
) -> Result<Option<Output>, Failure> {
    if interrupted() {
        return Ok(None);
    }
    run_one(command, how, interrupted)
}

fn run_one(
    command: &mut Command,
    how: Run<'_>,
    interrupted: &dyn Fn() -> bool,
) -> Result<Option<Output>, Failure> {
    let mut running = [start(command, how, how.input.unwrap_or_default())?];
    let (_, waited) = wait_one(&mut running, interrupted);
    let [(report, child)] = running;
    let cancelled = matches!(waited, Ok(Waited::Cancelled));
    match child.finish(waited) {
        Ok(None) if cancelled => Ok(None),
        output => report.result(output).map(Some),
    }
}

/// Concurrent bounded commands, each identified by its caller's tag.
///
/// Call [`next`](Iterator::next) to drain pipes, check deadlines and receive a completion.
/// A command times out unless the set observes its exit and closed pipes by its deadline, even
/// if it exited between calls. Dropping the set kills and reaps its unfinished commands under
/// the rules for [`Stream`].
pub struct Runs<T> {
    active: Vec<(Completion<T>, Watched<Vec<u8>>)>,
    unstarted: VecDeque<(T, Failure)>,
}

impl<T> Default for Runs<T> {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            unstarted: VecDeque::new(),
        }
    }
}

impl<T> Runs<T> {
    /// Starts a command and returns while it runs. [`next`](Iterator::next) reports start failures.
    /// The set owns the input until the child has taken it.
    ///
    /// # Panics
    ///
    /// Panics for the same invalid bound as [`run`].
    pub fn start(&mut self, tag: T, command: &mut Command, how: Run<'_>) {
        match start(command, how, how.input.unwrap_or_default().to_owned()) {
            Ok((report, child)) => self.active.push((Completion { tag, report }, child)),
            Err(error) => self.unstarted.push_back((tag, error)),
        }
    }
}

impl<T> Iterator for Runs<T> {
    type Item = (T, Result<Output, Failure>);

    /// Waits for any command to finish while servicing the pipes and deadlines of all of them.
    fn next(&mut self) -> Option<Self::Item> {
        if let Some((tag, error)) = self.unstarted.pop_front() {
            return Some((tag, Err(error)));
        }
        if self.active.is_empty() {
            return None;
        }
        let (done, waited) = wait_one(&mut self.active, &|| false);
        let (Completion { tag, report }, child) = self.active.swap_remove(done);
        Some((tag, report.result(child.finish(waited))))
    }
}

/// A captured command in its own process group, driven by its caller's event loop.
///
/// Call [`Self::step`] after starting and after each wakeup. Once cancelled, continue
/// stepping until the child has been reaped. Dropping it can kill the group but cannot
/// guarantee a reap without waiting.
#[must_use]
pub struct Running {
    child: Child,
    pipes: Pipes<Vec<u8>, Rc<File>>,
    phase: Phase,
    exit: Exit,
}

enum Phase {
    Active {
        report: Report,
        by: Duration,
    },
    Reaping {
        report: Report,
        result: io::Result<Waited>,
    },
    Failed(Failure),
    Done,
}

enum Exit {
    Descriptor(Rc<OwnedFd>),
    Retry(Duration),
}

pub struct Source {
    pub channel: Channel,
    pub fd: Rc<dyn AsFd>,
    pub interest: Interest,
}

/// A child that can move from a spawning thread to the thread polling its pipes.
/// If the handoff fails, dropping it kills its process group and waits for the child.
#[must_use]
pub struct Started {
    spawned: Option<Spawned>,
    input: Vec<u8>,
    by: Duration,
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(spawned) = &mut self.spawned {
            let _ = Group::Own.reap(&mut spawned.child, false);
        }
    }
}

impl Started {
    /// Starts a silent command. `now` reads the monotonic clock that sets `by`.
    pub fn spawn(
        command: &mut Command,
        input: Option<Vec<u8>>,
        now: impl Fn() -> Duration,
        by: Duration,
    ) -> Result<Self, Failure> {
        let name = name(command);
        let now = now();
        let bound = Bound::Within(by.saturating_sub(now));
        if now >= by {
            return Err(Failure::Unended {
                name,
                bound,
                started: false,
            });
        }
        let mut how = Run::new(bound, Echo::Silent);
        how.input = input.as_deref();
        let spawned = spawn(command, how, name, Group::Own)?;
        Ok(Self {
            spawned: Some(spawned),
            input: input.unwrap_or_default(),
            by,
        })
    }

    /// Call [`Running::step`] before waiting, including if the deadline has passed.
    pub fn watch(mut self) -> Running {
        let Some(Spawned { mut child, report }) = self.spawned.take() else {
            unreachable!("a handoff consumes the child")
        };
        let exit = match exit_descriptor(&child) {
            Ok(fd) => Exit::Descriptor(Rc::new(fd)),
            Err(_) => Exit::Retry(Duration::ZERO),
        };
        let pipes = Pipes::new(&mut child, std::mem::take(&mut self.input));
        let mut running = Running {
            child,
            pipes,
            phase: Phase::Active {
                report,
                by: self.by,
            },
            exit,
        };
        if let Err(error) = running.pipes.nonblocking() {
            running.stop(Err(error));
        }
        running
    }
}

impl Running {
    /// Register the live channels and retire missing ones before waiting. A
    /// registration retaining the input pipe prevents the child seeing EOF.
    pub fn sources(&self) -> impl Iterator<Item = Source> + '_ {
        // A leader can exit while a descendant holds its pipes. Its process
        // descriptor would then keep every wait ready until those pipes close.
        let exit = match &self.exit {
            Exit::Descriptor(fd) if self.awaiting_exit() => Some(Source {
                channel: Channel::Exit,
                fd: fd.clone(),
                interest: Interest::Read,
            }),
            _ => None,
        };
        self.pipes
            .open()
            .map(|(channel, pipe)| Source {
                channel,
                fd: pipe.clone(),
                interest: channel.interest(),
            })
            .chain(exit)
    }

    /// Wake at this absolute time even if no channel is ready. If the kernel
    /// could not provide a process descriptor, this also schedules exit checks.
    pub fn deadline(&self) -> Option<Duration> {
        let bound = match self.phase {
            Phase::Active { by, .. } => Some(by),
            Phase::Reaping { .. } => None,
            Phase::Failed(_) => return Some(Duration::ZERO),
            Phase::Done => return None,
        };
        if let Exit::Retry(at) = self.exit
            && self.awaiting_exit()
        {
            Some(bound.map_or(at, |by| at.min(by)))
        } else {
            bound
        }
    }

    fn awaiting_exit(&self) -> bool {
        matches!(self.phase, Phase::Active { .. } | Phase::Reaping { .. })
            && self.pipes.open().next().is_none()
    }

    /// Request a group kill now. A failure to stop the command takes priority
    /// over the interruption in the resulting [`Failure::Unwatched`].
    pub fn cancel(&mut self) {
        self.stop(Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "command cancelled",
        )));
    }

    /// Pump the pipes once and return the result when the child has been reaped
    /// or the system prevents stopping or reaping it. Read the same clock as
    /// [`Started::spawn`] before sending input and after observing an exit.
    pub fn step(&mut self, now: impl Fn() -> Duration) -> Option<Result<Output, Failure>> {
        if let Exit::Retry(at) = &mut self.exit {
            *at = now().saturating_add(MAX_PAUSE);
        }
        if let Phase::Active { by, .. } = self.phase {
            match self.pipes.advance(&self.child, || by.saturating_sub(now())) {
                Ok(Continue(_)) => return None,
                Ok(Break(waited)) => self.stop(Ok(waited)),
                Err(error) => self.stop(Err(error)),
            }
        }
        match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Reaping { report, result } => {
                let status = match self.child.try_wait() {
                    Ok(Some(status)) => Ok(status),
                    Err(error) if error.kind() != io::ErrorKind::Interrupted => Err(error),
                    _ => {
                        self.phase = Phase::Reaping { report, result };
                        return None;
                    }
                };
                Some(report.result(self.pipes.output(status, result)))
            }
            Phase::Failed(error) => Some(Err(error)),
            Phase::Done => None,
            Phase::Active { .. } => unreachable!("an active command returned or stopped"),
        }
    }

    fn stop(&mut self, result: io::Result<Waited>) {
        self.phase = match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Active { report, .. } => {
                let exited = matches!(result, Ok(Waited::Ended));
                let sent = kill(&mut self.child, exited);
                self.pipes.close();
                match sent {
                    Ok(()) => Phase::Reaping { report, result },
                    Err(error) => Phase::Failed(Failure::Unwatched {
                        name: report.name,
                        error,
                    }),
                }
            }
            other => other,
        };
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.phase, Phase::Active { .. } | Phase::Reaping { .. }) {
            self.cancel();
            let _ = self.child.try_wait();
        }
    }
}

struct Completion<T> {
    tag: T,
    report: Report,
}

struct Report {
    name: String,
    bound: Bound,
    stderr: Stream,
}

impl Report {
    fn result(self, result: io::Result<Option<Output>>) -> Result<Output, Failure> {
        let Self {
            name,
            bound,
            stderr,
        } = self;
        match result {
            Ok(Some(output)) if output.status.success() => Ok(output),
            Ok(Some(output)) => Err(Failure::Exited {
                name,
                output,
                stderr,
            }),
            Ok(None) => Err(Failure::Unended {
                name,
                bound,
                started: true,
            }),
            Err(error) => Err(Failure::Unwatched { name, error }),
        }
    }
}

fn start<I: AsRef<[u8]>>(
    command: &mut Command,
    how: Run<'_>,
    feed: I,
) -> Result<(Report, Watched<I>), Failure> {
    let bound = how.bound;
    let name = how.name.map_or_else(|| name(command), str::to_owned);
    let unstarted = |name| Failure::Unended {
        name,
        bound,
        started: false,
    };
    let by = match bound {
        Bound::Within(timeout) if timeout.is_zero() => return Err(unstarted(name)),
        Bound::Within(timeout) => Deadline::after(timeout),
        Bound::By(by) if by.remaining().is_none() => return Err(unstarted(name)),
        Bound::By(by) => by,
    };
    assert!(
        by.remaining() < Some(Duration::MAX),
        "the bound of a run of `{name}` is past what the clock can hold, so it is never reached: \
         expected one that is, as a run that is to outlive any bound starts by `spawn`"
    );
    let group = if how.foreground
        || matches!(how.stdout, Stream::Inherited)
        || matches!(how.stderr, Stream::Inherited)
    {
        Group::Callers
    } else {
        Group::Own
    };
    let Spawned { child, report } = spawn(command, how, name, group)?;
    match Watched::new(child, group, by, feed) {
        Ok(child) => Ok((report, child)),
        Err(error) => Err(Failure::Unwatched {
            name: report.name,
            error,
        }),
    }
}

struct Spawned {
    report: Report,
    child: Child,
}

fn spawn(
    command: &mut Command,
    how: Run<'_>,
    name: String,
    group: Group,
) -> Result<Spawned, Failure> {
    let Run {
        bound,
        echo,
        input,
        stdout,
        stderr,
        ..
    } = how;
    if let Echo::Line = echo
        && let Err(error) = echoed(command)
    {
        let expected = "expected this process's standard error to take the echo".to_owned();
        return Err(Failure::Unstarted {
            name,
            error,
            expected,
        });
    }
    let stdin = input.map_or_else(Stdio::null, |_| Stdio::piped());
    command
        .stdin(stdin)
        .stdout(stdio(stdout))
        .stderr(stdio(stderr));
    // A reused command keeps any process group set by a previous run.
    command.process_group(match group {
        Group::Callers => rustix::process::getpgrp().as_raw_nonzero().get(),
        Group::Own => 0,
    });
    #[expect(clippy::disallowed_methods, reason = "the child is watched to its end")]
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Err(Failure::unstarted(command, name, error)),
    };
    Ok(Spawned {
        report: Report {
            name,
            bound,
            stderr,
        },
        child,
    })
}

fn echoed(command: &Command) -> io::Result<()> {
    // On one line, as a newline in an argument would start another.
    let line = format!("{}\n", Text::line(&format!("$ {}", shown(command))));
    terminal::show(&Text::escaped(&line))
        .map_err(|error| io::Error::new(error.kind(), format!("echoing it failed: {error}")))
}

fn stdio(stream: Stream) -> Stdio {
    match stream {
        Stream::Captured => Stdio::piped(),
        Stream::Inherited => Stdio::inherit(),
        Stream::Discarded => Stdio::null(),
    }
}

/// What `output`'s command printed on its standard output, as text, less one trailing `\n`, then
/// one trailing `\r`, as xshell's `read` gives it; an error if it isn't UTF-8.
// https://github.com/matklad/xshell/blob/9a405946ecbbfe50fe4a7229bd764194154e4ce6/src/lib.rs#L991-L998
pub fn printed(output: Output) -> Result<String, String> {
    let mut printed = String::from_utf8(output.stdout).map_err(|error| {
        let error = error.utf8_error();
        format!("the standard output isn't UTF-8: {error}: expected text")
    })?;
    for end in ['\n', '\r'] {
        if printed.ends_with(end) {
            printed.pop();
        }
    }
    Ok(printed)
}
