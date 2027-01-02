//! Sockets, as Pumpkin's programs use them.
//!
//! [`Until`] bounds reads and writes by one deadline. [`accept_each`] takes connections for as long
//! as the process lasts.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::net::{self, RecvFlags, SendFlags};

use crate::Deadline;

pub mod dns;

/// A connected stream socket that supports per-call non-blocking I/O without mutating socket state.
pub trait Socket: AsFd {
    /// Reads available bytes without blocking, returning `WouldBlock` when none are ready.
    fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (read, _) = net::recv(self.as_fd(), buf, RecvFlags::DONTWAIT)?;
        Ok(read)
    }

    /// Writes bytes without blocking, returning `WouldBlock` when the send buffer is full.
    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        Ok(net::send(
            self.as_fd(),
            buf,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        )?)
    }
}

impl Socket for TcpStream {}
impl Socket for UnixStream {}

/// Waits up to `wait` for `socket` to become readable (or hit an error or hangup).
pub fn wait_readable(socket: &(impl AsFd + ?Sized), wait: Duration) -> io::Result<()> {
    wait_ready(socket, PollFlags::IN, wait).map(drop)
}

/// Waits up to `wait` for `socket` to become writable (or hit an error or hangup).
pub fn wait_writable(socket: &(impl AsFd + ?Sized), wait: Duration) -> io::Result<()> {
    wait_ready(socket, PollFlags::OUT, wait).map(drop)
}

pub fn is_writable(socket: &(impl AsFd + ?Sized)) -> io::Result<bool> {
    wait_ready(socket, PollFlags::OUT, Duration::ZERO)
}

fn wait_ready(
    socket: &(impl AsFd + ?Sized),
    events: PollFlags,
    wait: Duration,
) -> io::Result<bool> {
    let timeout = Timespec::try_from(wait).ok();
    let fd = socket.as_fd();
    let mut fds = [PollFd::new(&fd, events)];
    match event::poll(&mut fds, timeout.as_ref()) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Reads and writes on socket `S`, each bounded by one deadline, without mutating socket options
/// or blocking mode.
#[derive(Debug)]
pub struct Until<'a, S: ?Sized> {
    stream: &'a S,
    by: Deadline,
}

impl<'a, S: ?Sized> Until<'a, S> {
    pub fn new(stream: &'a S, by: Deadline) -> Self {
        Self { stream, by }
    }
}

impl<S: Socket + ?Sized> Read for Until<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let left = self.by.remaining().ok_or(io::ErrorKind::TimedOut)?;
            match self.stream.try_read(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_ready(self.stream, PollFlags::IN, left)?;
                }
                read => return read,
            }
        }
    }
}

impl<S: Socket + ?Sized> Write for Until<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let left = self.by.remaining().ok_or(io::ErrorKind::TimedOut)?;
            match self.stream.try_write(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_ready(self.stream, PollFlags::OUT, left)?;
                }
                written => return written,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// A failed accept is tried again after a wait. The wait doubles from `FIRST_WAIT` up to
// `LAST_WAIT`, and starts over once an accept succeeds, as Go's `net/http` server waits:
// https://github.com/golang/go/blob/46b62495e1bf4d56e0313320772ae588d9119aed/src/net/http/server.go#L3705-L3736
// An accept fails while the process has no descriptor to spare, until a connection ends. The wait
// keeps the listener from spinning meanwhile. `LAST_WAIT` bounds how long a freed descriptor waits.
const FIRST_WAIT: Duration = Duration::from_millis(5);
const LAST_WAIT: Duration = Duration::from_secs(1);

/// Hands each connection that `accept` takes to `take`, for as long as the process lasts. After
/// `accept` fails, whatever its error, it waits before it tries again.
pub fn accept_each<C>(mut accept: impl FnMut() -> io::Result<C>, mut take: impl FnMut(C)) -> ! {
    let mut waited = None;
    loop {
        let Ok(connection) = accept() else {
            let wait = waited.map_or(FIRST_WAIT, |last: Duration| (last * 2).min(LAST_WAIT));
            thread::sleep(wait);
            waited = Some(wait);
            continue;
        };
        waited = None;
        take(connection);
    }
}

/// Starts a nonblocking TCP connection. Wait for writability and check
/// [`TcpStream::take_error`] before using it.
pub fn connect(address: std::net::SocketAddr) -> io::Result<TcpStream> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType};

    let family = if address.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    let socket = net::socket_with(
        family,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    match net::connect(&socket, &address) {
        Ok(()) | Err(Errno::INPROGRESS) => Ok(TcpStream::from(socket)),
        Err(error) => Err(error.into()),
    }
}

/// Connects to the Unix socket at `path` without waiting for space on its accept queue: a full
/// queue fails with [`io::ErrorKind::WouldBlock`]. The stream is nonblocking.
pub fn connect_unix(path: &std::path::Path) -> io::Result<UnixStream> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    let address = SocketAddrUnix::new(path)?;
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    net::connect(&socket, &address)?;
    Ok(UnixStream::from(socket))
}
