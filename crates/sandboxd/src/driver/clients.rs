use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::time::Duration;

use schema::frame::{self, Decoder, MAX_BODY_BYTES};
use schema::sandbox::op::WireReply;
use schema::sandbox::{FromSandbox, MAX_MODEL_REQUESTS_IN_FLIGHT, MAX_OP_PAYLOAD_BYTES};
use stdx::reactor::Interest;

use super::{Endpoint, Host, Io, Output, Pending, Source, blocked};
use crate::control::{Control, Queued, Turns};
use crate::http::{self, Part, Render, Response};

// Three maximum-size data frames leave room for HTTP framing and a head.
// Cap small fragments too. Each of the seven slots keeps its own allowance
// until both ends finish, so together they retain at most 28 MiB in 1792 parts.
const MAX_BYTES: usize = 4 * MAX_BODY_BYTES;
const MAX_PARTS: usize = 256;
// Leave room for a full set of new requests and another draining after
// shutdown. Give control callers a separate pool of up to 8 MiB of reply
// messages in addition to the result bodies budgeted by Turns.
const HTTP_CONNECTIONS: usize = 3 * MAX_MODEL_REQUESTS_IN_FLIGHT;
const CONTROL_CONNECTIONS: usize = (8 << 20) / frame::MAX_MESSAGE_BYTES;
const STALL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Clients {
    next: u64,
    http: usize,
    control: usize,
    retry_accept: BTreeMap<Endpoint, Duration>,
    connected: BTreeMap<u64, Client>,
    requests: BTreeMap<u32, u64>,
    next_request: u32,
    turns: Turns,
    opening: Option<Opening>,
}

struct Opening {
    client: u64,
    phase: Phase,
    payload: Vec<u8>,
}

enum Phase {
    Reading(Queued, Box<dyn Read>),
    Writing(Pending),
}

impl Opening {
    fn new(io: &mut impl Host, request: Queued) -> Result<Self, String> {
        let client = request.client;
        let file: Box<dyn Read> = if request.call.takes_payload() && !request.path.is_empty() {
            io.payload(&request.path)?
        } else {
            Box::new(io::empty())
        };
        Ok(Self {
            client,
            phase: Phase::Reading(request, file),
            payload: Vec::new(),
        })
    }

    // Only the owner of the turn reads a payload. Yield after one frame's
    // worth, and check for growth before committing a size to the gateway.
    fn advance(mut self, op: u32) -> Result<Self, String> {
        if let Phase::Reading(request, mut file) = self.phase {
            let path = || String::from_utf8_lossy(&request.path);
            let limit = MAX_OP_PAYLOAD_BYTES + 1 - self.payload.len() as u64;
            let count = file
                .by_ref()
                .take(limit.min(MAX_BODY_BYTES as u64))
                .read_to_end(&mut self.payload)
                .map_err(|why| format!("{}: {why}", path()))?;
            if self.payload.len() as u64 > MAX_OP_PAYLOAD_BYTES {
                return Err(format!(
                    "{} holds more than {MAX_OP_PAYLOAD_BYTES} bytes: send at most that",
                    path()
                ));
            }
            if count == MAX_BODY_BYTES {
                self.phase = Phase::Reading(request, file);
                return Ok(self);
            }
            let message = FromSandbox::Op {
                op,
                call: request.call,
                size: self.payload.len() as u64,
            };
            let bytes = frame::encode(&message, &[]).map_err(|why| why.to_string())?;
            self.phase = Phase::Writing(Pending::new(bytes));
        }
        Ok(self)
    }
}

struct Client {
    state: State,
    timer: Timer,
}

#[derive(Clone, Copy)]
enum Timer {
    Off,
    Stall(Duration),
    Retry { at: Duration, by: Duration },
}

impl Timer {
    fn stall(now: Duration) -> Self {
        Self::Stall(now.saturating_add(STALL))
    }

    fn wake(self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Stall(by) => Some(by),
            Self::Retry { at, by } => Some(at.min(by)),
        }
    }
}

enum State {
    Http(http::Input),
    Control(Decoder<Control>),
    Waiting,
    Reply(Pending, usize),
    Refused(Pending),
    Model(Stream),
    Drain,
}

struct Stream {
    number: u32,
    response: Response,
    parts: VecDeque<Pending>,
    bytes: usize,
}

impl Stream {
    fn push(&mut self, part: Part) -> bool {
        match self.response.render(part) {
            Render::Abort => return false,
            Render::Nothing => {}
            Render::Bytes(bytes) => {
                if self.bytes + bytes.len() > MAX_BYTES || self.parts.len() >= MAX_PARTS {
                    return false;
                }
                self.bytes += bytes.len();
                self.parts.push_back(Pending::new(bytes));
            }
        }
        true
    }

