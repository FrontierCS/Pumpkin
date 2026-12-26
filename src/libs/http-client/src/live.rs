//! A single HTTP exchange during driver setup. The caller owns redirect
//! policy and must bound how much of the response it keeps.

use std::io::{self, ErrorKind, Write};
use std::os::fd::AsFd;
use std::rc::Rc;
use std::time::Duration;

use stdx::reactor::{Interest, Poll};
use stdx::time::{Clock as _, Machine};
use tls::Client;
use tls::streams::{Destination, Dns, Streams};

use crate::http::{Request, Response};
use crate::{Exchange, Step, TRANSFER_BYTES};

pub struct Body {
    exchange: Exchange,
    socket: Socket,
}

struct Socket {
    poll: Poll<Rc<dyn AsFd>>,
    streams: Streams,
    by: Duration,
    idle: Duration,
}

pub fn send_http(
    request: Request<Vec<u8>>,
    timeout: Duration,
    idle: Duration,
) -> io::Result<Response<Body>> {
    send(request, None, timeout, idle)
}

pub fn send_https(
    request: Request<Vec<u8>>,
    tls: &Client,
    timeout: Duration,
    idle: Duration,
) -> io::Result<Response<Body>> {
    send(request, Some(tls), timeout, idle)
}

fn send(
    request: Request<Vec<u8>>,
    tls: Option<&Client>,
    timeout: Duration,
    idle: Duration,
) -> io::Result<Response<Body>> {
    let uri = request.uri().clone();
    let (expected, default_port) = match tls {
        None => ("http", 80),
        Some(_) => ("https", 443),
    };
    if uri.scheme_str() != Some(expected) {
        let message = match uri.scheme_str() {
            Some(found) => format!("the URL's scheme is `{found}`: expected an `{expected}` URL"),
            None => format!("the URL has no scheme: expected an `{expected}` URL"),
        };
        return Err(io::Error::new(ErrorKind::InvalidInput, message));
    }
    let mut exchange = Exchange::new(request)?;
    let host = uri.host().ok_or(ErrorKind::InvalidInput)?;
    let port = uri.port_u16().unwrap_or(default_port);
    let destination = Destination {
        host,
        port,
        client: tls,
    };
    let now = Machine.now();
    let by = now.saturating_add(timeout);
    let mut poll = Poll::new()?;
    let mut streams = Streams::new(0..1, Dns::default()).connect_timeout(Duration::from_secs(30));
    streams.open(&mut poll, 0, destination, now, by)?;
    let mut socket = Socket {
        poll,
        streams,
        by,
        idle,
    };
    socket.wait(by.min(now.saturating_add(idle)))?;
    loop {
        Socket::check(socket.by)?;
        match exchange.step()? {
            Step::Head(head) => return Ok(head.map(|()| Body { exchange, socket })),
            Step::Read(limit) => socket.receive(&mut exchange, limit)?,
            Step::Write(bytes) => match socket.streams.write(0, bytes) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => exchange.written(n),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    socket.streams.watch(0, Some(Interest::Both))?;
                    socket.wait(by.min(Machine.now().saturating_add(idle)))?;
                    let room = exchange.read_limit();
                    socket.read(&mut exchange, room)?;
                }
                Err(error) => return Err(error),
            },
            Step::Data(_) | Step::Complete => return Err(ErrorKind::InvalidData.into()),
        }
    }
}

impl Socket {
    fn check(until: Duration) -> io::Result<Duration> {
        if stdx::signal::caught().is_some() {
            return Err(ErrorKind::Interrupted.into());
        }
        let now = Machine.now();
        if now >= until {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(now)
    }

    fn wait(&mut self, until: Duration) -> io::Result<()> {
        loop {
            let now = Self::check(until)?;
            let delay = self
                .streams
                .prepare(&mut self.poll, now, until.saturating_sub(now))?;
            let mut events = self.poll.wait(delay)?;
            let now = Self::check(until)?;
            let mut ready = self.streams.advance(&mut self.poll, now, &mut events)?;
            if let Some(done) = ready.remove(&0) {
                return done;
            }
        }
    }

    fn read(&mut self, exchange: &mut Exchange, limit: usize) -> io::Result<bool> {
        let mut bytes = [0; TRANSFER_BYTES];
        match self.streams.read(0, &mut bytes[..limit]) {
            Ok(n) => {
                exchange.received(&bytes[..n]);
                Ok(true)
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn receive(&mut self, exchange: &mut Exchange, limit: usize) -> io::Result<()> {
        let until = Self::check(self.by)?.saturating_add(self.idle).min(self.by);
        while !self.read(exchange, limit)? {
            self.streams.watch(0, Some(Interest::Read))?;
            self.wait(until)?;
        }
        Ok(())
    }
}

impl Body {
    pub fn copy_to(mut self, output: &mut impl Write, limit: u64) -> io::Result<u64> {
        let mut written = 0;
        while written < limit {
            Socket::check(self.socket.by)?;
            match self.exchange.step()? {
                Step::Read(limit) => self.socket.receive(&mut self.exchange, limit)?,
                Step::Data(bytes) => {
                    let left = usize::try_from(limit - written).unwrap_or(usize::MAX);
                    let bytes = &bytes[..left.min(bytes.len())];
                    output.write_all(bytes)?;
                    written += bytes.len() as u64;
                }
                Step::Complete => break,
                Step::Head(_) | Step::Write(_) => return Err(ErrorKind::InvalidData.into()),
            }
        }
        Ok(written)
    }
}
