//! Commands run to their ends within the bounds that their callers state, each killed at its
//! bound, or once a captured stream passes what a run holds: with what it started, where it has a
//! process group of its own.
//!
//! [`run`] waits for one command. [`Runs`] watches several at once on the calling thread and hands
//! back each as it ends, so that the caller can start what depends on it while the rest run on.

use std::collections::VecDeque;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use stdx::Deadline;
use stdx::terminal::{self, Text};

use super::command::{name, shown};
use super::watch::{Group, Process, System, Waited, Watched, wait_one};
use super::{Failure, failure};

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

/// Runs `command` to its end as `how` says, and gives its output if it exits with 0.
///
/// The command is killed at its bound, or once a captured stream passes 128 MiB, with what it
/// started where [`Stream`] says; a stream not captured is empty in the output. A command whose
/// bound leaves it no time neither starts nor echoes, and one outlives this process if it dies.
///
/// # Panics
///
/// Panics if `how`'s bound is never reached, as one past what the clock can hold is.
pub fn run(command: &mut Command, how: Run<'_>) -> Result<Output, Failure> {
    one(command, how)
}

fn one(program: impl Launch, how: Run<'_>) -> Result<Output, Failure> {
    let mut running = [start(program, how, how.input.unwrap_or_default())?];
    let (_, waited) = wait_one(&mut running);
    let [(report, child)] = running;
    report.finish(child, waited)
}

/// Concurrent bounded commands, each identified by its caller's tag.
///
/// Call [`next`](Iterator::next) to drain pipes, check deadlines and receive a completion.
/// A command times out unless the set observes its exit and closed pipes by its deadline, even
/// if it exited between calls. Dropping the set kills and reaps its unfinished commands under
/// the rules for [`Stream`].
pub struct Runs<T>(Set<T, System>);

type Active<T, P> = (Completion<T>, Watched<Vec<u8>, P>);

struct Set<T, P: Process> {
    active: Vec<Active<T, P>>,
    unstarted: VecDeque<(T, Failure)>,
}

impl<T> Default for Runs<T> {
    fn default() -> Self {
        Self(Set::default())
    }
}

impl<T, P: Process> Default for Set<T, P> {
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
        self.0.start(tag, command, how);
    }
}

impl<T> Iterator for Runs<T> {
    type Item = (T, Result<Output, Failure>);

    /// Waits for any command to finish while servicing the pipes and deadlines of all of them.
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

impl<T, P: Process> Set<T, P> {
    fn start(&mut self, tag: T, program: impl Launch<Child = P>, how: Run<'_>) {
        match start(program, how, how.input.unwrap_or_default().to_owned()) {
            Ok((report, child)) => self.active.push((Completion { tag, report }, child)),
            Err(error) => self.unstarted.push_back((tag, error)),
        }
    }
}

impl<T, P: Process> Iterator for Set<T, P> {
    type Item = (T, Result<Output, Failure>);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some((tag, error)) = self.unstarted.pop_front() {
            return Some((tag, Err(error)));
        }
        if self.active.is_empty() {
            return None;
        }
        let (done, waited) = wait_one(&mut self.active);
        let (Completion { tag, report }, child) = self.active.swap_remove(done);
        // The caller can leave a completed child waiting between calls to next.
        // In a set, its end counts only if we observed it in time.
        let in_time = waited.map(|waited| match child.process.remaining() {
            Some(_) => waited,
            None => Waited::Bound,
        });
        Some((tag, report.finish(child, in_time)))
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
    fn finish(
        self,
        child: Watched<impl AsRef<[u8]>, impl Process>,
        waited: io::Result<Waited>,
    ) -> Result<Output, Failure> {
        let Self {
            name,
            bound,
            stderr,
        } = self;
        match child.finish(waited) {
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

trait Launch {
    type Child: Process;

    fn name(&self) -> String;

    fn launch<I>(
        self,
        name: &str,
        how: Run<'_>,
        group: Group,
        input: I,
    ) -> Result<Watched<I, Self::Child>, Failure>;
}

fn start<I, L: Launch>(
    program: L,
    how: Run<'_>,
    feed: I,
) -> Result<(Report, Watched<I, L::Child>), Failure> {
    let name = how.name.map_or_else(|| program.name(), str::to_owned);
    if matches!(how.bound, Bound::Within(Duration::ZERO)) {
        return Err(Failure::Unended {
            name,
            bound: how.bound,
            started: false,
        });
    }
    let inherited =
        matches!(how.stdout, Stream::Inherited) || matches!(how.stderr, Stream::Inherited);
    let group = if how.foreground || inherited {
        Group::Callers
    } else {
        Group::Own
    };
    let child = program.launch(&name, how, group, feed)?;
    Ok((
        Report {
            name,
            bound: how.bound,
            stderr: how.stderr,
        },
        child,
    ))
}

impl Launch for &mut Command {
    type Child = System;

    fn name(&self) -> String {
        name(self)
    }

    fn launch<I>(
        self,
        name: &str,
        how: Run<'_>,
        group: Group,
        feed: I,
    ) -> Result<Watched<I>, Failure> {
        let Run {
            bound,
            echo,
            input,
            stdout,
            stderr,
            ..
        } = how;
        let by = match bound {
            Bound::Within(timeout) => Deadline::after(timeout),
            Bound::By(by) if by.remaining().is_none() => {
                return Err(Failure::Unended {
                    name: name.to_owned(),
                    bound,
                    started: false,
                });
            }
            Bound::By(by) => by,
        };
        assert!(
            by.remaining() < Some(Duration::MAX),
            "the bound of a run of `{name}` is past what the clock can hold, so it is never reached: \
             expected one that is, as a run that is to outlive any bound starts by `spawn`"
        );
        if let Echo::Line = echo
            && let Err(error) = echoed(self)
        {
            let expected = "expected this process's standard error to take the echo".to_owned();
            return Err(Failure::Unstarted {
                name: name.to_owned(),
                error,
                expected,
            });
        }
        let stdin = input.map_or_else(Stdio::null, |_| Stdio::piped());
        self.stdin(stdin)
            .stdout(stdio(stdout))
            .stderr(stdio(stderr));
        // A Command keeps the group an earlier run set.
        self.process_group(match group {
            Group::Callers => rustix::process::getpgrp().as_raw_nonzero().get(),
            Group::Own => 0,
        });
        #[expect(clippy::disallowed_methods, reason = "the child is watched to its end")]
        let child = match self.spawn() {
            Ok(child) => child,
            Err(error) => return Err(failure::unstarted(self, name.to_owned(), error)),
        };
        System::watch(child, group, by, feed).map_err(|error| Failure::Unwatched {
            name: name.to_owned(),
            error,
        })
    }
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

#[cfg(test)]
mod tests;
