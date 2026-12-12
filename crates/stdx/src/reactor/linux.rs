use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::time::Duration;

use epoll::Epoll;
use ring::Ring;

use super::Interest;

mod epoll;
mod ring;

const BATCH: u32 = 256;

/// Keeps each source alive through deregistration.
///
/// A source must refer to the same descriptor throughout its registration.
/// Finish processing a returned batch before reusing any of its tokens.
pub struct Poll<S> {
    driver: Driver,
    sources: BTreeMap<u64, S>,
}

enum Driver {
    Epoll(Epoll),
    Ring(Box<Ring>),
}

impl<S: AsFd> Poll<S> {
    pub fn epoll() -> io::Result<Self> {
        Ok(Self {
            driver: Driver::Epoll(Epoll::new()?),
            sources: BTreeMap::new(),
        })
    }

    pub fn ring() -> io::Result<Self> {
        Ok(Self {
            driver: Driver::Ring(Box::new(Ring::new()?)),
            sources: BTreeMap::new(),
        })
    }

    pub fn add(&mut self, token: u64, source: S, interest: Interest) -> io::Result<()> {
        let Entry::Vacant(entry) = self.sources.entry(token) else {
            return Err(ErrorKind::AlreadyExists.into());
        };
        match &mut self.driver {
            Driver::Epoll(epoll) => epoll.add(&source, token, interest)?,
            Driver::Ring(ring) => ring.arm(token, interest)?,
        }
        entry.insert(source);
        Ok(())
    }

    pub fn get(&self, token: u64) -> Option<&S> {
        self.sources.get(&token)
    }

    pub fn interest(&mut self, token: u64, interest: Interest) -> io::Result<()> {
        let source = self.sources.get(&token).ok_or(ErrorKind::NotFound)?;
        match &mut self.driver {
            Driver::Epoll(epoll) => epoll.modify(source, token, interest),
            Driver::Ring(ring) => ring.arm(token, interest),
        }
    }

    pub fn remove(&mut self, token: u64) -> io::Result<Option<S>> {
        let Entry::Occupied(entry) = self.sources.entry(token) else {
            return Ok(None);
        };
        match &mut self.driver {
            Driver::Epoll(epoll) => epoll.remove(entry.get())?,
            Driver::Ring(ring) => ring.remove(token)?,
        }
        Ok(Some(entry.remove()))
    }

    /// Returns tokens to try, including on error or hangup. They can recur
    /// while ready. An empty batch can arrive early, so recheck deadlines.
    ///
    /// # Errors
    ///
    /// Discard this poller after a wait fails. The kernel may have received
    /// only part of a batch.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        match &mut self.driver {
            Driver::Epoll(epoll) => epoll.wait(timeout),
            Driver::Ring(ring) => ring.wait(&self.sources, timeout),
        }
    }
}
