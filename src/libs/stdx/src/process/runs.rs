//! Commands that run side by side on one thread, each to its end within its bound.
//!
//! Each command has an operation pending for each of its open pipes, for its exit and for its
//! bound, and a completion of any of them moves it on. It leaves the set once none is pending.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::ops::ControlFlow;
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Output};
use std::time::Instant;

use ioloop::{Done, Epoll, Fd, Machine, Op};
use rustix::process::Pid;

use super::run::{Group, Report, Started, start, unstarted};
use super::{Failure, Run};

// The most of each stream that a run captures, as TigerBeetle's `exec` caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L468
const MAX_CAPTURED_BYTES: usize = 128 * 1024 * 1024;

// What a pipe holds by default.
const CHUNK: usize = 64 * 1024;

/// Concurrent bounded commands, each identified by its caller's key.
///
/// Call [`next`](Iterator::next) to follow them all until one ends. A command times out unless
/// the set sees its exit and its closed pipes before its bound, however soon after it exited.
/// Dropping the set kills and reaps its unfinished commands under the rules for
/// [`Stream`](super::Stream).
///
/// Every command is reaped but one that this process may not kill, whose failure says so.
pub struct Runs<K, I = Epoll<Tag>> {
    io: I,
    started: u64,
    running: BTreeMap<u64, Running<K>>,
    unstarted: VecDeque<(K, Result<Output, Failure>)>,
}

/// What an operation of a [`Runs`] is for.
#[derive(Clone, Copy, Debug)]
pub struct Tag {
    run: u64,
    part: Part,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Stdin,
    Stdout,
    Stderr,
    Exit,
    Bound,
}

impl<K> Runs<K> {
    pub fn new() -> io::Result<Self> {
        Ok(Self::on(Epoll::new()?))
    }
}

impl<K, I: Machine<Tag = Tag>> Runs<K, I> {
    pub fn on(io: I) -> Self {
        Self {
            io,
            started: 0,
            running: BTreeMap::new(),
            unstarted: VecDeque::new(),
        }
    }

    /// Starts a command and returns while it runs. [`next`](Iterator::next) reports a failure to
    /// start.
    ///
    /// # Panics
    ///
    /// Panics for the same invalid bound as [`run`](super::run).
    pub fn start(&mut self, key: K, command: &mut Command, how: Run<'_>) {
        self.start_with(key, command, how, AtBound::Kill);
    }

    fn start_with(&mut self, key: K, command: &mut Command, how: Run<'_>, at_bound: AtBound) {
        let started = match start(command, how) {
            Ok(started) => started,
            Err(failure) => return self.unstarted.push_back((key, Err(failure))),
        };
        let run = self.started;
        self.started += 1;
        let input = started.input;
        let mut running = Running::new(run, key, started, at_bound);
        if let Err(error) = running.begin(&mut self.io, input) {
            running.stop(&mut self.io, Stopped::Failed(error));
        }
        self.running.insert(run, running);
    }

    /// Takes one completion, and gives the command that has nothing pending after it, if one does.
    fn advance(&mut self) -> Option<Running<K>> {
        let Some((Tag { run, part }, done)) = self.io.wait() else {
            unreachable!("a command runs with nothing pending that would end it")
        };
        let Some(running) = self.running.get_mut(&run) else {
            unreachable!("a command leaves the set only once nothing of it is pending")
        };
        running.completed(&mut self.io, part, done);
        if running.pending.is_empty() {
            return self.running.remove(&run);
        }
        None
    }
}

impl<K, I: Machine<Tag = Tag>> Iterator for Runs<K, I> {
    type Item = (K, Result<Output, Failure>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(unstarted) = self.unstarted.pop_front() {
                return Some(unstarted);
            }
            if self.running.is_empty() {
                return None;
            }
            if let Some(ended) = self.advance() {
                return Some(ended.end());
            }
        }
    }
}

/// A set of `command` alone, which has ended in time if it has once the set sees its bound pass.
/// Whoever calls this does nothing but follow it, so only a stop of this process makes that late.
pub fn one(command: &mut Command, how: Run<'_>) -> Result<Runs<()>, Failure> {
    let mut runs = Runs::new().map_err(|error| unstarted(command, how, error))?;
    // One look finds the exit and the last that it wrote, and another that its outputs are closed.
    runs.start_with((), command, how, AtBound::Look(2));
    Ok(runs)
}

