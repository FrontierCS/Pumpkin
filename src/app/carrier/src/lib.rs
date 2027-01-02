//! Carriers that bind a connection to one container before the session opens.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

mod connected;
mod heard;
mod socket;

pub use heard::Heard;
pub use socket::{Sockets, dial as dial_socket};

const POLL: Duration = Duration::from_millis(10);

/// A connection bound to one container; supports concurrent `Read` and `Write` via `&Carried`.
#[derive(Debug)]
pub struct Carried(UnixStream);

impl Carried {
    /// Ends the connection both ways.
    pub fn shutdown(&self) -> io::Result<()> {
        self.0.shutdown(Shutdown::Both)
    }

    /// Reads from the connection while `next_wait` yields a poll interval and `stopped` is false.
    pub fn read_until<T>(
        &self,
        mut next_wait: impl FnMut() -> Option<Duration>,
        mut stopped: impl FnMut() -> bool,
        read: impl FnOnce(&mut ReadUntil<'_>) -> io::Result<T>,
    ) -> ReadOutcome<T> {
        let mut reader = ReadUntil {
            carried: self,
            next_wait: &mut next_wait,
            stopped: &mut stopped,
            was_stopped: false,
        };
        let result = read(&mut reader);
        if reader.was_stopped {
            ReadOutcome::Stopped
        } else {
            ReadOutcome::Done(result)
        }
    }
}

/// Result of a cancellable read on a [`Carried`] connection.
#[derive(Debug)]
pub enum ReadOutcome<T> {
    Done(io::Result<T>),
    Stopped,
}

/// Reader scoped to [`Carried::read_until`] that polls for readiness without mutating the socket.
pub struct ReadUntil<'a> {
    carried: &'a Carried,
    next_wait: &'a mut dyn FnMut() -> Option<Duration>,
    stopped: &'a mut dyn FnMut() -> bool,
    was_stopped: bool,
}

impl Read for ReadUntil<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if (self.stopped)() {
                self.was_stopped = true;
                // Break out of `read_exact` (which retries `Interrupted`). `Carried::read_until`
                // translates `was_stopped` into `ReadOutcome::Stopped`.
                return Err(io::ErrorKind::Other.into());
            }
            let Some(wait) = (self.next_wait)() else {
                return Err(io::ErrorKind::TimedOut.into());
            };
            match stdx::net::Socket::try_read(self.carried, buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    stdx::net::wait_readable(self.carried, wait)?;
                }
                read => return read,
            }
        }
    }
}

impl AsFd for Carried {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl stdx::net::Socket for Carried {
    fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }
}

impl Read for &Carried {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Write for &Carried {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.0).flush()
    }
}

impl Read for Carried {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for Carried {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

/// The gateway's half of one container's meeting. Dropping it unspent withdraws the registration.
#[derive(Debug)]
pub struct Pending(PendingKind);

#[derive(Debug)]
enum PendingKind {
    Connected(UnixStream),
    Socket(socket::SocketListener),
}

impl Pending {
    pub fn connected(stream: UnixStream) -> Self {
        Self(PendingKind::Connected(stream))
    }

    fn socket(listener: socket::SocketListener) -> Self {
        Self(PendingKind::Socket(listener))
    }

    /// Waits until the container's `sandboxd` is reached and admitted, before the session's hello.
    ///
    /// Fails with `TimedOut` at `wait`'s deadline, `Other` once stopped, or immediately on a
    /// non-retryable failure.
    pub fn connect(self, wait: Wait<'_>) -> io::Result<Carried> {
        match self.0 {
            PendingKind::Connected(stream) => connected::met(stream, wait),
            PendingKind::Socket(listener) => listener.connect(wait),
        }
    }
}

/// Deadline and cancellation callbacks for a [`Pending::connect`] wait.
#[derive(Clone, Copy)]
pub struct Wait<'a> {
    pub left: &'a dyn Fn() -> Option<Duration>,
    pub stopped: &'a dyn Fn() -> bool,
}

impl Wait<'_> {
    // Use `Other`, not `Interrupted`, because a stop is final and non-retryable.
    fn unstopped(self, awaited: impl fmt::Display, expected: &str) -> io::Result<()> {
        if (self.stopped)() {
            return Err(stop_error(awaited, expected));
        }
        Ok(())
    }
}

fn stop_error(awaited: impl fmt::Display, expected: &str) -> io::Error {
    io::Error::other(format!(
        "the meeting was stopped before {awaited}: expected {expected} before the stop"
    ))
}

fn context(what: impl fmt::Display, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}
