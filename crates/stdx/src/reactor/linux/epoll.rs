use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use rustix::buffer::spare_capacity;
use rustix::event::Timespec;
use rustix::event::epoll::{self, EventData, EventFlags};
use rustix::io::Errno;

use super::{BATCH, Interest};

// Before epoll_pwait2, the timeout is a signed number of milliseconds.
const MAX_WAIT: Duration = Duration::from_millis(i32::MAX as u64);

impl Interest {
    fn flags(self) -> EventFlags {
        match self {
            Self::Read => EventFlags::IN,
            Self::Write => EventFlags::OUT,
            Self::Both => EventFlags::IN | EventFlags::OUT,
        }
    }
}

pub(super) struct Epoll {
    fd: OwnedFd,
    events: Vec<epoll::Event>,
}

impl Epoll {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            fd: epoll::create(epoll::CreateFlags::CLOEXEC)?,
            events: Vec::with_capacity(BATCH as usize),
        })
    }

    pub(super) fn add(&mut self, fd: &impl AsFd, token: u64, interest: Interest) -> io::Result<()> {
        epoll::add(&self.fd, fd, EventData::new_u64(token), interest.flags()).map_err(Into::into)
    }

    pub(super) fn modify(
        &mut self,
        fd: &impl AsFd,
        token: u64,
        interest: Interest,
    ) -> io::Result<()> {
        epoll::modify(&self.fd, fd, EventData::new_u64(token), interest.flags()).map_err(Into::into)
    }

    pub(super) fn remove(&mut self, fd: &impl AsFd) -> io::Result<()> {
        epoll::delete(&self.fd, fd).map_err(Into::into)
    }

    pub(super) fn wait(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        let wait = Timespec::try_from(timeout.min(MAX_WAIT)).map_err(io::Error::other)?;
        match epoll::wait(&self.fd, spare_capacity(&mut self.events), Some(&wait)) {
            Ok(_) | Err(Errno::INTR) => Ok(self
                .events
                .drain(..)
                .map(|event| event.data.u64())
                .collect()),
            Err(error) => Err(error.into()),
        }
    }
}
