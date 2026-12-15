//! Retry busy functions until admitted, then wait locally for the job to finish.

use std::os::unix::net::UnixStream;
use std::{io, thread};

use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use sandboxd::control::Control;
use sandboxd::control::wait::{Failure, Wait};
use schema::sandbox::CONTROL_SOCKET;
use schema::sandbox::op::OpReply;
use stdx::Deadline;
use stdx::net::Until;

use super::exchange;

pub(super) fn call(call: &Control, body: &[u8], by: Deadline) -> Result<OpReply, (u8, String)> {
    let mut wait = Wait::Call;
    loop {
        let reply = match wait {
            Wait::Call => request(call, body, by),
            Wait::Retry(delay) => {
                if let Some(left) = by.remaining() {
                    thread::sleep(left.min(delay));
                }
                if by.remaining().is_none() {
                    return Err(wait.failed(Failure::BusyTimeout));
                }
                request(call, body, by)
            }
            Wait::Job(job) => request(&Control::Wait { job }, &[], by),
        }
        .map_err(|why| wait.failed(why))?;
        let Some(next) = wait.advance(&reply).map_err(|why| (1, why))? else {
            return Ok(reply);
        };
        wait = next;
    }
}

fn request(call: &Control, body: &[u8], by: Deadline) -> Result<OpReply, Failure> {
    let stream = connect(by).map_err(|error| match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Failure::ConnectTimeout,
        _ => Failure::Unsent(format!(
            "sandboxd at {CONTROL_SOCKET} can't be reached: {error}"
        )),
    })?;
    let answer = exchange(Until::new(&stream, by), call, body).map_err(|why| {
        if by.remaining().is_none() {
            Failure::ReplyTimeout
        } else {
            Failure::NoReply(why)
        }
    })?;
    answer.map_err(Failure::Rejected)
}

fn connect(by: Deadline) -> io::Result<UnixStream> {
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let stream = UnixStream::from(socket);
    // SO_SNDTIMEO bounds a blocking connect when the Unix listener's backlog is full.
    stream.set_write_timeout(Some(by.remaining().ok_or(io::ErrorKind::TimedOut)?))?;
    net::connect(&stream, &SocketAddrUnix::new(CONTROL_SOCKET)?)?;
    Ok(stream)
}