    fn writable(&self) -> bool {
        // A HEAD client cannot detect a cut after the head. Keep the head
        // charged to the queue but unwritable until a successful End.
        !matches!(self.response, Response::Bodiless) && !self.parts.is_empty()
    }

    fn write(&mut self, io: &mut impl Io, id: u64) -> io::Result<()> {
        if let Some(part) = self.parts.front_mut() {
            part.write(io, Source::Client(id))?;
            if part.done() {
                self.bytes -= part.bytes.len();
                self.parts.pop_front();
            }
        }
        Ok(())
    }
}

impl Clients {
    pub(super) fn deadline(&self) -> Option<Duration> {
        self.connected
            .values()
            .filter_map(|client| client.timer.wake())
            .chain(self.retry_accept.values().copied())
            .min()
    }

    pub(super) fn expire(&mut self, io: &mut impl Io) -> io::Result<()> {
        let now = io.now();
        for endpoint in [Endpoint::Control, Endpoint::Model] {
            if self
                .retry_accept
                .get(&endpoint)
                .is_some_and(|&at| at <= now)
            {
                self.retry_accept.remove(&endpoint);
                io.interest(Source::Listen(endpoint), Some(Interest::Read))?;
            }
        }
        let mut expired = Vec::new();
        for (&id, client) in &mut self.connected {
            match client.timer {
                Timer::Retry { by, .. } | Timer::Stall(by) if by <= now => expired.push(id),
                Timer::Retry { at, by } if at <= now => {
                    io.interest(Source::Client(id), Some(Interest::Write))?;
                    client.timer = Timer::Stall(by);
                }
                _ => {}
            }
        }
        for id in expired {
            self.close(io, id)?;
        }
        Ok(())
    }

    pub(super) fn shutdown(&self, io: &mut impl Io) {
        for &id in self.connected.keys() {
            let _ = io.close(id);
        }
    }

    fn occupancy(&mut self, endpoint: Endpoint) -> (&mut usize, usize) {
        match endpoint {
            Endpoint::Model => (&mut self.http, HTTP_CONNECTIONS),
            Endpoint::Control => (&mut self.control, CONTROL_CONNECTIONS),
        }
    }

    pub(super) fn accept(&mut self, io: &mut impl Io, endpoint: Endpoint) -> io::Result<()> {
        let id = self
            .next
            .checked_add(1)
            .ok_or_else(|| io::Error::other("client IDs exhausted"))?;
        if self.retry_accept.contains_key(&endpoint) {
            return Ok(());
        }
        let (count, limit) = self.occupancy(endpoint);
        if *count < limit {
            match io.accept(endpoint, id) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
                    // Leave the other listener and existing sockets runnable
                    // while we wait for a descriptor or kernel buffer.
                    io.interest(Source::Listen(endpoint), None)?;
                    self.retry_accept
                        .insert(endpoint, io.now().saturating_add(Duration::from_millis(50)));
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
            *count += 1;
            if *count == limit {
                io.interest(Source::Listen(endpoint), None)?;
            }
            self.next = id;
            let state = match endpoint {
                Endpoint::Model => State::Http(http::Input::default()),
                Endpoint::Control => State::Control(Decoder::default()),
            };
            self.connected.insert(
                id,
                Client {
                    state,
                    timer: Timer::stall(io.now()),
                },
            );
        }
        Ok(())
    }

    fn close(&mut self, io: &mut impl Io, id: u64) -> io::Result<()> {
        if let Some(client) = self.connected.remove(&id) {
            let endpoint = match client.state {
                State::Waiting | State::Reply(..) | State::Control(_) => Endpoint::Control,
                State::Model(_) | State::Drain | State::Http(_) | State::Refused(_) => {
                    Endpoint::Model
                }
            };
            let (count, limit) = self.occupancy(endpoint);
            if *count == limit {
                io.interest(Source::Listen(endpoint), Some(Interest::Read))?;
            }
            *count -= 1;
            match client.state {
                State::Reply(_, bytes) => self.turns.release_bytes(bytes),
                State::Waiting => {
                    self.turns.cancel(id);
                    self.opening.take_if(|call| call.client == id);
                }
                State::Model(stream) if matches!(stream.response, Response::Ended) => {
                    self.requests.remove(&stream.number);
                }
                _ => {}
            }
            io.close(id)?;
        }
        Ok(())
    }

