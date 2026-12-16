//! A provider operation yields for socket readiness, file I/O or a durable
//! checkpoint. The driver returns each requested I/O completion to its issuer
//! before advancing or cancelling the operation.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use schema::sandbox::SocketDial;
use stdx::reactor::Interest;

use crate::{Checkpoint, Console, Create, Created, ImageRef, Role, RunTag, SandboxId, UnixTime};

pub struct Time {
    /// The host monotonic timestamp at `now`, for external phase measurements.
    pub machine: Duration,
    pub now: Duration,
    pub by: Duration,
    pub unix: UnixTime,
}

impl Time {
    pub fn create_by(&self, request: &Create) -> Duration {
        self.by
            .min(self.now.saturating_add(request.by.since(self.unix)))
    }
}

pub enum Request {
    Connect(PathBuf),
    Tail { path: PathBuf, bytes: u32 },
    Unlink(PathBuf),
}

pub enum Socket {
    #[cfg(all(target_os = "linux", feature = "live"))]
    Unix(std::os::unix::net::UnixStream),
    Simulated,
}

pub enum Completion {
    Stopped(String),
    Connected(io::Result<Socket>),
    Read(PathBuf, io::Result<Vec<u8>>),
    Unlinked(PathBuf, io::Result<()>),
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl Request {
    pub fn execute(self) -> Completion {
        match self {
            Self::Connect(path) => {
                Completion::Connected(stdx::net::connect_unix(&path).map(Socket::Unix))
            }
            Self::Tail { path, bytes } => {
                let result = tail(&path, bytes);
                Completion::Read(path, result)
            }
            Self::Unlink(path) => {
                let result = std::fs::remove_file(&path);
                Completion::Unlinked(path, result)
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "live"))]
fn tail(path: &Path, bytes: u32) -> io::Result<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    if length > u64::from(bytes) {
        file.seek(SeekFrom::End(-i64::from(bytes)))?;
    }
    let mut tail = Vec::new();
    file.take(u64::from(bytes)).read_to_end(&mut tail)?;
    Ok(tail)
}

pub trait Peer {
    fn execute(&self, request: Request) -> Completion;
}

pub struct Pending<'a, T> {
    pub peer: Option<&'a dyn Peer>,
    state: State<'a, T>,
}

enum State<'a, T> {
    Connect {
        path: &'a Path,
        open: Box<dyn FnOnce(Socket, Duration) -> Result<Active<'a, T>, String> + 'a>,
    },
    Active(Active<'a, T>),
    Finished,
}

impl<'a, T> Pending<'a, T> {
    pub fn connect(
        path: &'a Path,
        peer: Option<&'a dyn Peer>,
        open: impl FnOnce(Socket, Duration) -> Result<Active<'a, T>, String> + 'a,
    ) -> Self {
        Self {
            peer,
            state: State::Connect {
                path,
                open: Box::new(open),
            },
        }
    }

    pub fn ready(active: Active<'a, T>) -> Self {
        Self {
            peer: None,
            state: State::Active(active),
        }
    }

    pub fn connecting(&self) -> bool {
        matches!(self.state, State::Connect { .. })
    }

    pub fn source(&self) -> Option<&Source> {
        match &self.state {
            State::Active(active) => Some(&active.source),
            State::Connect { .. } | State::Finished => None,
        }
    }

    pub fn checkpoint_failed(&self, why: String) -> String {
        match &self.state {
            State::Active(active) => active.operation.checkpoint_failed(why),
            State::Connect { .. } | State::Finished => why,
        }
    }

