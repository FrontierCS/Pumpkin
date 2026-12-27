//! Following a run's child on this thread alone: feeding it its input and reading its outputs as
//! each pipe is ready, until its pipes closed and it exited, or it reached its bound; then killing
//! what is left of its group, and reaping it.
//!
//! No pipe is left to a thread of its own, so a pipe that a process the command started holds open
//! keeps nothing waiting past the bound.

// Each pipe is read as it is ready, as TigerBeetle's `exec_inner` polls both outputs within its
// timeout and caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L516-L531

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::process::{Child, Output};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::Pid;
use stdx::Deadline;

use super::{FIRST_PAUSE, MAX_PAUSE, kill_group, waitid_exited_nowait};

// The most of each stream that a run captures, as TigerBeetle's `exec` caps each:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L468
const MAX_CAPTURED_BYTES: usize = 128 * 1024 * 1024;

// Each wait is given to `poll` in nanoseconds alone.
const _: () = assert!(MAX_PAUSE.as_secs() == 0);

/// The output of `child`, which leads a process group, or `None` if it reached its bound, `by`.
pub fn to_end(mut child: Child, by: Deadline, input: &[u8]) -> io::Result<Option<Output>> {
    let mut stdin = Feeding {
        pipe: child.stdin.take().map(file),
        input,
    };
    let mut stdout = Reading::new(child.stdout.take().map(file), "output");
    let mut stderr = Reading::new(child.stderr.take().map(file), "error");
    let ended = ended(&child, by, &mut stdin, &mut stdout, &mut stderr);
    // Until the leader is reaped, its ID cannot name another group.
    kill_group(child.id().cast_signed())?;
    let status = child.wait()?;
    Ok(ended?.then_some(Output {
        status,
        stdout: stdout.read,
        stderr: stderr.read,
    }))
}

/// Whether `child` exited and each of its pipes closed before `by`.
fn ended(
    child: &Child,
    by: Deadline,
    stdin: &mut Feeding<'_>,
    stdout: &mut Reading,
    stderr: &mut Reading,
) -> io::Result<bool> {
    for pipe in [&stdin.pipe, &stdout.pipe, &stderr.pipe]
        .into_iter()
        .flatten()
    {
        rustix::io::ioctl_fionbio(pipe, true)?;
    }
    let mut pause = FIRST_PAUSE;
    loop {
        stdout.read()?;
        stderr.read()?;
        stdin.write()?;
        let mut pipes = Vec::new();
        for (pipe, flags) in [
            (&stdout.pipe, PollFlags::IN),
            (&stderr.pipe, PollFlags::IN),
            (&stdin.pipe, PollFlags::OUT),
        ] {
            pipes.extend(pipe.as_ref().map(|pipe| PollFd::new(pipe, flags)));
        }
        if pipes.is_empty() && waitid_exited_nowait(Pid::from_child(child))? {
            return Ok(true);
        }
        let Some(left) = by.remaining() else {
            return Ok(false);
        };
        wait(&mut pipes, pause.min(left))?;
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

fn file(pipe: impl Into<OwnedFd>) -> File {
    File::from(pipe.into())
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
struct Reading {
    pipe: Option<File>,
    read: Vec<u8>,
    stream: &'static str,
}

impl Reading {
    fn new(pipe: Option<File>, stream: &'static str) -> Self {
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
        // One pipeful per turn lets the other stream and the bound make progress.
        let limit = left.min(64 * 1024);
        let read = pipe.take(limit as u64).read_to_end(&mut self.read);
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

/// The child's standard input, closed once all of `input` is written.
struct Feeding<'a> {
    pipe: Option<File>,
    input: &'a [u8],
}

impl Feeding<'_> {
    /// Writes what the pipe takes, and closes it once it has taken all.
    fn write(&mut self) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(());
        };
        while !self.input.is_empty() {
            match pipe.write(self.input) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => self.input = &self.input[written..],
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
