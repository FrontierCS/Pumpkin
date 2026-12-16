use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::net::TcpStream;
use std::ops::Range;
use std::os::fd::{AsFd, BorrowedFd};
use std::rc::Rc;
use std::time::Duration;

use stdx::net::Socket as _;
use stdx::reactor::{self, Interest};
use tls::streams::Watch;

use super::SocketListener;
use crate::Carried;

/// A listener and the stream it accepts share a session ID below
/// [`Self::EXTERNAL`]. Retire it on close, since a batch can still contain it.
pub struct Poll {
    sources: reactor::Poll<Source>,
    paused: BTreeMap<u64, Carried>,
}

enum Source {
    Listening(SocketListener),
    Connected(Carried),
    Watch(Rc<dyn AsFd>),
}

impl AsFd for Source {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Listening(listener) => listener.as_fd(),
            Self::Connected(stream) => stream.as_fd(),
            Self::Watch(fd) => fd.as_fd(),
        }
    }
}

impl Poll {
    const FIRST_WAKE: u64 = u64::MAX - 1;
    pub(crate) const FIRST_PRIVATE: u64 = 1 << 63;

    /// IDs for [`Watch::observe`], between sessions and private presentations.
    pub const EXTERNAL: Range<u64> = (1 << 62)..Self::FIRST_PRIVATE;

    pub fn new() -> io::Result<Self> {
        Ok(Self {
            sources: reactor::Poll::epoll()?,
            paused: BTreeMap::new(),
        })
    }

    pub fn ring() -> io::Result<Self> {
        Ok(Self {
            sources: reactor::Poll::ring()?,
            paused: BTreeMap::new(),
        })
    }

    /// Reserve the two highest IDs for wakeups. A private descriptor lets the
    /// poller rearm its watch after the borrow ends.
    pub fn watch(&mut self, id: u64, fd: &impl AsFd) -> io::Result<()> {
        if id < Self::FIRST_WAKE {
            return Err(ErrorKind::InvalidInput.into());
        }
        let fd = Rc::new(fd.as_fd().try_clone_to_owned()?);
        self.sources.add(id, Source::Watch(fd), Interest::Read)
    }

    pub(crate) fn presentation(
        &mut self,
        id: u64,
        fd: Rc<dyn AsFd>,
        interest: Interest,
    ) -> io::Result<()> {
        if !(Self::FIRST_PRIVATE..Self::FIRST_WAKE).contains(&id) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.sources.add(id, Source::Watch(fd), interest)
    }

    pub fn listen(&mut self, id: u64, listener: SocketListener) -> io::Result<()> {
        self.session(id, Source::Listening(listener))
    }

    pub fn connect(&mut self, id: u64, stream: TcpStream) -> io::Result<()> {
        self.session(id, Source::Connected(Carried::tcp(stream)))
    }

    fn session(&mut self, id: u64, source: Source) -> io::Result<()> {
        if id >= Self::EXTERNAL.start {
            return Err(ErrorKind::InvalidInput.into());
        }
        if self.paused.contains_key(&id) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        self.sources.add(id, source, Interest::Read)
    }

    /// Returns IDs to try for I/O. A ready descriptor can appear again on later
    /// waits even if the caller did no I/O. An empty batch can arrive before
    /// the timeout expires, so recheck the deadline after each wait.
    ///
    /// # Errors
    ///
    /// Discard this poller after any error. The kernel may have received only
    /// part of a batch.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        self.sources.wait(timeout)
    }

    pub fn accept(&mut self, id: u64) -> io::Result<()> {
        let Source::Listening(listener) = self.sources.get(id).ok_or(ErrorKind::NotFound)? else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let accepted = match listener.accept() {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                return Err(e);
            }
            result => result,
        };
        self.sources.remove(id)?;
        let stream = accepted?;
        self.session(id, Source::Connected(Carried::unix(stream)))
    }

    /// Suspend wakeups until the next interest change. The poller keeps
    /// ownership so closing the session also closes a paused connection.
    pub fn pause(&mut self, id: u64) -> io::Result<()> {
        if !self.paused.contains_key(&id) {
            let stream = self.take_stream(id)?.ok_or(ErrorKind::NotConnected)?;
            self.paused.insert(id, stream);
        }
        Ok(())
    }

    /// Stop polling a connected session without closing it. A failed
    /// admission may have left no stream to detach.
    pub fn detach(&mut self, id: u64) -> io::Result<Option<Carried>> {
        match self.paused.remove(&id) {
            Some(stream) => Ok(Some(stream)),
            None => self.take_stream(id),
        }
    }

    fn take_stream(&mut self, id: u64) -> io::Result<Option<Carried>> {
        if !matches!(self.sources.get(id), Some(Source::Connected(_))) {
            return Ok(None);
        }
        let Some(Source::Connected(stream)) = self.sources.remove(id)? else {
            unreachable!("the session was connected at removal");
        };
        Ok(Some(stream))
    }

    pub fn read(&self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.stream(id)?.try_read(buf)
    }

    pub fn write(&self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        self.stream(id)?.try_write(bytes)
    }

    fn stream(&self, id: u64) -> io::Result<&Carried> {
        match self.sources.get(id) {
            Some(Source::Connected(stream)) => Ok(stream),
            Some(Source::Listening(_) | Source::Watch(_)) => Err(ErrorKind::NotConnected.into()),
            None => self
                .paused
                .get(&id)
                .ok_or_else(|| ErrorKind::NotFound.into()),
        }
    }
}

impl Watch for Poll {
    fn observe(&mut self, id: u64, fd: Rc<dyn AsFd>, interest: Interest) -> io::Result<()> {
        if !Self::EXTERNAL.contains(&id) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.sources.add(id, Source::Watch(fd), interest)
    }

    fn interest(&mut self, id: u64, interest: Interest) -> io::Result<()> {
        if !Self::EXTERNAL.contains(&id) {
            if let Some(stream) = self.paused.remove(&id) {
                return self.sources.add(id, Source::Connected(stream), interest);
            }
            self.stream(id)?;
        }
        self.sources.interest(id, interest)
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        if self.paused.remove(&id).is_none() {
            self.sources.remove(id)?;
        }
        Ok(())
    }
}
