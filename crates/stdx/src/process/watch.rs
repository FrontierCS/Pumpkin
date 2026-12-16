//! Following runs' children on this thread alone: feeding each its input and reading its outputs
//! as each pipe is ready, until one run has ended, its pipes closed and its child exited, or has
//! reached its bound; then killing what is left of that run, and reaping its child.
//!
//! No pipe is left to a thread of its own, so a pipe that a process the command started holds open
//! keeps nothing waiting past the bound.

// Each pipe is read as it is ready, as TigerBeetle's `exec_inner` polls both outputs within its
// timeout and caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L516-L531

use std::borrow::Borrow;
use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::ControlFlow::{self, Break, Continue};
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus, Output};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::Pid;

use super::children::{kill, waitid_exited_nowait};
use super::{FIRST_PAUSE, MAX_PAUSE};
use crate::Deadline;
use crate::reactor::Interest;

// The most of each stream that a run captures, as TigerBeetle's `exec` caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L468
const MAX_CAPTURED_BYTES: usize = 128 * 1024 * 1024;

// Each wait is given to `poll` in nanoseconds alone.
const _: () = assert!(MAX_PAUSE.as_secs() == 0);

/// Whose process group a run's child is in, which says what its end kills.
#[derive(Clone, Copy)]
pub(super) enum Group {
    /// One that the child leads, killed whole.
    Own,
    /// This process's, in which the child alone is killed, and only at the bound.
    Callers,
}

impl Group {
    pub(super) fn reap(self, child: &mut Child, exited: bool) -> io::Result<ExitStatus> {
        match self {
            // Its group is killed while the child, unreaped, leads it, so its ID names no other.
            Self::Own => kill(child, exited)?,
            Self::Callers if !exited => child.kill()?,
            Self::Callers => {}
        }
        child.wait()
    }
}

pub(super) struct Watched<I> {
    child: Child,
    group: Group,
    by: Deadline,
    pipes: Pipes<I, File>,
    reaped: bool,
}

impl<I: AsRef<[u8]>> Watched<I> {
    pub(super) fn new(mut child: Child, group: Group, by: Deadline, input: I) -> io::Result<Self> {
        let watched = Self {
            pipes: Pipes::new(&mut child, input),
            child,
            group,
            by,
            reaped: false,
        };
        watched.pipes.nonblocking()?;
        Ok(watched)
    }

    fn pipes(&self) -> impl Iterator<Item = PollFd<'_>> {
        self.pipes.open().map(|(channel, pipe)| {
            let flags = match channel.interest() {
                Interest::Read => PollFlags::IN,
                Interest::Write => PollFlags::OUT,
                Interest::Both => PollFlags::IN | PollFlags::OUT,
            };
            PollFd::new(pipe, flags)
        })
    }

    pub(super) fn finish(mut self, waited: io::Result<Waited>) -> io::Result<Option<Output>> {
        let exited = matches!(waited, Ok(Waited::Ended));
        let status = self.group.reap(&mut self.child, exited);
        self.reaped = true;
        self.pipes.output(status, waited)
    }
}

impl<I> Drop for Watched<I> {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.group.reap(&mut self.child, false);
        }
    }
}

/// Why [`wait_one`] stopped waiting for a run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Waited {
    /// Its child exited and each of its pipes closed.
    Ended,
    /// It reached its bound first.
    Bound,
    Cancelled,
}