    pub(super) fn ready(
        &mut self,
        io: &mut impl Io,
        id: u64,
        output: &mut Output,
    ) -> io::Result<()> {
        // Expiry or a gateway frame earlier in the same batch can close the client.
        let Some(client) = self.connected.get_mut(&id) else {
            return Ok(());
        };
        if matches!(client.timer, Timer::Retry { .. }) {
            return Ok(());
        }
        let source = Source::Client(id);
        match &mut client.state {
            State::Reply(frame, _) | State::Refused(frame) => match frame.write(io, source) {
                Err(error) if blocked(&error) => client.retry(io, id),
                Ok(()) if !frame.done() => {
                    client.timer = Timer::stall(io.now());
                    Ok(())
                }
                Ok(()) if matches!(client.state, State::Refused(_)) => client.finish(io, id),
                Err(_) | Ok(()) => self.close(io, id),
            },
            State::Model(stream) => {
                if !stream.writable() {
                    return Ok(());
                }
                match stream.write(io, id) {
                    Ok(()) => self.arm(io, id, true),
                    Err(error) if blocked(&error) => client.retry(io, id),
                    Err(_) => self.close(io, id),
                }
            }
            State::Http(input) => {
                let mut buf = [0; 16 * 1024];
                let bytes = match io.read(source, &mut buf) {
                    Err(error) if blocked(&error) => return Ok(()),
                    Ok(0) | Err(_) => return self.close(io, id),
                    Ok(n) => &buf[..n],
                };
                client.timer = Timer::stall(io.now());
                match input.push(bytes) {
                    Ok(None) => Ok(()),
                    Ok(Some(request)) if self.requests.len() < MAX_MODEL_REQUESTS_IN_FLIGHT => {
                        self.model(io, id, request, output)
                    }
                    Ok(Some(request)) => client.refuse(io, id, request.busy()),
                    Err(why) => client.refuse(io, id, why),
                }
            }
            State::Control(input) => {
                let mut buf = [0; 8192];
                let bytes = match io.read(source, &mut buf) {
                    Err(error) if blocked(&error) => return Ok(()),
                    Ok(0) | Err(_) => return self.close(io, id),
                    Ok(n) => &buf[..n],
                };
                client.timer = Timer::stall(io.now());
                let result = match input.push(&mut &*bytes) {
                    Ok(None) => return Ok(()),
                    Ok(Some((request, path))) => self.turns.queue(id, request, path),
                    Err(why) => Err(format!("the request is not an op: {why}")),
                };
                if let Err(why) = result {
                    return self.answer(io, id, &Err(why), &[]);
                }
                client.state = State::Waiting;
                client.timer = Timer::Off;
                Ok(())
            }
            State::Drain | State::Waiting => match io.read(source, &mut [0; 8192]) {
                Err(error) if blocked(&error) => Ok(()),
                Ok(n) if n > 0 && matches!(client.state, State::Drain) => Ok(()),
                _ => self.close(io, id),
            },
        }
    }

    fn model(
        &mut self,
        io: &mut impl Io,
        id: u64,
        request: http::Request,
        output: &mut Output,
    ) -> io::Result<()> {
        while self.requests.contains_key(&self.next_request) {
            self.next_request = self.next_request.wrapping_add(1);
        }
        let number = self.next_request;
        self.next_request = number.wrapping_add(1);
        self.requests.insert(number, id);
        let opening = request.open(number);
        output.send(&opening.message)?;
        output.upload(FromSandbox::ModelData { request: number }, opening.body);
        let stream = Stream {
            number,
            response: opening.response,
            parts: VecDeque::new(),
            bytes: 0,
        };
        self.connected.insert(
            id,
            Client {
                state: State::Model(stream),
                timer: Timer::Off,
            },
        );
        // Clients may half-close after sending a request. Leave any extra
        // bytes unread until the response has gone out.
        io.interest(Source::Client(id), None)
    }

