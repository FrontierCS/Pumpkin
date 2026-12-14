//! One scheduling turn on the sandbox side of an established gateway connection.

use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use schema::frame::Decoder;
use schema::sandbox::{ExitStatus, Launch, Root, ToSandbox, tree};
use stdx::reactor::Interest;

use crate::Puts;
use crate::http::Part;
use crate::process::Commands;

mod clients;
mod gateway;

use clients::Clients;
use gateway::Output;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Endpoint {
    Model,
    Control,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Gateway,
    Listen(Endpoint),
    Client(u64),
    Children,
}

pub enum Child {
    Exited(i32, ExitStatus),
    Running,
    Empty,
}

pub enum Collected {
    Listing,
    Frame(Vec<u8>),
}

pub type Frames = Box<dyn Iterator<Item = Result<Collected, String>>>;

pub trait Host {
    type Destination: tree::Destination;
    fn open(&mut self, path: &Path, root: Root) -> io::Result<Self::Destination>;
    /// Yield encoded entry and data frames. The session supplies the final End or Failed.
    fn collect(&mut self, stream: u32, path: &Path, frozen: bool) -> Result<Frames, String>;
    fn payload(&mut self, path: &[u8]) -> Result<Box<dyn Read>, String>;
    fn spawn(&mut self, stream: u32, launch: &Launch) -> Result<i32, String>;
    fn kill(&mut self, pid: i32) -> io::Result<()>;
    fn kill_all(&mut self, running: &[i32]) -> io::Result<()>;
    fn reap(&mut self) -> io::Result<Child>;
}

/// All socket operations are nonblocking. Interest persists until changed.
/// Setting it to None keeps the socket open without polling it.
pub trait Io {
    fn now(&self) -> Duration;
    /// Register one client for reading, or return false on a spurious wake.
    /// Report temporary resource exhaustion as `ResourceBusy`.
    fn accept(&mut self, endpoint: Endpoint, id: u64) -> io::Result<bool>;
    fn read(&mut self, source: Source, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, source: Source, buf: &[u8]) -> io::Result<usize>;
    fn interest(&mut self, source: Source, interest: Option<Interest>) -> io::Result<()>;
    /// Half-close an HTTP response before draining additional input.
    fn finish(&mut self, id: u64);
    fn close(&mut self, id: u64) -> io::Result<()>;
}

pub struct Session<D: tree::Destination> {
    frames: Decoder<ToSandbox>,
    puts: Puts<D>,
    commands: Commands,
    freezing: Vec<u32>,
    clients: Clients,
    output: Output,
}

impl<D: tree::Destination> Default for Session<D> {
    fn default() -> Self {
        Self {
            frames: Decoder::default(),
            puts: Puts::default(),
            commands: Commands::default(),
            freezing: Vec::new(),
            clients: Clients::default(),
            output: Output::default(),
        }
    }
}

impl<D: tree::Destination> Session<D> {
    /// Process one batch, including an empty one when a deadline expires.
    /// The gateway and listeners start with read interest. EOF returns false.
    pub fn turn(
        &mut self,
        io: &mut (impl Io + Host<Destination = D>),
        ready: &[Source],
    ) -> io::Result<bool> {
        self.clients.expire(io)?;
        for &source in ready {
            match source {
                Source::Listen(endpoint) => self.clients.accept(io, endpoint)?,
                Source::Client(id) => self.clients.ready(io, id, &mut self.output)?,
                Source::Children => self.reap(io)?,
                Source::Gateway => {
                    match self.frames.available(&mut Gateway(io)) {
                        Ok(Some((message, body))) => self.dispatch(io, message, body)?,
                        Ok(None) => return Ok(false),
                        Err(error) if blocked(&error) => {}
                        Err(error) => return Err(error),
                    }
                    if !self.output.idle() || !self.clients.call(io, &mut self.output)? {
                        self.output.write(io)?;
                    }
                }
            }
        }
        self.output.arm(io, self.clients.call_ready())?;
        Ok(true)
    }

    /// Absolute time on the adapter's monotonic clock.
    pub fn deadline(&self) -> Option<Duration> {
        self.clients.deadline()
    }

