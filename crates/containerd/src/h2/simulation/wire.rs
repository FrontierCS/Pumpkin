use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Error, ErrorKind, Read, Write};
use std::rc::Rc;
use std::time::Duration;

use stdx::reactor::Interest;

use super::{Daemon, Fault, Rejected, Response, Rpc};
use crate::h2::{
    Flags, FrameHeader, FrameType, H2Error, MAX_HEADER_BLOCK_BYTES, READ_BATCH_LIMIT, ReadBuf,
    Stream, frame,
};
use crate::transport::{MAX_DECODING_BYTES, decode_grpc_frames};
use crate::{DEFAULT_NAMESPACE, containers as c, hpack};

pub struct Wire<'a> {
    daemon: &'a Daemon,
    preface: &'static [u8],
    frames: ReadBuf,
    headers: Vec<u8>,
    data: Vec<u8>,
    reply: VecDeque<u8>,
    readiness: Rc<Readiness>,
}

/// The scheduler holds this handle while the HTTP/2 client owns the stream.
pub struct Readiness {
    quota: usize,
    incoming: Cell<Incoming>,
    writable: Cell<usize>,
    transferred: Cell<u64>,
}

#[derive(Clone, Copy)]
enum Incoming {
    Empty,
    Buffered(usize),
    Closed,
}

impl Readiness {
    /// A readiness grant can go unused. Count only the bytes read or written.
    pub fn take_transferred(&self) -> u64 {
        self.transferred.take()
    }

    fn transferred(&self, n: usize) {
        self.transferred.set(self.transferred.get() + n as u64);
    }

    /// Grant one slice for this turn. A closed connection is ready for EOF or a failed write.
    pub fn ready(&self, interest: Interest) -> bool {
        match self.incoming.get() {
            Incoming::Closed => return true,
            Incoming::Empty if interest == Interest::Read => return false,
            Incoming::Buffered(_) if interest != Interest::Write => {
                self.incoming.set(Incoming::Buffered(self.quota));
            }
            Incoming::Empty | Incoming::Buffered(_) => {}
        }
        if interest != Interest::Read {
            self.writable.set(self.quota);
        }
        true
    }
}

impl<'a> Wire<'a> {
    pub(super) fn new(daemon: &'a Daemon) -> Self {
        Self {
            daemon,
            preface: frame::CLIENT_PREFACE,
            frames: ReadBuf::new(),
            headers: Vec::new(),
            data: Vec::new(),
            reply: VecDeque::new(),
            readiness: Rc::new(Readiness {
                quota: daemon.chunk.get().min(READ_BATCH_LIMIT),
                incoming: Cell::new(Incoming::Empty),
                writable: Cell::new(0),
                transferred: Cell::default(),
            }),
        }
    }

    pub fn readiness(&self) -> Rc<Readiness> {
        Rc::clone(&self.readiness)
    }

    fn receive(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let n = bytes.len().min(self.preface.len());
        self.preface = self
            .preface
            .strip_prefix(&bytes[..n])
            .ok_or(ErrorKind::InvalidData)?;
        bytes = &bytes[n..];
        self.frames
            .fill(&mut bytes)
            .map_err(|e| Error::other(e.to_string()))?;
        while let Some((frame, range)) = self
            .frames
            .take_frame()
            .map_err(|e| Error::other(e.to_string()))?
        {
            let payload = self.frames.slice(range);
            let id = frame.stream_id;
            match frame.kind {
                FrameType::Settings if !frame.flags.is_ack() => {
                    self.send(0, FrameType::Settings, Flags::NONE, &[]);
                    self.send(0, FrameType::Settings, Flags::ACK, &[]);
                }
                FrameType::Settings | FrameType::WindowUpdate => {}
                FrameType::Headers | FrameType::Continuation => {
                    if self.headers.len() + payload.len() > MAX_HEADER_BLOCK_BYTES {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    self.headers.extend_from_slice(payload);
                }
                FrameType::Data => {
                    if self.data.len() + payload.len() > MAX_DECODING_BYTES + 5 {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    self.data.extend_from_slice(payload);
                    if !payload.is_empty() {
                        let increment = u32::try_from(payload.len()).map_err(Error::other)?;
                        self.reply.extend(frame::encode_window_update(0, increment));
                        self.reply
                            .extend(frame::encode_window_update(id, increment));
                    }
                    if frame.flags.is_end_stream() {
                        self.respond(id)?;
                    }
                }
                _ => return Err(ErrorKind::InvalidData.into()),
            }
        }
        Ok(())
    }

    fn respond(&mut self, id: u32) -> io::Result<()> {
        let headers = hpack::Decoder::new()
            .decode(&self.headers)
            .map_err(Error::other)?;
        self.headers.clear();
        let field = |key: &str| {
            headers
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, v)| v.as_str())
        };
        if field("containerd-namespace") != Some(DEFAULT_NAMESPACE) {
            return Err(ErrorKind::InvalidData.into());
        }
        let rpc = method(field(":path").ok_or(ErrorKind::InvalidData)?)?;
        let mut body = None;
        let used = decode_grpc_frames(&self.data, MAX_DECODING_BYTES, &mut |raw| {
            body = Some(raw);
            Ok(())
        })
        .map_err(|e| Error::other(format!("{e:?}")))?;
        let payload = body
            .filter(|m| used == self.data.len() && used == 5 + m.len())
            .ok_or(ErrorKind::InvalidData)?;
        let mut state = self.daemon.state.borrow_mut();
        *state.reached.entry(rpc).or_default() += 1;
        let fault = self.daemon.fault_for(rpc);
        if fault == Some(Fault::Before(rpc)) {
            state.faulted_id = rpc.resource(payload).map_err(Error::other)?;
            self.cut();
            return Ok(());
        }
        let result = state.apply(rpc, payload, field("containerd-lease"), fault);
        if result.is_ok() && rpc.lifecycle() {
            let id = rpc
                .resource(payload)
                .map_err(Error::other)?
                .ok_or(ErrorKind::InvalidData)?;
            state
                .lifecycle
                .entry(id)
                .or_default()
                .push((self.daemon.clock.now(), rpc));
        }
        let lose_reply = matches!(
            fault,
            Some(Fault::After(_) | Fault::DelayedTask { .. } | Fault::DelayedContainer)
        );
        if result.is_ok() && lose_reply {
            state.faulted_id = rpc.resource(payload).map_err(Error::other)?;
            state.lost_replies.push(rpc);
            self.cut();
        } else {
            if matches!(
                (fault, &result),
                (Some(Fault::RejectTask), Err(Rejected::Unknown))
                    | (Some(Fault::ExitAfterStart), Ok(_))
            ) {
                state.faulted_id = rpc.resource(payload).map_err(Error::other)?;
                self.daemon.fault.set(None);
            }
            self.response(id, result);
        }
        self.data.clear();
        Ok(())
    }

