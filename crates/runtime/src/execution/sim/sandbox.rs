//! A gateway socket and the processes and local clients behind it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use caller::{Caller, Local};
use sandboxd::driver::{Child, Endpoint, Frames, Host, Io, Session, Source};
use schema::frame::{self, Decoder};
use schema::sandbox::op::{CallReply, OpReply, OutputReply, Receipt};
use schema::sandbox::{ExitStatus, Hello, HelloReply, Launch, PROTOCOL_VERSION, Root};
use stdx::reactor::Interest;

use super::files::Files;
use super::{Memory, Model, Observation, Plan, Script, SimulationCall, SimulationFault, Which};

mod caller;
mod model;
mod wire;

const WINDOW: usize = 64 * 1024;

pub(super) struct Sandbox {
    pub(super) interest: Option<Interest>,
    input: Input,
    guest: Guest,
}

enum Input {
    Hello(Decoder<HelloReply>),
    Session(Box<Session<Files>>),
    Closed,
}

struct Guest {
    id: u64,
    which: Which,
    memory: Rc<Memory>,
    files: Files,
    payload: Rc<[u8]>,
    next_payload: Rc<[u8]>,
    gateway: wire::Gateway,
    connecting: VecDeque<Socket>,
    parked: BTreeSet<Endpoint>,
    sockets: BTreeMap<u64, Socket>,
    ready: VecDeque<Local>,
    children: BTreeSet<i32>,
    exits: VecDeque<(i32, ExitStatus)>,
    agent: Option<caller::Agent>,
    fragment: usize,
    client_bytes: u64,
}

struct Socket {
    input: VecDeque<u8>,
    caller: Caller,
    interest: Option<Interest>,
    ready_at: Duration,
}

impl Socket {
    fn new(input: Vec<u8>, caller: Caller) -> Self {
        Self {
            input: input.into(),
            caller,
            interest: Some(Interest::Read),
            ready_at: Duration::ZERO,
        }
    }

    fn ready(&self) -> Option<Duration> {
        let interest = self.interest?;
        if interest != Interest::Write
            && (!self.input.is_empty() || matches!(self.caller, Caller::Closed))
        {
            return Some(Duration::ZERO);
        }
        (interest != Interest::Read).then_some(self.ready_at)
    }
}

impl super::World<'_> {
    pub(super) fn guests(&mut self, timeout: &mut Duration) -> io::Result<()> {
        let now = self.storage.clock.now();
        let runnable = |peer: &Sandbox| peer.next_turn().is_some_and(|at| at <= now);
        let count = self.peers.values().filter(|peer| runnable(peer)).count();
        if count == 0 {
            if let Some(at) = self.peers.values().filter_map(Sandbox::next_turn).min() {
                *timeout = (*timeout).min(at.saturating_sub(now));
            }
            return Ok(());
        }
        let index = usize::from(self.schedule.to_be_bytes()[5]) % count;
        let Some((&id, peer)) = self
            .peers
            .iter_mut()
            .filter(|(_, peer)| runnable(peer))
            .nth(index)
        else {
            unreachable!("the choice is bounded by the number of runnable sandboxes")
        };
        self.storage.observe(Observation::SandboxTurn(id));
        let script = match peer.guest.which {
            Which::Agent(agent) => self.scripts.get_mut(&agent),
            _ => None,
        };
        peer.step(script, &mut self.replies, self.schedule)?;
        self.socket_bytes += std::mem::take(&mut peer.guest.client_bytes);
        *timeout = Duration::ZERO;
        Ok(())
    }
}