    pub fn shutdown(&mut self, io: &mut (impl Io + Host<Destination = D>)) {
        let _ = io.kill_all(&self.commands.running().collect::<Vec<_>>());
        self.clients.shutdown(io);
        *self = Self::default();
    }

    fn dispatch(
        &mut self,
        host: &mut (impl Host<Destination = D> + Io),
        message: ToSandbox,
        body: Vec<u8>,
    ) -> io::Result<()> {
        let reply = match message {
            ToSandbox::Put { stream, dir, root } => {
                self.puts
                    .begin(stream, &dir, root, |path, root| host.open(path, root))?
            }
            ToSandbox::Entry { stream, entry } => self.puts.entry(stream, &entry)?,
            ToSandbox::Data { stream } => self.puts.data(stream, &body)?,
            ToSandbox::End { stream } => self.puts.end(stream)?,
            ToSandbox::Start { stream, launch } => {
                let result = self.commands.start(stream, || host.spawn(stream, &launch));
                return self.output.reply(stream, result);
            }
            ToSandbox::Kill { stream, command } => {
                let result = self.commands.kill(command, |pid| host.kill(pid));
                return self.output.reply(stream, result);
            }
            ToSandbox::Freeze { stream } => {
                self.commands.begin_freeze();
                if let Err(why) = host.kill_all(&self.commands.running().collect::<Vec<_>>()) {
                    return self.output.reply(
                        stream,
                        Err(format!("the sandbox processes could not be killed: {why}")),
                    );
                }
                self.freezing.push(stream);
                return self.reap(host);
            }
            ToSandbox::CancelCollect { stream } => {
                self.output.cancel_collect(stream);
                return Ok(());
            }
            ToSandbox::Collect { stream, path } => {
                match host.collect(stream, Path::new(path.as_str()), self.commands.frozen()) {
                    Ok(frames) => self.output.collect(stream, frames),
                    Err(why) => self.output.reply(stream, Err(why))?,
                }
                return Ok(());
            }
            ToSandbox::OpReply { op, reply } => return self.clients.reply(host, op, reply, &body),
            ToSandbox::JobEnded { job } => {
                self.clients.ended(job);
                return Ok(());
            }
            ToSandbox::ModelResponse {
                request,
                status,
                headers,
            } => {
                return self
                    .clients
                    .part(host, request, Part::Head { status, headers });
            }
            ToSandbox::ModelData { request } => {
                return self.clients.part(host, request, Part::Data(body));
            }
            ToSandbox::ModelEnd { request, cut } => {
                return self.clients.part(host, request, Part::End { cut });
            }
        };
        if let Some(message) = reply {
            self.output.send(&message)?;
        }
        Ok(())
    }

    fn reap(&mut self, host: &mut impl Host) -> io::Result<()> {
        let children = loop {
            match host.reap()? {
                Child::Exited(pid, status) => {
                    if let Some(exit) = self.commands.exited(pid, status) {
                        self.output.send(&exit)?;
                    }
                }
                Child::Running => break true,
                Child::Empty => break false,
            }
        };
        if !self.freezing.is_empty() {
            let result = match self.commands.children_left(children) {
                Ok(true) => match host.kill_all(&self.commands.running().collect::<Vec<_>>()) {
                    Ok(()) => return Ok(()),
                    Err(why) => Err(format!("the sandbox's processes couldn't be killed: {why}")),
                },
                Ok(false) => Ok(()),
                Err(why) => Err(why),
            };
            for stream in self.freezing.drain(..) {
                self.output.reply(stream, result.clone())?;
            }
        }
        Ok(())
    }
}

struct Gateway<'a, I>(&'a mut I);

impl<I: Io> Read for Gateway<'_, I> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(Source::Gateway, buf)
    }
}

struct Pending {
    bytes: Box<[u8]>,
    offset: usize,
}

impl Pending {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: bytes.into_boxed_slice(),
            offset: 0,
        }
    }

    fn done(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn write(&mut self, io: &mut impl Io, source: Source) -> io::Result<()> {
        let n = io.write(source, &self.bytes[self.offset..])?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.offset += n;
        Ok(())
    }
}

fn blocked(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