    pub(super) fn part(&mut self, io: &mut impl Io, number: u32, part: Part) -> io::Result<()> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the gateway broke the protocol: it answered model request {number}, which is not in flight"
                ),
            )
        };
        let id = *self.requests.get(&number).ok_or_else(invalid)?;
        let end = matches!(part, Part::End { .. });
        let Some(client) = self.connected.get_mut(&id) else {
            if end {
                self.requests.remove(&number);
            }
            return Ok(());
        };
        let State::Model(stream) = &mut client.state else {
            return Err(invalid());
        };
        if matches!(stream.response, Response::Ended) {
            return Err(invalid());
        }
        if !stream.push(part) {
            if end {
                self.requests.remove(&number);
            }
            return self.close(io, id);
        }
        self.arm(io, id, false)
    }

    fn arm(&mut self, io: &mut impl Io, id: u64, progress: bool) -> io::Result<()> {
        let client = self.connected.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        let State::Model(stream) = &client.state else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if stream.writable() {
            if matches!(client.timer, Timer::Off) {
                io.interest(Source::Client(id), Some(Interest::Write))?;
            }
            if progress || matches!(client.timer, Timer::Off) {
                client.timer = Timer::stall(io.now());
            }
        } else if matches!(stream.response, Response::Ended) {
            self.requests.remove(&stream.number);
            return client.finish(io, id);
        } else if !matches!(client.timer, Timer::Off) {
            client.timer = Timer::Off;
            io.interest(Source::Client(id), None)?;
        }
        Ok(())
    }

    pub(super) fn ended(&mut self, job: u64) {
        self.turns.ended(job);
    }

    pub(super) fn reply(
        &mut self,
        io: &mut impl Io,
        op: u32,
        reply: WireReply,
        body: &[u8],
    ) -> io::Result<()> {
        let id = self.turns.reply(op, &reply)?;
        self.answer(io, id, &Ok(reply), body)
    }

    fn answer(
        &mut self,
        io: &mut impl Io,
        id: u64,
        reply: &Result<WireReply, String>,
        body: &[u8],
    ) -> io::Result<()> {
        if let Some(client) = self.connected.get_mut(&id) {
            let Ok(bytes) = frame::encode(reply, body) else {
                return self.close(io, id);
            };
            self.turns.hold(body.len())?;
            client.state = State::Reply(Pending::new(bytes), body.len());
            client.timer = Timer::stall(io.now());
            io.interest(Source::Client(id), Some(Interest::Write))?;
        }
        Ok(())
    }

    pub(super) fn call_ready(&self) -> bool {
        self.opening.is_some() || self.turns.ready()
    }

    pub(super) fn call(
        &mut self,
        io: &mut (impl Io + Host),
        output: &mut Output,
    ) -> io::Result<bool> {
        let op = self.turns.number();
        let opening = if let Some(opening) = self.opening.take() {
            opening
        } else {
            let Some(next) = self.turns.take() else {
                return Ok(false);
            };
            let client = next.client;
            match Opening::new(io, next) {
                Ok(opening) => opening,
                Err(why) => {
                    self.answer(io, client, &Err(why), &[])?;
                    return Ok(false);
                }
            }
        };
        let client = opening.client;
        let mut opening = match opening.advance(op) {
            Ok(opening) => opening,
            Err(why) => {
                self.answer(io, client, &Err(why), &[])?;
                return Ok(false);
            }
        };
        let Phase::Writing(mut frame) = opening.phase else {
            self.opening = Some(opening);
            return Ok(false);
        };
        // A caller can leave while its file is read, or while the gateway
        // is full. Only the first byte commits the turn and the op number.
        match io.read(Source::Client(client), &mut [0]) {
            Err(why) if why.kind() == io::ErrorKind::WouldBlock => {}
            Err(why) if why.kind() == io::ErrorKind::Interrupted => {
                opening.phase = Phase::Writing(frame);
                self.opening = Some(opening);
                return Ok(false);
            }
            _ => {
                self.close(io, client)?;
                return Ok(false);
            }
        }
        match frame.write(io, Source::Gateway) {
            Ok(()) => {
                self.turns.sent(client);
                output.started(frame);
                output.upload(FromSandbox::OpData { op }, opening.payload);
            }
            Err(error) if blocked(&error) => {
                opening.phase = Phase::Writing(frame);
                self.opening = Some(opening);
            }
            Err(error) => return Err(error),
        }
        Ok(true)
    }
}

impl Client {
    fn retry(&mut self, io: &mut impl Io, id: u64) -> io::Result<()> {
        // A hangup can wake a writer continuously even though its peer
        // only closed the sending half. Back off without extending the stall.
        if let Timer::Stall(by) = self.timer {
            let now = io.now();
            let stalled = STALL.saturating_sub(by.saturating_sub(now));
            let delay = stalled.clamp(Duration::from_millis(1), Duration::from_millis(50));
            io.interest(Source::Client(id), None)?;
            self.timer = Timer::Retry {
                at: now.saturating_add(delay),
                by,
            };
        }
        Ok(())
    }

    fn refuse(&mut self, io: &mut impl Io, id: u64, why: http::Refusal) -> io::Result<()> {
        self.state = State::Refused(Pending::new(why.bytes()));
        io.interest(Source::Client(id), Some(Interest::Write))
    }

    fn finish(&mut self, io: &mut impl Io, id: u64) -> io::Result<()> {
        // Closing TCP with unread data could reset an otherwise complete reply.
        io.finish(id);
        self.state = State::Drain;
        self.timer = Timer::stall(io.now());
        io.interest(Source::Client(id), Some(Interest::Read))
    }
}

#[cfg(test)]
mod tests;
