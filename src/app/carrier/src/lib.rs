//! Carriers that bind a connection to one container before the session opens.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use stdx::Deadline;

mod attested;
mod connected;
mod socket;
mod tunnel;

pub use attested::{GatewayAddress, Listener, Unattested, dial as dial_attested};
pub use socket::{Sockets, dial as dial_socket};
pub use tunnel::{Dialer, Unreached, listen, relay};

const POLL: Duration = Duration::from_millis(10);

/// A connection bound to one container; supports concurrent `Read` and `Write` via `&Carried`.
#[derive(Debug)]
pub struct Carried(Socket);

#[derive(Debug)]
enum Socket {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(tls::Stream),
}

impl Carried {
    fn unix(stream: UnixStream) -> Self {
        Self(Socket::Unix(stream))
    }

    fn tcp(stream: TcpStream) -> Self {
        Self(Socket::Tcp(stream))
    }

    fn tls(stream: tls::Stream) -> Self {
        Self(Socket::Tls(stream))
    }

    /// Ends the connection both ways.
    pub fn shutdown(&self) -> io::Result<()> {
        match &self.0 {
            Socket::Unix(stream) => stream.shutdown(Shutdown::Both),
            Socket::Tcp(stream) => stream.shutdown(Shutdown::Both),
            Socket::Tls(stream) => stream.shutdown(),
        }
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
        match &self.0 {
            Socket::Unix(stream) => stream.as_fd(),
            Socket::Tcp(stream) => stream.as_fd(),
            Socket::Tls(stream) => stream.as_fd(),
        }
    }
}

impl stdx::net::Socket for Carried {
    fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            Socket::Unix(stream) => stream.try_read(buf),
            Socket::Tcp(stream) => stream.try_read(buf),
            Socket::Tls(stream) => stream.try_read(buf),
        }
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        match &self.0 {
            Socket::Unix(stream) => stream.try_write(buf),
            Socket::Tcp(stream) => stream.try_write(buf),
            Socket::Tls(stream) => stream.try_write(buf),
        }
    }
}

impl Read for &Carried {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            Socket::Unix(stream) => (&mut &*stream).read(buf),
            Socket::Tcp(stream) => (&mut &*stream).read(buf),
            Socket::Tls(stream) => (&mut &*stream).read(buf),
        }
    }
}

impl Write for &Carried {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.0 {
            Socket::Unix(stream) => (&mut &*stream).write(buf),
            Socket::Tcp(stream) => (&mut &*stream).write(buf),
            Socket::Tls(stream) => (&mut &*stream).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &self.0 {
            Socket::Unix(stream) => (&mut &*stream).flush(),
            Socket::Tcp(stream) => (&mut &*stream).flush(),
            Socket::Tls(stream) => (&mut &*stream).flush(),
        }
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
    Attested(attested::Awaiting),
    Tunnel(tunnel::Dialed),
}

impl Pending {
    pub fn connected(stream: UnixStream) -> Self {
        Self(PendingKind::Connected(stream))
    }

    fn socket(listener: socket::SocketListener) -> Self {
        Self(PendingKind::Socket(listener))
    }

    fn attested(awaiting: attested::Awaiting) -> Self {
        Self(PendingKind::Attested(awaiting))
    }

    fn tunnel(dialed: tunnel::Dialed) -> Self {
        Self(PendingKind::Tunnel(dialed))
    }

    /// Waits until the container's `sandboxd` is reached and admitted, before the session's hello.
    ///
    /// Fails with `TimedOut` at `wait`'s deadline, `Other` once stopped, or immediately on a
    /// non-retryable failure (e.g. an untrusted certificate).
    pub fn connect(self, wait: Wait<'_>) -> io::Result<Carried> {
        match self.0 {
            PendingKind::Connected(stream) => connected::met(stream, wait),
            PendingKind::Socket(listener) => listener.connect(wait),
            PendingKind::Attested(awaiting) => awaiting.connect(wait),
            PendingKind::Tunnel(dialed) => dialed.connect(wait),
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
    fn deadline(self) -> Deadline {
        Deadline::after((self.left)().unwrap_or_default())
    }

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

fn tell(line: impl fmt::Display) {
    let _ = writeln!(io::stderr(), "{line}");
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    stdx::unpoisoned(mutex.lock())
}

fn context(what: impl fmt::Display, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}
