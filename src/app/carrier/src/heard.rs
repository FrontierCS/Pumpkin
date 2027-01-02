use std::io::{self, Read};
use std::time::Duration;

use schema::sandbox::ALIVE_EVERY;
use stdx::net::Socket;
use stdx::time::{self, Clock};

const MISSED: u32 = 5;

/// Reads a session's connection, and fails with [`io::ErrorKind::TimedOut`] once that is dead.
///
/// It is if no byte has come while this waited through `MISSED` spans of [`ALIVE_EVERY`]. Time that
/// its consumer takes doesn't count.
pub struct Heard<'a, S: ?Sized, C> {
    pub connection: &'a S,
    pub clock: &'a C,
}

impl<S: Socket + ?Sized, C: Clock> Read for Heard<'_, S, C> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A machine that froze finds its time over as it goes on, before what came meanwhile is
        // here. So it counts spans, and the one in which it froze is only one.
        let mut missed = 0;
        let mut by = self.clock.now() + ALIVE_EVERY;
        loop {
            match self.connection.try_read(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                read => return read,
            }
            if let Some(left) = time::left(self.clock, by) {
                let wait = self.clock.look().map_or(left, |look| left.min(look));
                stdx::net::wait_readable(self.connection, wait)?;
                continue;
            }
            missed += 1;
            if missed == MISSED {
                return Err(dead());
            }
            by = self.clock.now() + ALIVE_EVERY;
        }
    }
}

fn dead() -> io::Error {
    let silent: Duration = ALIVE_EVERY * MISSED;
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "nothing came over its connection for {} s, though the other end writes at least every \
             {} s: that end froze, or the way to it is cut",
            silent.as_secs(),
            ALIVE_EVERY.as_secs()
        ),
    )
}
