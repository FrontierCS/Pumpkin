use std::io::{self, Write};
use std::time::Duration;

use carrier::Carried;
use stdx::time::{self, Clock};

use crate::Shared;

pub struct Bound<'a, C> {
    pub clock: &'a C,
    pub by: Duration,
}

impl<C> Clone for Bound<'_, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C> Copy for Bound<'_, C> {}

impl<C: Clock> Bound<'_, C> {
    pub fn left(self) -> Option<Duration> {
        time::left(self.clock, self.by)
    }

    // Recheck the clock at least as often as the clock requests.
    pub fn wait(self) -> Option<Duration> {
        let left = self.left()?;
        Some(self.clock.look().map_or(left, |look| left.min(look)))
    }
}

impl Shared {
    // Ends the session for a request that its deadline passed without an answer.
    pub fn unanswered(&self) -> io::Error {
        self.timed_out(
            "the sandbox didn't answer before the request's deadline: expected its answer while \
             the deadline lasts"
                .to_owned(),
        )
    }
}

// Writes to a connection until `by`, after which every write fails as timed out.
pub struct Until<'a, C> {
    pub connection: &'a Carried,
    pub by: Bound<'a, C>,
}

impl<C: Clock> Write for Until<'_, C> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let Some(wait) = self.by.wait() else {
                return Err(io::ErrorKind::TimedOut.into());
            };
            match stdx::net::Socket::try_write(self.connection, buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    stdx::net::wait_writable(self.connection, wait)?;
                }
                written => return written,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
