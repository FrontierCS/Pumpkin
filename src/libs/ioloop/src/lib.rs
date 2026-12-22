//! Completion I/O on one thread.
//!
//! A program submits each operation to an [`Io`] with a tag of its own, and [`Io::wait`] hands
//! back the completion with that tag. Code that is generic over [`Io`] opens, reads and waits for
//! nothing by itself, so whatever implements the trait decides the order, the time and the
//! failures that the code sees.

use std::io;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::time::Instant;

use rustix::process::Pid;

mod backend;
mod epoll;
mod ops;
pub mod sim;
mod uring;

pub use epoll::Epoll;
pub use ops::{Fd, Handle, Op};
pub use uring::Uring;

/// Performs operations and hands back how each completed.
///
/// Each operation completes exactly once and hands back its buffer. It is pending until
/// [`wait`](Self::wait) hands back its completion, which never happens inside the call that submits
/// it. Only timeouts complete in a set order, that of their times.
///
/// [`wait`](Self::wait) works in turns. Each looks at every pending operation, then hands back
/// what had completed by then. So an operation that is always ready can't keep another waiting.
pub trait Io {
    /// What the program knows an operation by.
    type Tag;
    /// Something open to read, write or accept from. It closes once its last clone is dropped and
    /// no operation uses it.
    type Fd: Clone;

    /// The time by the clock that [`timeout`](Self::timeout) goes by.
    fn now(&self) -> Instant;

    /// Waits until `fd` holds something, and appends it to `buffer`, up to its capacity. Reading 0
    /// bytes says that nothing more will come.
    ///
    /// # Panics
    ///
    /// Panics if `buffer` has no spare capacity, or if another read or accept of `fd` is pending.
    fn read(&mut self, tag: Self::Tag, fd: &Self::Fd, buffer: Vec<u8>) -> Op;

    /// Waits until `fd` takes some of `buffer` from `from` on, and says how much it took.
    ///
    /// # Panics
    ///
    /// Panics if `from` is past the end of `buffer`, or if another write of `fd` is pending.
    fn write(&mut self, tag: Self::Tag, fd: &Self::Fd, buffer: Vec<u8>, from: usize) -> Op;

    /// Waits until someone connects to `listener`.
    ///
    /// # Panics
    ///
    /// Panics if another accept of `listener` is pending.
    fn accept(&mut self, tag: Self::Tag, listener: &Self::Fd) -> Op;

    /// Connects to `address` over TCP.
    fn connect(&mut self, tag: Self::Tag, address: SocketAddr) -> Op;

    /// Waits until the clock reads `at`.
    fn timeout(&mut self, tag: Self::Tag, at: Instant) -> Op;

    /// Waits until `child`, an unreaped child of this process, has exited. It leaves the child
    /// unreaped, so that its ID still names it and the process group that it may lead.
    fn exited(&mut self, tag: Self::Tag, child: Pid) -> Op;

    /// Asks for `op` to end early. It still completes once: with what it had done by then, or else
    /// with the error `ECANCELED`. Nothing happens if it has completed.
    fn cancel(&mut self, op: Op);

    /// The next completion, once there is one. `None` if no operation is pending.
    fn wait(&mut self) -> Option<(Self::Tag, Done<Self::Fd>)>;
}

/// How an operation of an [`Io`] completed.
#[derive(Debug)]
pub enum Done<F> {
    Read {
        buffer: Vec<u8>,
        result: io::Result<usize>,
    },
    Wrote {
        buffer: Vec<u8>,
        result: io::Result<usize>,
    },
    Accepted(io::Result<F>),
    Connected(io::Result<F>),
    Timeout(io::Result<()>),
    Exited(io::Result<()>),
}

/// Performs operations on the descriptors of this process.
pub trait Machine: Io<Fd = Fd> + Sized {
    fn new() -> io::Result<Self>;

    /// Takes over a pipe or a socket that something else opened.
    ///
    /// This may change whether the open file blocks, which every descriptor of that file shares.
    /// So give it only one that no other process uses, such as this process's end of a pipe.
    fn adopt(&mut self, fd: OwnedFd) -> io::Result<Fd>;
}