impl Sandbox {
    pub(super) fn new(
        id: u64,
        which: Which,
        script: Option<&Script>,
        memory: &Rc<Memory>,
    ) -> io::Result<Self> {
        let mut gateway = wire::Gateway::new(script.map_or(&[], |s| &s.outputs));
        if memory.inject(SimulationFault::IncompatibleHello) {
            let hello = serde_json::json!({"version": PROTOCOL_VERSION + 1});
            frame::write(&mut gateway.output, &hello, &[])?;
        } else {
            frame::write(&mut gateway.output, &Hello { gpus: None }, &[])?;
            if let Some(call) = script.and_then(|s| s.outputs.first())
                && memory.inject(SimulationFault::EarlyOutput)
            {
                wire::early(&mut gateway.output, call)?;
            }
        }
        Ok(Self {
            interest: Some(Interest::Read),
            input: Input::Hello(Decoder::default()),
            guest: Guest {
                id,
                which,
                memory: Rc::clone(memory),
                files: Files::default(),
                payload: Rc::default(),
                next_payload: Rc::default(),
                gateway,
                connecting: VecDeque::new(),
                parked: BTreeSet::new(),
                sockets: BTreeMap::new(),
                ready: VecDeque::new(),
                children: BTreeSet::new(),
                exits: VecDeque::new(),
                agent: None,
                fragment: 0,
                client_bytes: 0,
            },
        })
    }

    pub(super) fn contents(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.guest.files.contents()
    }

    pub(super) fn stall(&mut self) {
        self.guest.gateway.pause(Duration::MAX);
    }

    pub(super) fn close(&mut self) {
        if let Input::Session(mut session) = std::mem::replace(&mut self.input, Input::Closed) {
            session.shutdown(&mut self.guest);
            assert!(self.guest.sockets.is_empty());
        }
    }

    fn next_turn(&self) -> Option<Duration> {
        let Input::Session(session) = &self.input else {
            return None;
        };
        let guest = &self.guest;
        if !guest.ready.is_empty()
            || guest.listeners().next().is_some()
            || !guest.exits.is_empty()
            || guest.gateway.ready()
        {
            return Some(Duration::ZERO);
        }
        guest
            .sockets
            .values()
            .filter_map(Socket::ready)
            .chain(
                guest
                    .connecting
                    .iter()
                    .map(|s| s.ready_at)
                    .filter(|&at| at > guest.now()),
            )
            .chain(guest.next_wait())
            .chain(session.deadline())
            .min()
    }

    fn step(
        &mut self,
        script: Option<&mut Script>,
        replies: &mut Vec<OpReply>,
        schedule: u64,
    ) -> io::Result<()> {
        let Input::Session(session) = &mut self.input else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let guest = &mut self.guest;
        let [start, batch, size, ..] = schedule.to_be_bytes();
        guest.expire_wait();
        if let Some(event) = guest.ready.pop_front() {
            let script = script.ok_or(io::ErrorKind::InvalidData)?;
            guest.caller(event, script, replies)?;
        }
        let mut ready = Vec::new();
        if guest.gateway.ready() {
            ready.push(Source::Gateway);
        }
        ready.extend(guest.listeners().map(Source::Listen));
        if !guest.exits.is_empty() {
            ready.push(Source::Children);
        }
        for (&id, socket) in &guest.sockets {
            if socket.ready().is_some_and(|at| at <= guest.now()) {
                ready.push(Source::Client(id));
            }
        }
        if !ready.is_empty() {
            let offset = usize::from(start) % ready.len();
            ready.rotate_left(offset);
            ready.truncate(1 + usize::from(batch) % ready.len());
        }
        guest.fragment = usize::from(size % 64);
        if !session.turn(guest, &ready)? {
            self.close();
        }
        Ok(())
    }

    pub(super) fn wake(&self) -> Option<Duration> {
        if matches!(self.input, Input::Closed) {
            None
        } else {
            self.guest.gateway.wake(self.interest?)
        }
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.guest.gateway.read(buf)
    }

