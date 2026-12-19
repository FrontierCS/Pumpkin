//! A request's deadline as a time on its clock, which every wait of a session reads as it goes.

use std::io::{self, Write};
use std::time::Duration;

use carrier::Carried;
use stdx::time::{self, Clock};

use crate::{ModelResponse, Session, Shared};

// The deadline `by`, a time on `clock`.
pub(crate) struct Bound<'a, C> {
    pub(crate) clock: &'a C,
    pub(crate) by: Duration,
}

impl<C> Clone for Bound<'_, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C> Copy for Bound<'_, C> {}

impl<C: Clock> Bound<'_, C> {
    // The time left, none once it has passed.
    pub(crate) fn left(self) -> Option<Duration> {
        time::left(self.clock, self.by)
    }

    // How long one wait may block before it reads the clock again: the time left, at most the
    // clock's look, none once the deadline has passed.
    pub(crate) fn wait(self) -> Option<Duration> {
        let left = self.left()?;
        Some(self.clock.look().map_or(left, |look| left.min(look)))
    }
}

impl<C> Session<C> {
    pub(crate) fn by(&self, by: Duration) -> Bound<'_, C> {
        Bound {
            clock: &self.clock,
            by,
        }
    }
}

impl<C: Clock> ModelResponse<C> {
    pub(crate) fn by(&self) -> Bound<'_, C> {
        Bound {
            clock: &self.clock,
            by: self.by,
        }
    }
}

impl Shared {
    // Ends the session for a request that its deadline passed without an answer.
    pub(crate) fn unanswered(&self) -> io::Error {
        self.timed_out(
            "the sandbox didn't answer before the request's deadline: expected its answer while \
             the deadline lasts"
                .to_owned(),
        )
    }
}

// Writes to a connection until `by`, after which every write fails as timed out.
pub(crate) struct Until<'a, C> {
    pub(crate) connection: &'a Carried,
    pub(crate) by: Bound<'a, C>,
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