    fn cut(&mut self) {
        self.daemon.fault.set(None);
        self.readiness.incoming.set(Incoming::Closed);
        self.reply.clear();
    }

    fn response(&mut self, id: u32, result: Response) {
        let mut headers = Vec::new();
        hpack::encode_literal_new_name(&mut headers, ":status", "200");
        hpack::encode_literal_new_name(&mut headers, "content-type", "application/grpc");
        self.send(id, FrameType::Headers, Flags::END_HEADERS, &headers);
        headers.clear();
        let code = match result {
            Ok(message) => {
                for data in message.chunks(frame::DEFAULT_MAX_FRAME_SIZE) {
                    self.send(id, FrameType::Data, Flags::NONE, data);
                }
                0
            }
            Err(reason) => reason as u8,
        };
        hpack::encode_literal_new_name(&mut headers, "grpc-status", &code.to_string());
        self.send(id, FrameType::Headers, Flags::TRAILERS, &headers);
    }

    fn send(&mut self, stream_id: u32, kind: FrameType, flags: Flags, data: &[u8]) {
        self.reply.extend(
            FrameHeader {
                stream_id,
                kind,
                flags,
                length: data.len(),
            }
            .encode(),
        );
        self.reply.extend(data);
    }
}

impl Stream for Wire<'_> {
    type Deadline = Duration;

    fn remaining(&self, deadline: Duration) -> Option<Duration> {
        deadline
            .checked_sub(self.daemon.clock.now())
            .filter(|left| !left.is_zero())
    }

    fn wait(&mut self, interest: Interest, left: Duration) -> Result<(), H2Error> {
        let clock = &self.daemon.clock;
        let tick = Duration::from_micros(1);
        if left <= tick || !self.readiness.ready(interest) {
            clock.elapse(left);
            return Err(H2Error::TimedOut);
        }
        clock.elapse(tick);
        Ok(())
    }
}

impl Write for Wire<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if matches!(self.readiness.incoming.get(), Incoming::Closed) {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let writable = self.readiness.writable.get();
        if writable == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        let n = writable.min(buf.len());
        self.receive(&buf[..n])?;
        self.readiness.transferred(n);
        self.readiness.writable.set(writable - n);
        if !self.reply.is_empty() && matches!(self.readiness.incoming.get(), Incoming::Empty) {
            self.readiness.incoming.set(Incoming::Buffered(0));
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Wire<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let readable = match self.readiness.incoming.get() {
            Incoming::Closed => return Ok(0),
            Incoming::Empty | Incoming::Buffered(0) => return Err(ErrorKind::WouldBlock.into()),
            Incoming::Buffered(n) => n,
        };
        let n = readable.min(buf.len());
        let n = self.reply.read(&mut buf[..n])?;
        self.readiness.transferred(n);
        self.readiness.incoming.set(if self.reply.is_empty() {
            Incoming::Empty
        } else {
            Incoming::Buffered(readable - n)
        });
        Ok(n)
    }
}

fn method(path: &str) -> io::Result<Rpc> {
    Ok(match path {
        c::PATH_LEASES_CREATE => Rpc::CreateLease,
        c::PATH_LEASES_LIST => Rpc::ListLeases,
        c::PATH_LEASES_DELETE => Rpc::DeleteLease,
        c::PATH_SNAPSHOTS_PREPARE => Rpc::Prepare,
        c::PATH_SNAPSHOTS_STAT => Rpc::Stat,
        c::PATH_SNAPSHOTS_LIST => Rpc::ListSnapshots,
        c::PATH_SNAPSHOTS_REMOVE => Rpc::RemoveSnapshot,
        c::PATH_CONTAINERS_CREATE => Rpc::CreateContainer,
        c::PATH_CONTAINERS_GET => Rpc::GetContainer,
        c::PATH_CONTAINERS_UPDATE => Rpc::UpdateContainer,
        c::PATH_CONTAINERS_LIST => Rpc::ListContainers,
        c::PATH_CONTAINERS_DELETE => Rpc::DeleteContainer,
        c::PATH_TASKS_CREATE => Rpc::CreateTask,
        c::PATH_TASKS_START => Rpc::StartTask,
        c::PATH_TASKS_GET => Rpc::GetTask,
        c::PATH_TASKS_KILL => Rpc::KillTask,
        c::PATH_TASKS_WAIT => Rpc::WaitTask,
        c::PATH_TASKS_DELETE => Rpc::DeleteTask,
        _ => return Err(ErrorKind::Unsupported.into()),
    })
}