/// Runs `command` as [`run`](super::run) does, and gives `line` each line that it writes to its
/// standard error once it is there, without the line's end. `how` captures that stream.
///
/// A `line` that breaks ends the command, which is killed and reaped.
///
/// # Panics
///
/// Panics for the same invalid bound as [`run`](super::run).
pub fn follow<B>(
    command: &mut Command,
    how: Run<'_>,
    mut line: impl FnMut(&str) -> ControlFlow<B>,
) -> ControlFlow<B, Result<Output, Failure>> {
    let mut tell = |written: &[u8]| {
        for text in written.split_inclusive(|&byte| byte == b'\n') {
            let text = String::from_utf8_lossy(text);
            line(text.trim_end_matches(['\n', '\r']))?;
        }
        ControlFlow::Continue(())
    };
    let mut runs = match one(command, how) {
        Ok(runs) => runs,
        Err(failure) => return ControlFlow::Continue(Err(failure)),
    };
    if let Some(((), ran)) = runs.unstarted.pop_front() {
        return ControlFlow::Continue(ran);
    }
    let mut told = 0;
    loop {
        if let Some(running) = runs.advance() {
            // Whatever ended the command, the last of what it wrote may end in no newline.
            let rest = running.stderr.read[told..].to_vec();
            let ((), ran) = running.end();
            tell(&rest)?;
            return ControlFlow::Continue(ran);
        }
        if let Some(running) = runs.running.values().next() {
            let untold = &running.stderr.read[told..];
            if let Some(end) = untold.iter().rposition(|&byte| byte == b'\n') {
                tell(&untold[..=end])?;
                told += end + 1;
            }
        }
    }
}

impl<K, I> Drop for Runs<K, I> {
    fn drop(&mut self) {
        for running in self.running.values_mut() {
            if running.group.kill(&mut running.child).is_ok() {
                let _ = running.child.wait();
            }
        }
    }
}

struct Running<K> {
    run: u64,
    key: K,
    report: Report,
    child: Child,
    group: Group,
    /// The bound.
    at: Instant,
    at_bound: AtBound,
    /// What has yet to complete.
    pending: BTreeMap<Part, Op>,
    /// The command's standard input, until it has all of it or takes no more, and how much it took.
    stdin: Option<Fd>,
    written: usize,
    stdout: Capture,
    stderr: Capture,
    stopped: Option<Stopped>,
}

/// What becomes of a command at its bound.
#[derive(Clone, Copy)]
enum AtBound {
    /// It is killed, and so late if it had ended without the set seeing it.
    Kill,
    /// The set looks this many times more whether it has ended.
    Look(u32),
}

/// What a command wrote to an output, whose pipe is open until the command and all that it
/// started have closed it.
#[derive(Default)]
struct Capture {
    pipe: Option<Fd>,
    read: Vec<u8>,
}

/// Why a command was stopped before it ended.
enum Stopped {
    Bound,
    Failed(io::Error),
    /// It couldn't be killed, so it may run on.
    Unkilled(io::Error),
}

impl<K> Running<K> {
    fn new(run: u64, key: K, started: Started<'_>, at_bound: AtBound) -> Self {
        let Started {
            report,
            child,
            group,
            by,
            input: _,
        } = started;
        let Some(at) = by.instant() else {
            unreachable!("`start` refuses a bound that is never reached")
        };
        Self {
            run,
            key,
            report,
            child,
            group,
            at,
            at_bound,
            pending: BTreeMap::new(),
            stdin: None,
            written: 0,
            stdout: Capture::default(),
            stderr: Capture::default(),
            stopped: None,
        }
    }

    fn begin(&mut self, io: &mut impl Machine<Tag = Tag>, input: &[u8]) -> io::Result<()> {
        let bound = io.timeout(self.tag(Part::Bound), self.at);
        self.pending.insert(Part::Bound, bound);
        let exit = io.exited(self.tag(Part::Exit), Pid::from_child(&self.child));
        self.pending.insert(Part::Exit, exit);
        if let Some(pipe) = self.child.stdout.take() {
            self.stdout.pipe = Some(io.adopt(OwnedFd::from(pipe))?);
            self.read_on(io, Part::Stdout, Vec::with_capacity(CHUNK));
        }
        if let Some(pipe) = self.child.stderr.take() {
            self.stderr.pipe = Some(io.adopt(OwnedFd::from(pipe))?);
            self.read_on(io, Part::Stderr, Vec::with_capacity(CHUNK));
        }
        if let Some(pipe) = self.child.stdin.take()
            && !input.is_empty()
        {
            self.stdin = Some(io.adopt(OwnedFd::from(pipe))?);
            self.write_on(io, input.to_vec());
        }
        Ok(())
    }

    fn tag(&self, part: Part) -> Tag {
        let run = self.run;
        Tag { run, part }
    }

    fn capture(&mut self, part: Part) -> &mut Capture {
        match part {
            Part::Stdout => &mut self.stdout,
            Part::Stderr => &mut self.stderr,
            Part::Stdin | Part::Exit | Part::Bound => {
                unreachable!("{part:?} is no output of a command")
            }
        }
    }

    fn read_on(&mut self, io: &mut impl Machine<Tag = Tag>, part: Part, buffer: Vec<u8>) {
        let tag = self.tag(part);
        if let Some(pipe) = &self.capture(part).pipe {
            let op = io.read(tag, pipe, buffer);
            self.pending.insert(part, op);
        }
    }

    fn write_on(&mut self, io: &mut impl Machine<Tag = Tag>, input: Vec<u8>) {
        if let Some(pipe) = &self.stdin {
            let op = io.write(self.tag(Part::Stdin), pipe, input, self.written);
            self.pending.insert(Part::Stdin, op);
        }
    }

