//! Following runs' children on this thread alone: feeding each its input and reading its outputs
//! as each pipe is ready, until one run has ended, its pipes closed and its child exited, or has
//! reached its bound; then killing what is left of that run, and reaping its child.
//!
//! No pipe is left to a thread of its own, so a pipe that a process the command started holds open
//! keeps nothing waiting past the bound.

// Each pipe is read as it is ready, as TigerBeetle's `exec_inner` polls both outputs within its
// timeout and caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L516-L531

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus, Output};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::{Pid, WaitId, WaitIdOptions};
use stdx::Deadline;

use super::{FIRST_PAUSE, MAX_PAUSE, kill_group};

// The most of each stream that a run captures, as TigerBeetle's `exec` caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L468
const MAX_CAPTURED_BYTES: usize = 128 * 1024 * 1024;

// Each wait is given to `poll` in nanoseconds alone.
const _: () = assert!(MAX_PAUSE.as_secs() == 0);

/// Whose process group a run's child is in, which says what its end kills.
#[derive(Clone, Copy)]
pub enum Group {
    /// One that the child leads, killed whole.
    Own,
    /// This process's, in which the child alone is killed, and only at the bound.
    Callers,
}

/// A child and its nonblocking pipes. Checking for exit must leave the
/// child unreaped so that its supervisor can still signal the group.
pub trait Process: Sized {
    type Input: Write;
    type Output: Read;

    fn remaining(&self) -> Option<Duration>;
    fn exited(&self) -> io::Result<bool>;
    fn kill_group(&mut self) -> io::Result<()>;
    fn kill(&mut self) -> io::Result<()>;
    fn reap(&mut self) -> io::Result<ExitStatus>;

    /// Wait for progress on any run, at most until the earliest bound
    /// or the next check for exit. All runs share one clock.
    fn wait<T, I>(runs: &[(T, Watched<I, Self>)], timeout: Duration) -> io::Result<()>;
}

pub struct System {
    child: Child,
    by: Deadline,
}

impl Process for System {
    type Input = File;
    type Output = File;

    fn remaining(&self) -> Option<Duration> {
        self.by.remaining()
    }

    fn exited(&self) -> io::Result<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let waited = rustix::process::waitid(WaitId::Pid(Pid::from_child(&self.child)), options)?;
        Ok(waited.is_some())
    }

    fn kill_group(&mut self) -> io::Result<()> {
        kill_group(self.child.id().cast_signed())
    }

    fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    fn wait<T, I>(runs: &[(T, Watched<I, Self>)], timeout: Duration) -> io::Result<()> {
        let mut pipes: Vec<_> = runs.iter().flat_map(|(_, run)| run.pipes()).collect();
        wait(&mut pipes, timeout)
    }
}

pub struct Watched<I, P: Process = System> {
    pub process: P,
    group: Group,
    stdout: Reading<P::Output>,
    stderr: Reading<P::Output>,
    stdin: Feeding<I, P::Input>,
    cleanup: Cleanup,
}

impl System {
    pub fn watch<I>(
        mut child: Child,
        group: Group,
        by: Deadline,
        input: I,
    ) -> io::Result<Watched<I>> {
        let stdin = child.stdin.take().map(pipe);
        let stdout = child.stdout.take().map(pipe);
        let stderr = child.stderr.take().map(pipe);
        let watched = Watched::new(Self { child, by }, group, input, stdin, stdout, stderr);
        for fd in watched.pipes() {
            rustix::io::ioctl_fionbio(fd, true)?;
        }
        Ok(watched)
    }
}

impl<I> Watched<I, System> {
    fn pipes(&self) -> impl Iterator<Item = PollFd<'_>> {
        [
            (&self.stdout.pipe, PollFlags::IN),
            (&self.stderr.pipe, PollFlags::IN),
            (&self.stdin.pipe, PollFlags::OUT),
        ]
        .into_iter()
        .filter_map(|(pipe, flags)| pipe.as_ref().map(|file| PollFd::new(file, flags)))
    }
}

fn pipe(fd: impl Into<OwnedFd>) -> File {
    File::from(fd.into())
}

