//! What carries a session between the gateway and one container's `sandboxd`: a connection that a
//! carrier binds to that container, both ways, before the session opens
//! ([the protocol](schema::sandbox)).
//!
//! Each module is one carrier, with the gateway's half and the sandbox's half. The gateway's half
//! issues what the container is given, before its create, with a [`Pending`] that waits for the
//! container once it is created and hands the gateway its [`Carried`]. The sandbox's half hands
//! `sandboxd` its own.
//!
//! - [`socket`]: the container dials a Unix socket of its own on the gateway's host, which
//!   identifies it.
//! - [`attested`]: the container dials an address on a private network that several share, and
//!   presents an attestation that its provider checks.
//! - [`tunnel`]: the gateway dials the container through its platform's TLS tunnel, and presents a
//!   registration grant. It reaches a companion through its sandbox's relay.
//!
//! What the session says knows no carrier, and nor does the gateway.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use std::{fmt, thread};

use rustix::net::sockopt::{Timeout, set_socket_timeout};
use stdx::Deadline;

pub mod attested;
pub mod socket;
pub mod tunnel;

// How long a wait sleeps between looks at its stop, its deadline and what it waits for.
const POLL: Duration = Duration::from_millis(10);

/// The end of a connection that a carrier has bound to one container: a connected stream socket.
///
/// It is read and written through shared references, as `UnixStream` is, so that a session's
/// reader thread reads beside its writers. Where TLS carries it, its socket is the
/// [`tls::Stream`]'s, so a read that would give its end fails instead once the TLS connection has
/// ended uncleanly, saying why.
#[derive(Debug)]
pub struct Carried(Socket);

#[derive(Debug)]
enum Socket {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(tls::Stream),
}

impl Carried {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(match &self.0 {
            Socket::Unix(stream) => Socket::Unix(stream.try_clone()?),
            Socket::Tcp(stream) => Socket::Tcp(stream.try_clone()?),
            Socket::Tls(stream) => Socket::Tls(stream.try_clone()?),
        }))
    }

    /// Ends the connection both ways, for every clone, and so what carries it.
    pub fn shutdown(&self) -> io::Result<()> {
        match &self.0 {
            Socket::Unix(stream) => stream.shutdown(Shutdown::Both),
            Socket::Tcp(stream) => stream.shutdown(Shutdown::Both),
            Socket::Tls(stream) => stream.shutdown(),
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match &self.0 {
            Socket::Unix(stream) => stream.set_nonblocking(nonblocking),
            Socket::Tcp(stream) => stream.set_nonblocking(nonblocking),
            Socket::Tls(stream) => stream.set_nonblocking(nonblocking),
        }
    }

    // Lifts the bounds on its reads and writes that a carrier's exchange set (`stdx::net::Until`),
    // which the session's own would otherwise keep.
    fn unbounded(self) -> io::Result<Self> {
        set_socket_timeout(&self, Timeout::Recv, None)?;
        set_socket_timeout(&self, Timeout::Send, None)?;
        Ok(self)
    }
}

impl From<UnixStream> for Carried {
    fn from(stream: UnixStream) -> Self {
        Self(Socket::Unix(stream))
    }
}

impl From<TcpStream> for Carried {
    fn from(stream: TcpStream) -> Self {
        Self(Socket::Tcp(stream))
    }
}

impl From<tls::Stream> for Carried {
    fn from(stream: tls::Stream) -> Self {
        Self(Socket::Tls(stream))
    }
}

// Its socket, for the options of a socket, such as a bound on its reads.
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

/// The gateway's half of one container's meeting: issued with what the container is given, before
/// its create, and spent once the create has returned.
///
/// Dropping it unspent withdraws what its carrier issued for the container.
pub trait Pending: Send {
    /// Waits until the container's `sandboxd` is reached and the carrier admits the connection as
    /// the container's alone, and returns it, before the session's hello.
    ///
    /// The wait ends at `wait`'s deadline, failing with `TimedOut`, and once its owner stops it,
    /// failing with `Other`. What no later try would change, such as a certificate that the carrier
    /// doesn't trust, fails it at once.
    fn connect(self: Box<Self>, wait: Wait<'_>) -> io::Result<Carried>;
}

/// What ends a wait: its owner's deadline, by its owner's clock, and its owner's stop.
#[derive(Clone, Copy)]
pub struct Wait<'a> {
    /// The time left until the deadline, none once it has passed.
    pub left: &'a dyn Fn() -> Option<Duration>,
    /// Whether the owner has stopped the wait. The stop is final.
    pub stopped: &'a dyn Fn() -> bool,
}

impl Wait<'_> {
    // The deadline by the machine's clock at the time left now.
    fn deadline(self) -> Deadline {
        Deadline::after((self.left)().unwrap_or_default())
    }

    // Fails, saying what it awaited, once the owner has stopped the wait. Asked before each look,
    // so that a stopped wait takes no connection, even one that waits already. The stop is final,
    // so its kind is `Other`: `Interrupted` would say that a retry may succeed.
    fn unstopped(self, awaited: impl fmt::Display, expected: &str) -> io::Result<()> {
        if (self.stopped)() {
            return Err(io::Error::other(format!(
                "the meeting was stopped before {awaited}: expected {expected} before the stop"
            )));
        }
        Ok(())
    }
}

// Says `line` on standard error, as `sandboxd` says what it does. A failed write is ignored: what
// `sandboxd` prints never changes its outcome.
fn tell(line: impl fmt::Display) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// Reads from a connection made non-blocking, until `by` or the stop of `wait`'s owner, looking at
/// each every `POLL`, so that a stop ends the read within a look.
struct Polled<'a, R> {
    reader: R,
    by: Deadline,
    wait: Wait<'a>,
    // What the read awaits, and what was expected of the peer, for the stop's error to say.
    awaited: &'a dyn fmt::Display,
    expected: &'a str,
    // Kept apart from the error returned, which a reader of a frame may wrap, so that the stop is
    // told by where it came from, not by its kind.
    stop: Option<io::Error>,
}

impl<R: Read> Read for Polled<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.reader.read(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if let Err(stop) = self.wait.unstopped(self.awaited, self.expected) {
                        let kind = stop.kind();
                        self.stop = Some(stop);
                        return Err(kind.into());
                    }
                    if self.by.remaining().is_none() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    thread::sleep(POLL);
                }
                read => return read,
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    stdx::unpoisoned(mutex.lock())
}

fn context(what: impl fmt::Display, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}
