//! Level-triggered readiness.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use rustix::buffer::spare_capacity;
use rustix::event::Timespec;
use rustix::event::epoll::{self, EventData, EventFlags};
use rustix::io::Errno;

const BATCH: usize = 256;

// Before epoll_pwait2, the timeout is a signed number of milliseconds.
const MAX_WAIT: Duration = Duration::from_millis(i32::MAX as u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    Read,
    Write,
    Both,
}

impl Interest {
    fn flags(self) -> EventFlags {
        match self {
            Self::Read => EventFlags::IN,
            Self::Write => EventFlags::OUT,
            Self::Both => EventFlags::IN | EventFlags::OUT,
        }
    }
}

/// Keeps each source alive through deregistration.
///
/// A source must refer to the same descriptor throughout its registration.
/// Finish processing a returned batch before reusing any of its tokens.
pub struct Poll<S> {
    epoll: OwnedFd,
    events: Vec<epoll::Event>,
    sources: BTreeMap<u64, S>,
}

impl<S: AsFd> Poll<S> {
    pub fn try_new() -> io::Result<Self> {
        Ok(Self {
            epoll: epoll::create(epoll::CreateFlags::CLOEXEC)?,
            events: Vec::with_capacity(BATCH),
            sources: BTreeMap::new(),
        })
    }

    pub fn add(&mut self, token: u64, source: S, interest: Interest) -> io::Result<()> {
        let Entry::Vacant(entry) = self.sources.entry(token) else {
            return Err(ErrorKind::AlreadyExists.into());
        };
        epoll::add(
            &self.epoll,
            &source,
            EventData::new_u64(token),
            interest.flags(),
        )?;
        entry.insert(source);
        Ok(())
    }

    pub fn get(&self, token: u64) -> Option<&S> {
        self.sources.get(&token)
    }

    pub fn interest(&mut self, token: u64, interest: Interest) -> io::Result<()> {
        let source = self.sources.get(&token).ok_or(ErrorKind::NotFound)?;
        epoll::modify(
            &self.epoll,
            source,
            EventData::new_u64(token),
            interest.flags(),
        )?;
        Ok(())
    }

    pub fn remove(&mut self, token: u64) -> io::Result<Option<S>> {
        let Entry::Occupied(entry) = self.sources.entry(token) else {
            return Ok(None);
        };
        epoll::delete(&self.epoll, entry.get())?;
        Ok(Some(entry.remove()))
    }

    /// Returns tokens to try, including on error or hangup. They can recur
    /// while ready. An empty batch can arrive early, so recheck deadlines.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        let wait = Timespec::try_from(timeout.min(MAX_WAIT)).map_err(io::Error::other)?;
        match epoll::wait(&self.epoll, spare_capacity(&mut self.events), Some(&wait)) {
            Ok(_) | Err(Errno::INTR) => Ok(self
                .events
                .drain(..)
                .map(|event| event.data.u64())
                .collect()),
            Err(error) => Err(error.into()),
        }
    }
}