impl<I, P: Process> Watched<I, P> {
    pub fn new(
        process: P,
        group: Group,
        input: I,
        stdin: Option<P::Input>,
        stdout: Option<P::Output>,
        stderr: Option<P::Output>,
    ) -> Self {
        Self {
            process,
            group,
            stdout: Reading::new(stdout, "output"),
            stderr: Reading::new(stderr, "error"),
            stdin: Feeding {
                pipe: stdin,
                input,
                written: 0,
            },
            cleanup: Cleanup::Pending,
        }
    }

    fn reap(&mut self, end: End) -> io::Result<ExitStatus> {
        match self.group {
            // Until the leader is reaped, its ID cannot name another group.
            Group::Own => self.process.kill_group()?,
            Group::Callers if matches!(end, End::Stop) => self.process.kill()?,
            Group::Callers => {}
        }
        self.process.reap()
    }
}

impl<I: AsRef<[u8]>, P: Process> Watched<I, P> {
    fn advance(&mut self) -> io::Result<bool> {
        self.stdout.read()?;
        self.stderr.read()?;
        self.stdin.write()?;
        Ok(self.stdout.pipe.is_none()
            && self.stderr.pipe.is_none()
            && self.stdin.pipe.is_none()
            && self.process.exited()?)
    }

    pub fn finish(mut self, waited: io::Result<Waited>) -> io::Result<Option<Output>> {
        let end = match waited {
            Ok(Waited::Ended) => End::Exited,
            Ok(Waited::Bound) | Err(_) => End::Stop,
        };
        let status = self.reap(end);
        self.cleanup = Cleanup::Attempted;
        let status = status?;
        Ok((waited? == Waited::Ended).then(|| Output {
            status,
            stdout: std::mem::take(&mut self.stdout.read),
            stderr: std::mem::take(&mut self.stderr.read),
        }))
    }
}

impl<I, P: Process> Drop for Watched<I, P> {
    fn drop(&mut self) {
        if matches!(self.cleanup, Cleanup::Pending) {
            let _ = self.reap(End::Stop);
        }
    }
}

// A failed kill also ends supervision. Drop must not repeat it.
enum Cleanup {
    Pending,
    Attempted,
}

#[derive(Clone, Copy)]
enum End {
    Exited,
    Stop,
}

/// Why [`wait_one`] stopped waiting for a run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Its child exited and each of its pipes closed.
    Ended,
    /// It reached its bound first.
    Bound,
}

/// The index of the first run that has ended or reached its bound, with which it did. A failure to
/// watch is given for the run it concerns, or for the first when waiting on them all fails.
pub fn wait_one<T, I: AsRef<[u8]>, P: Process>(
    runs: &mut [(T, Watched<I, P>)],
) -> (usize, io::Result<Waited>) {
    let mut pause = FIRST_PAUSE;
    loop {
        let mut timeout = pause;
        for (index, (_, run)) in runs.iter_mut().enumerate() {
            match run.advance() {
                Ok(false) => {}
                Ok(true) => return (index, Ok(Waited::Ended)),
                Err(error) => return (index, Err(error)),
            }
            let Some(left) = run.process.remaining() else {
                return (index, Ok(Waited::Bound));
            };
            timeout = timeout.min(left);
        }
        if let Err(error) = P::wait(runs, timeout) {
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

/// An output of the child's, the standard `stream`, read until its pipe closes.
struct Reading<R> {
    pipe: Option<R>,
    read: Vec<u8>,
    stream: &'static str,
}

impl<R: Read> Reading<R> {
    fn new(pipe: Option<R>, stream: &'static str) -> Self {
        Self {
            pipe,
            read: Vec::new(),
            stream,
        }
    }

    /// Reads what the pipe holds, and closes it at its end; an error once it passes
    /// [`MAX_CAPTURED_BYTES`].
    fn read(&mut self) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(());
        };
        // A byte past the cap tells a stream that passes it from one that ends at it.
        let left = MAX_CAPTURED_BYTES + 1 - self.read.len();
        // One pipeful per turn lets the other streams and deadlines make progress.
        let limit = left.min(64 * 1024);
        let read = Read::by_ref(pipe)
            .take(limit as u64)
            .read_to_end(&mut self.read);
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
struct Feeding<I, W> {
    pipe: Option<W>,
    input: I,
    written: usize,
}

impl<I: AsRef<[u8]>, W: Write> Feeding<I, W> {
    /// Writes what the pipe takes, and closes it once it has taken all.
    fn write(&mut self) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(());
        };
        let input = self.input.as_ref();
        while self.written < input.len() {
            match pipe.write(&input[self.written..]) {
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