    pub(super) fn write(&mut self, bytes: &[u8], count: usize) -> io::Result<usize> {
        let guest = &mut self.guest;
        if matches!(self.input, Input::Closed) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let window = guest.gateway.window(guest.now())?;
        let mut count = window.min(count);
        if let Some(
            fault @ SimulationFault::PauseStart {
                slot,
                partial,
                until,
            },
        ) = guest.memory.fault.get()
            && slot == guest.id
            && matches!(
                frame::read(&mut &bytes[..]),
                Ok(Some((schema::sandbox::ToSandbox::Start { .. }, _)))
            )
            && guest.memory.inject(fault)
        {
            guest.gateway.pause(until);
            if !partial {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            count = window.min(bytes.len() - 1);
        }
        let mut bytes = &bytes[..count];
        guest
            .memory
            .observe(Observation::Write(guest.id, bytes.to_vec()));
        if let Input::Hello(decoder) = &mut self.input
            && let Some((reply, body)) = decoder.push(&mut bytes)?
        {
            if !body.is_empty() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.input = match reply {
                HelloReply::Accepted => Input::Session(Box::default()),
                HelloReply::Refused { .. } => Input::Closed,
            };
        }
        guest.gateway.input.extend(bytes);
        Ok(count)
    }
}

fn final_ack(reply: &OpReply<impl Clone>) -> Option<u64> {
    match reply {
        OpReply::Call(CallReply::Output(OutputReply {
            returned: Receipt::Accepted,
            remaining_seconds,
        })) => Some(*remaining_seconds),
        _ => None,
    }
}

impl Io for Guest {
    fn now(&self) -> Duration {
        self.memory.clock.now()
    }

    fn accept(&mut self, endpoint: Endpoint, id: u64) -> io::Result<bool> {
        let Some(index) = self
            .connecting
            .iter()
            .position(|s| self.available(s, endpoint))
        else {
            return Ok(false);
        };
        let socket = self
            .connecting
            .remove(index)
            .ok_or(io::ErrorKind::NotFound)?;
        assert!(self.sockets.insert(id, socket).is_none());
        Ok(true)
    }

    fn read(&mut self, source: Source, buf: &mut [u8]) -> io::Result<usize> {
        if source == Source::Gateway {
            let count = available(&mut self.gateway.input, buf)?;
            if matches!(self.which, Which::Agent(_)) {
                self.observe(&buf[..count])?;
            }
            return Ok(count);
        }
        let Source::Client(id) = source else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let socket = self.sockets.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        if matches!(socket.caller, Caller::Closed) {
            return Ok(0);
        }
        let limit = self.fragment.min(buf.len());
        let count = available(&mut socket.input, &mut buf[..limit])?;
        self.client_bytes += count as u64;
        if socket.input.is_empty() {
            self.sent(id)?;
        }
        Ok(count)
    }

    fn write(&mut self, source: Source, buf: &[u8]) -> io::Result<usize> {
        if source == Source::Gateway {
            return self.gateway.send(buf, &self.memory);
        }
        let Source::Client(id) = source else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let now = self.now();
        let socket = self.sockets.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        if socket.ready_at > now || self.fragment == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let limit = if buf.len() >= 1024 {
            1024 * self.fragment
        } else {
            self.fragment
        };
        let count = limit.min(buf.len());
        self.receive(id, &buf[..count])?;
        self.client_bytes += count as u64;
        Ok(count)
    }

    fn interest(&mut self, source: Source, interest: Option<Interest>) -> io::Result<()> {
        match source {
            Source::Gateway => self.gateway.interest = interest,
            Source::Listen(endpoint) => match interest {
                None => assert!(self.parked.insert(endpoint)),
                Some(Interest::Read) => assert!(self.parked.remove(&endpoint)),
                Some(_) => return Err(io::ErrorKind::InvalidInput.into()),
            },
            Source::Client(id) => {
                self.sockets
                    .get_mut(&id)
                    .ok_or(io::ErrorKind::NotFound)?
                    .interest = interest;
            }
            Source::Children => return Err(io::ErrorKind::InvalidInput.into()),
        }
        Ok(())
    }