    pub fn step(&mut self, mut input: Input) -> Step<'_, T> {
        if let Input::Complete(_, Completion::Stopped(why)) = input {
            return Step::Done(Err(why));
        }
        if let State::Connect { path, .. } = &self.state {
            let (now, socket) = match input {
                Input::Cancel(_) => {
                    return Step::Done(Err("the provider connection was cancelled".into()));
                }
                Input::Advance(_) => return Step::Io(Request::Connect(path.to_path_buf())),
                Input::Complete(now, Completion::Connected(Ok(socket))) => (now, socket),
                Input::Complete(_, Completion::Connected(Err(why))) => {
                    return Step::Done(Err(format!("{}: {why}", path.display())));
                }
                Input::Complete(..) => {
                    return Step::Done(Err("expected a provider connection".into()));
                }
            };
            let State::Connect { open, .. } = std::mem::replace(&mut self.state, State::Finished)
            else {
                unreachable!("only a new connection can be opened")
            };
            self.state = match open(socket, now) {
                Ok(active) => State::Active(active),
                Err(why) => return Step::Done(Err(why)),
            };
            input = Input::Advance(now);
        }
        match &mut self.state {
            State::Active(active) => active.operation.step(input),
            State::Finished | State::Connect { .. } => {
                Step::Done(Err("the provider operation already ended".into()))
            }
        }
    }
}

pub struct Active<'a, T> {
    pub source: Source,
    pub operation: Box<dyn Operation<T> + 'a>,
}

pub enum Source {
    #[cfg(all(target_os = "linux", feature = "live"))]
    Socket(std::rc::Rc<dyn std::os::fd::AsFd>),
    Simulated(Box<dyn Fn(Interest) -> SocketTurn>),
}

pub struct SocketTurn {
    pub ready: bool,
    /// Bytes read and written since the previous turn on this socket.
    pub transferred: u64,
}

impl Source {
    pub fn simulated(&self) -> Option<&dyn Fn(Interest) -> SocketTurn> {
        match self {
            Self::Simulated(ready) => Some(ready.as_ref()),
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Socket(_) => None,
        }
    }
}

pub type Step<'a, T> = Action<'a, Result<T, String>>;

pub enum Action<'a, T> {
    Again,
    Io(Request),
    Wait(Interest, Duration),
    Checkpoint(Checkpoint<'a>),
    Done(T),
}

impl<'a, T> Action<'a, T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Action<'a, U> {
        match self {
            Self::Again => Action::Again,
            Self::Io(request) => Action::Io(request),
            Self::Checkpoint(at) => Action::Checkpoint(at),
            Self::Wait(interest, by) => Action::Wait(interest, by),
            Self::Done(value) => Action::Done(f(value)),
        }
    }
}

pub enum Input {
    Complete(Duration, Completion),
    Advance(Duration),
    Cancel(Duration),
}

impl Input {
    pub fn now(&self) -> Duration {
        match self {
            Self::Advance(now) | Self::Cancel(now) | Self::Complete(now, _) => *now,
        }
    }
}

pub trait Operation<T> {
    /// An operation can receive a pending I/O result before cancellation.
    /// Keep stepping it until completion, including any I/O needed to restore
    /// ownership or arm a shutdown timer.
    fn step(&mut self, input: Input) -> Step<'_, T>;
    fn checkpoint_failed(&self, why: String) -> String {
        why
    }
}

pub trait Plan<'p> {
    /// Checkpoint the local sandbox ID before dispatch. Return only the ID
    /// in the last checkpoint.
    fn create(
        &self,
        request: &Create,
        dial: SocketDial,
        time: Time,
    ) -> Result<Pending<'p, Created>, String>;

    fn inventory(&self, run: &RunTag, now: Duration)
    -> Result<Pending<'p, Vec<SandboxId>>, String>;
    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &serde_json::Value,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String>;
    fn console(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, Console>, String>;
    fn ended(&self, id: &SandboxId, time: Time) -> Result<Pending<'p, bool>, String>;
    fn delete(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String>;
}

pub trait Prepare {
    fn prepare<'p>(
        &'p self,
        run: &RunTag,
        role: &Role,
        image: &ImageRef,
    ) -> Result<Box<dyn Plan<'p> + 'p>, String>;
}
