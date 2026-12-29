use std::io;
use std::os::unix::net::UnixStream;

use rustix::net::RecvFlags;
use stdx::terminal::Text;

use crate::{Carried, POLL, Wait, context};

const QUOTED_BYTES: usize = 1024;

pub fn met(stream: UnixStream, wait: Wait<'_>) -> io::Result<Carried> {
    let awaited = "its container's `sandboxd` wrote to its connection";
    loop {
        wait.unstopped(awaited, "it to write there")?;
        let Some(left) = (wait.left)() else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "its container's `sandboxd` wrote nothing by the deadline",
            ));
        };
        stdx::net::wait_readable(&stream, left.min(POLL))?;
        let mut first = [0; QUOTED_BYTES];
        let flags = RecvFlags::PEEK | RecvFlags::DONTWAIT;
        let read = match rustix::net::recv(&stream, &mut first[..], flags) {
            Ok((read, _)) => read,
            Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(context("reading its connection failed", &error.into())),
        };
        let first = &first[..read];
        // A frame begins with a length of four bytes, whose first is 0, as it is under 16 MiB, and
        // no text begins with a 0.
        if matches!(first, [] | [0, ..]) {
            return Ok(Carried::unix(stream));
        }
        let said = String::from_utf8_lossy(first);
        let said = Text::line(said.trim());
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("its connection brought no session, but: {said}"),
        ));
    }
}