/// The first run that ended or reached its bound. An interruption or failure of
/// the whole poll is reported against the first run.
pub(super) fn wait_one<T, I: AsRef<[u8]>>(
    runs: &mut [(T, Watched<I>)],
    interrupted: &dyn Fn() -> bool,
) -> (usize, io::Result<Waited>) {
    let mut pause = FIRST_PAUSE;
    loop {
        if interrupted() {
            return (0, Ok(Waited::Cancelled));
        }
        let mut timeout = pause;
        for (index, (_, run)) in runs.iter_mut().enumerate() {
            let left = || run.by.remaining().unwrap_or_default();
            match run.pipes.advance(&run.child, left) {
                Ok(Continue(left)) => timeout = timeout.min(left),
                Ok(Break(waited)) => return (index, Ok(waited)),
                Err(error) => return (index, Err(error)),
            }
        }
        let mut pipes: Vec<_> = runs.iter().flat_map(|(_, run)| run.pipes()).collect();
        if let Err(error) = wait(&mut pipes, timeout) {
            return (0, Err(error));
        }
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Waits until one of `ready` is, or `pause`, which is under a second, has passed.
fn wait(ready: &mut [PollFd<'_>], pause: Duration) -> io::Result<()> {
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: pause.subsec_nanos().into(),
    };
    match rustix::event::poll(ready, Some(&timeout)) {
        // A signal that this process catches ends the wait early, which the next one makes up.
        Ok(_) | Err(Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    Stdin,
    Stdout,
    Stderr,
    Exit,
}

impl Channel {
    pub(super) fn interest(self) -> Interest {
        match self {
            Self::Stdin => Interest::Write,
            Self::Stdout | Self::Stderr | Self::Exit => Interest::Read,
        }
    }
}

pub(super) struct Pipes<I, F> {
    stdout: Reading<F>,
    stderr: Reading<F>,
    stdin: Feeding<I, F>,
}

impl<I: AsRef<[u8]>, F: From<File> + Borrow<File>> Pipes<I, F> {
    pub(super) fn new(child: &mut Child, input: I) -> Self {
        Self {
            stdout: Reading::new(child.stdout.take().map(OwnedFd::from), "output"),
            stderr: Reading::new(child.stderr.take().map(OwnedFd::from), "error"),
            stdin: Feeding {
                pipe: child
                    .stdin
                    .take()
                    .map(OwnedFd::from)
                    .map(File::from)
                    .map(F::from),
                input,
                written: 0,
            },
        }
    }

    pub(super) fn nonblocking(&self) -> io::Result<()> {
        for (_, pipe) in self.open() {
            rustix::io::ioctl_fionbio(pipe.borrow(), true)?;
        }
        Ok(())
    }

    pub(super) fn open(&self) -> impl Iterator<Item = (Channel, &F)> {
        [
            (Channel::Stdout, self.stdout.pipe.as_ref()),
            (Channel::Stderr, self.stderr.pipe.as_ref()),
            (Channel::Stdin, self.stdin.pipe.as_ref()),
        ]
        .into_iter()
        .filter_map(|(channel, pipe)| pipe.map(|pipe| (channel, pipe)))
    }

    pub(super) fn advance(
        &mut self,
        child: &Child,
        left: impl Fn() -> Duration,
    ) -> io::Result<ControlFlow<Waited, Duration>> {
        if left().is_zero() {
            return Ok(Break(Waited::Bound));
        }
        self.stdout.read()?;
        self.stderr.read()?;
        self.stdin.write(&left)?;
        let ended = self.open().next().is_none() && waitid_exited_nowait(Pid::from_child(child))?;
        // The caller must observe both the exit and closed pipes in time.
        Ok(match left() {
            Duration::ZERO => Break(Waited::Bound),
            _ if ended => Break(Waited::Ended),
            remaining => Continue(remaining),
        })
    }

    pub(super) fn close(&mut self) {
        self.stdout.pipe = None;
        self.stderr.pipe = None;
        self.stdin.pipe = None;
    }

    pub(super) fn output(
        &mut self,
        status: io::Result<ExitStatus>,
        waited: io::Result<Waited>,
    ) -> io::Result<Option<Output>> {
        let status = status?;
        Ok((waited? == Waited::Ended).then(|| Output {
            status,
            stdout: std::mem::take(&mut self.stdout.read),
            stderr: std::mem::take(&mut self.stderr.read),
        }))
    }
}

/// An output of the child's, the standard `stream`, read until its pipe closes.
struct Reading<F> {
    pipe: Option<F>,
    read: Vec<u8>,
    stream: &'static str,
}

impl<F: From<File> + Borrow<File>> Reading<F> {
    fn new(fd: Option<OwnedFd>, stream: &'static str) -> Self {
        Self {
            pipe: fd.map(File::from).map(F::from),
            read: Vec::new(),
            stream,
        }
    }

    /// Reads what the pipe holds, and closes it at its end; an error once it passes
    /// [`MAX_CAPTURED_BYTES`].
    fn read(&mut self) -> io::Result<()> {
        let Some(pipe) = &self.pipe else {
            return Ok(());
        };
        // A byte past the cap tells a stream that passes it from one that ends at it.
        let left = MAX_CAPTURED_BYTES + 1 - self.read.len();
        // One pipeful per turn lets the other streams and deadlines make progress.
        let limit = left.min(64 * 1024);
        let read = pipe.borrow().take(limit as u64).read_to_end(&mut self.read);
        match read {
            _ if self.read.len() > MAX_CAPTURED_BYTES => {
                let (stream, mib) = (self.stream, MAX_CAPTURED_BYTES >> 20);
                Err(io::Error::other(format!(
                    "its standard {stream} passed the {mib} MiB that a run captures, so it was \
                     killed: expected less"
                )))
            }
            Ok(n) if n == limit => Ok(()),
            Ok(_) => {
                self.pipe = None;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The child's standard input, closed once the full input has been written.
struct Feeding<I, F> {
    pipe: Option<F>,
    input: I,
    written: usize,
}

impl<I: AsRef<[u8]>, F: Borrow<File>> Feeding<I, F> {
    /// Writes what the pipe takes, and closes it once it has taken all.
    fn write(&mut self, left: impl Fn() -> Duration) -> io::Result<()> {
        let Some(pipe) = &self.pipe else {
            return Ok(());
        };
        let input = self.input.as_ref();
        while self.written < input.len() {
            if left().is_zero() {
                return Ok(());
            }
            match pipe.borrow().write(&input[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    self.written += written;
                    if self.written < input.len() {
                        return Ok(());
                    }
                }
                Err(error) => match error.kind() {
                    io::ErrorKind::WouldBlock => return Ok(()),
                    io::ErrorKind::Interrupted => {}
                    // A command that closes its end first takes no more, which is no failure.
                    io::ErrorKind::BrokenPipe => break,
                    _ => return Err(error),
                },
            }
        }
        self.pipe = None;
        Ok(())
    }
}