    fn finish(&mut self, id: u64) {
        let Some(socket) = self.sockets.get_mut(&id) else {
            unreachable!("finish needs a live client")
        };
        let caller = std::mem::replace(&mut socket.caller, Caller::Closed);
        if !matches!(caller, Caller::Closed) {
            self.ready.push_back(Local::Finished(caller));
        }
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        let socket = self.sockets.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        if !matches!(socket.caller, Caller::Closed) {
            self.ready.push_back(Local::Closed(socket.caller));
        }
        Ok(())
    }
}

fn available(bytes: &mut VecDeque<u8>, buf: &mut [u8]) -> io::Result<usize> {
    if bytes.is_empty() || buf.is_empty() {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    bytes.read(buf)
}

impl Host for Guest {
    type Destination = Files;

    fn open(&mut self, path: &Path, root: Root) -> io::Result<Files> {
        self.files.open(path, root)
    }

    fn collect(&mut self, stream: u32, path: &Path, frozen: bool) -> Result<Frames, String> {
        if matches!(self.which, Which::Lease(..)) && !frozen {
            self.memory.interrupt(SimulationFault::InterruptTransfer);
        }
        self.files
            .collect(stream, path)
            .map_err(|why| why.to_string())
    }

    fn payload(&mut self, path: &[u8]) -> Result<Box<dyn Read>, String> {
        let bytes = match path {
            b"/workspace/output" => &self.payload,
            b"/workspace/second" => &self.next_payload,
            _ => unreachable!("the scripted caller uses only the two output files"),
        };
        let size = if self.memory.inject(SimulationFault::OversizedFile) {
            schema::sandbox::MAX_OP_PAYLOAD_BYTES + 1
        } else {
            bytes.len() as u64
        };
        sandboxd::control::check_payload(path, size)?;
        Ok(Box::new(Cursor::new(Rc::clone(bytes))))
    }

    fn spawn(&mut self, stream: u32, launch: &Launch) -> Result<i32, String> {
        let pid = stream.cast_signed();
        if matches!(self.which, Which::Agent(_)) {
            self.ready.push_back(Local::Begin(pid));
            if self.memory.inject(SimulationFault::DelayedLaunch) {
                self.gateway.delay(stream);
            }
        } else {
            let sleeping = matches!(self.which, Which::Lease(..))
                && launch.argv.program() == "sleep"
                && launch.argv.args() == ["3600"]
                && launch.stdin.is_none();
            if !sleeping && (launch.argv.program() != "cat" || !launch.argv.args().is_empty()) {
                return Err("the simulated target has no command script".into());
            }
            self.files
                .command_output(launch)
                .map_err(|why| why.to_string())?;
            if !sleeping {
                self.exits.push_back((pid, ExitStatus::Code(0)));
            }
        }
        assert!(self.children.insert(pid));
        Ok(pid)
    }

    fn kill(&mut self, pid: i32) -> io::Result<()> {
        if !self.exits.iter().any(|(child, _)| *child == pid) {
            self.exit(pid, ExitStatus::Signal(9));
        }
        Ok(())
    }

    fn kill_all(&mut self, running: &[i32]) -> io::Result<()> {
        for &pid in running {
            self.kill(pid)?;
        }
        Ok(())
    }

    fn reap(&mut self) -> io::Result<Child> {
        if let Some((pid, status)) = self.exits.pop_front() {
            assert!(self.children.remove(&pid));
            return Ok(Child::Exited(pid, status));
        }
        Ok(if self.children.is_empty() {
            Child::Empty
        } else {
            Child::Running
        })
    }
}

impl Guest {
    fn available(&self, socket: &Socket, endpoint: Endpoint) -> bool {
        socket.caller.endpoint() == endpoint
            && socket.ready_at <= self.now()
            && !socket.caller.held(&self.gateway.jobs)
    }

    fn listeners(&self) -> impl Iterator<Item = Endpoint> {
        [Endpoint::Model, Endpoint::Control]
            .into_iter()
            .filter(|endpoint| {
                !self.parked.contains(endpoint)
                    && self.connecting.iter().any(|s| self.available(s, *endpoint))
            })
    }

    fn exit(&mut self, pid: i32, status: ExitStatus) {
        self.exits.push_back((pid, status));
        self.agent = None;
        self.ready.clear();
        self.connecting.clear();
        for socket in self.sockets.values_mut() {
            socket.caller = Caller::Closed;
        }
    }
}
