//! Carriers that bind a connection to one container before the session opens.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;

pub mod attested;
pub mod socket;
pub mod tunnel;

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

fn tell(line: impl fmt::Display) {
    let _ = writeln!(io::stderr(), "{line}");
}

fn context(what: impl fmt::Display, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}