    fn completed(&mut self, io: &mut impl Machine<Tag = Tag>, part: Part, done: Done<Fd>) {
        self.pending.remove(&part);
        match (part, done) {
            (Part::Stdout | Part::Stderr, Done::Read { buffer, result }) => {
                self.read(io, part, buffer, result);
            }
            (Part::Stdin, Done::Wrote { buffer, result }) => self.wrote(io, buffer, result),
            (Part::Exit, Done::Exited(Err(error))) => self.stop(io, Stopped::Failed(error)),
            // With nothing else pending, the command has ended, and its bound was canceled.
            (Part::Bound, Done::Timeout(Ok(()))) if !self.pending.is_empty() => {
                self.reached_bound(io);
            }
            (Part::Exit, Done::Exited(Ok(()))) | (Part::Bound, Done::Timeout(_)) => {}
            (part, done) => unreachable!("an operation for {part:?} completed as {done:?}"),
        }
        if self.pending.len() == 1
            && let Some(&bound) = self.pending.get(&Part::Bound)
        {
            if matches!(self.at_bound, AtBound::Kill) && io.now() >= self.at {
                self.stopped.get_or_insert(Stopped::Bound);
            }
            io.cancel(bound);
        }
    }

    fn reached_bound(&mut self, io: &mut impl Machine<Tag = Tag>) {
        match self.at_bound {
            AtBound::Look(looks @ 1..) if self.stopped.is_none() => {
                self.at_bound = AtBound::Look(looks - 1);
                let again = io.timeout(self.tag(Part::Bound), io.now());
                self.pending.insert(Part::Bound, again);
            }
            AtBound::Look(_) | AtBound::Kill => self.stop(io, Stopped::Bound),
        }
    }

    fn read(
        &mut self,
        io: &mut impl Machine<Tag = Tag>,
        part: Part,
        mut buffer: Vec<u8>,
        result: io::Result<usize>,
    ) {
        let capture = self.capture(part);
        capture.read.append(&mut buffer);
        match result {
            Ok(0) => capture.pipe = None,
            Ok(_) if capture.read.len() > MAX_CAPTURED_BYTES => {
                self.stop(io, Stopped::Failed(passed(part)));
            }
            Ok(_) => self.read_on(io, part, buffer),
            Err(error) => self.stop(io, Stopped::Failed(error)),
        }
    }

    fn wrote(
        &mut self,
        io: &mut impl Machine<Tag = Tag>,
        input: Vec<u8>,
        result: io::Result<usize>,
    ) {
        match result {
            Ok(0) => self.stop(io, Stopped::Failed(io::ErrorKind::WriteZero.into())),
            Ok(wrote) => {
                self.written += wrote;
                if self.written == input.len() {
                    self.stdin = None;
                }
                self.write_on(io, input);
            }
            // A command that closes its end first takes no more, which is no failure.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => self.stdin = None,
            Err(error) => self.stop(io, Stopped::Failed(error)),
        }
    }

    /// Kills the command, and cancels what it has pending but its exit, unless it was stopped
    /// before.
    fn stop(&mut self, io: &mut impl Machine<Tag = Tag>, why: Stopped) {
        if self.stopped.is_some() {
            return;
        }
        let killed = self.group.kill(&mut self.child);
        for (&part, &op) in &self.pending {
            if part != Part::Exit || killed.is_err() {
                io.cancel(op);
            }
        }
        // Nothing reads or writes them again.
        (self.stdin, self.stdout.pipe, self.stderr.pipe) = (None, None, None);
        self.stopped = Some(match killed {
            Ok(()) => why,
            Err(error) => Stopped::Unkilled(error),
        });
    }

    /// Reaps the command, which has nothing pending, and says how it ended.
    fn end(self) -> (K, Result<Output, Failure>) {
        let Self {
            key,
            report,
            mut child,
            group,
            stdout,
            stderr,
            stopped,
            ..
        } = self;
        if let Some(Stopped::Unkilled(error)) = stopped {
            let error = io::Error::new(error.kind(), format!("killing it failed: {error}"));
            return (key, Err(report.unwatched(error)));
        }
        let killed = match group {
            Group::Own => group.kill(&mut child),
            Group::Callers => Ok(()),
        };
        let status = child.wait();
        let ended = match (stopped, killed.and(status)) {
            (Some(Stopped::Failed(error) | Stopped::Unkilled(error)), _) | (_, Err(error)) => {
                Err(report.unwatched(error))
            }
            (Some(Stopped::Bound), Ok(_)) => Err(report.unended()),
            (None, Ok(status)) => report.exited(Output {
                status,
                stdout: stdout.read,
                stderr: stderr.read,
            }),
        };
        (key, ended)
    }
}

fn passed(part: Part) -> io::Error {
    let stream = match part {
        Part::Stdout => "output",
        _ => "error",
    };
    let mib = MAX_CAPTURED_BYTES >> 20;
    io::Error::other(format!(
        "its standard {stream} passed the {mib} MiB that a run captures, so it was killed: \
         expected less"
    ))
}
