use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use carrier::Carried;
use sandboxd::driver::{Child, Endpoint, Frames, Host, Io, Session, Source};
use schema::frame;
use schema::ir::GpuModel;
use schema::sandbox::{
    Hello, HelloReply, Launch, MAX_HELLO_BYTES, MODEL_PORT, Root, read_hello_reply,
};
use stdx::Context;
use stdx::net::Socket;
use stdx::process::{self, Bound, Echo, Environment, Run, printed};
use stdx::reactor::{Interest, Poll};
use stdx::time::{Clock, Machine};

use crate::{commands, files, ops, sys};

#[cfg(test)]
mod loopback;

// A first query wakes the GPUs' driver, which takes seconds where nothing keeps it awake; past
// that, the start goes on without a fact that it can do without.
const GPUS_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn serve(
    (carried, at): (Carried, &dyn fmt::Display),
    gpus: Option<Vec<GpuModel>>,
    (serve_ops, serve_model): (bool, bool),
    epoll: bool,
) -> Result<(), String> {
    let opening = format_args!("opening the session with the gateway at {at} failed");
    open(&carried, &hello(gpus)).context(opening)?;
    let ops = serve_ops
        .then(ops::listen)
        .transpose()
        .context("serving ops failed")?;
    let model = serve_model
        .then(|| TcpListener::bind((Ipv4Addr::LOCALHOST, MODEL_PORT)))
        .transpose()
        .context(format_args!(
            "serving the model endpoint at 127.0.0.1:{MODEL_PORT} failed"
        ))?;
    let poll = poller(epoll, Poll::ring).context("opening the session poller failed")?;
    let mut linux =
        Linux::new(carried, ops, model, poll).context("watching session sockets failed")?;
    linux.run().context("the session with the gateway failed")
}

fn poller(
    epoll: bool,
    ring: impl FnOnce() -> io::Result<Poll<Device>>,
) -> io::Result<Poll<Device>> {
    if epoll {
        Poll::epoll()
    } else {
        ring().or_else(|_| Poll::epoll())
    }
}

/// The sandbox's GPUs, each by its model, as `nvidia-smi` names them within `GPUS_TIMEOUT`;
/// none where it isn't on `PATH`, fails, or names none.
pub(crate) fn gpus() -> Option<Vec<GpuModel>> {
    let mut nvidia_smi = process::command("nvidia-smi", Environment::Inherited);
    nvidia_smi.args(["--query-gpu=name", "--format=csv,noheader"]);
    let how = Run::new(Bound::Within(GPUS_TIMEOUT), Echo::Silent);
    let names = printed(process::run(&mut nvidia_smi, how).ok()?).ok()?;
    let gpus = names
        .lines()
        .map(|name| GpuModel::try_from(name.trim().to_owned()).ok());
    gpus.collect::<Option<Vec<_>>>()
        .filter(|gpus| !gpus.is_empty())
}

/// The hello that names `gpus`, unless their names would make it longer than `MAX_HELLO_BYTES`,
/// which the gateway would refuse.
fn hello(gpus: Option<Vec<GpuModel>>) -> Hello {
    let named = Hello { gpus };
    let fits = serde_json::to_vec(&named).is_ok_and(|json| json.len() <= MAX_HELLO_BYTES);
    if fits {
        return named;
    }
    Hello { gpus: None }
}

// No read timeout: on local sockets the gateway only accepts after create returns, and closes the
// connection at its startup deadline.
fn open(mut carried: &Carried, hello: &Hello) -> Result<(), String> {
    frame::write(&mut carried, hello, &[]).context("sending the hello failed")?;
    // Leave the gateway's first request in the socket for the poller.
    let answer = read_hello_reply(&mut carried).context("reading its answer failed")?;
    match answer {
        Some(HelloReply::Accepted) => Ok(()),
        Some(HelloReply::Refused { message }) => Err(format!("it refused the session: {message}")),
        None => Err(
            "it closed the connection before it answered the hello: expected it to \
                     accept or refuse the session"
                .to_owned(),
        ),
    }
}

struct Linux {
    poll: Poll<Device>,
    parked: BTreeMap<u64, Device>,
}

enum Device {
    Gateway(Carried),
    Model(TcpListener),
    Control(UnixListener),
    Http(TcpStream),
    Caller(UnixStream),
    Children(&'static OwnedFd),
}

impl AsFd for Device {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Gateway(socket) => socket.as_fd(),
            Self::Model(listener) => listener.as_fd(),
            Self::Control(listener) => listener.as_fd(),
            Self::Http(socket) => socket.as_fd(),
            Self::Caller(socket) => socket.as_fd(),
            Self::Children(fd) => fd.as_fd(),
        }
    }
}

const GATEWAY: u64 = u64::MAX;
const MODEL: u64 = GATEWAY - 1;
const CONTROL: u64 = MODEL - 1;
const CHILDREN: u64 = CONTROL - 1;

fn token(source: Source) -> u64 {
    match source {
        Source::Gateway => GATEWAY,
        Source::Listen(Endpoint::Model) => MODEL,
        Source::Listen(Endpoint::Control) => CONTROL,
        Source::Children => CHILDREN,
        Source::Client(id) => id,
    }
}

impl Linux {
    fn new(
        gateway: Carried,
        ops: Option<UnixListener>,
        model: Option<TcpListener>,
        mut poll: Poll<Device>,
    ) -> io::Result<Self> {
        poll.add(GATEWAY, Device::Gateway(gateway), Interest::Read)?;
        poll.add(CHILDREN, Device::Children(sys::children()?), Interest::Read)?;
        if let Some(listener) = ops {
            listener.set_nonblocking(true)?;
            poll.add(CONTROL, Device::Control(listener), Interest::Read)?;
        }
        if let Some(listener) = model {
            listener.set_nonblocking(true)?;
            poll.add(MODEL, Device::Model(listener), Interest::Read)?;
        }
        Ok(Self {
            poll,
            parked: BTreeMap::new(),
        })
    }

    fn run(&mut self) -> io::Result<()> {
        let mut session = Session::default();
        let result = self.drive(&mut session);
        session.shutdown(self);
        result
    }

    fn drive(&mut self, session: &mut Session<PathBuf>) -> io::Result<()> {
        let mut ready = Vec::new();
        loop {
            let timeout = session
                .deadline()
                .map_or(Duration::MAX, |at| at.saturating_sub(self.now()));
            ready.clear();
            for event in self.poll.wait(timeout)? {
                ready.push(match event {
                    GATEWAY => Source::Gateway,
                    MODEL => Source::Listen(Endpoint::Model),
                    CONTROL => Source::Listen(Endpoint::Control),
                    CHILDREN => {
                        // Clear the signal before reaping. A concurrent exit
                        // will either be reaped now or wake the next wait.
                        let counter = self.poll.get(CHILDREN).ok_or(ErrorKind::NotFound)?;
                        match rustix::io::retry_on_intr(|| {
                            rustix::io::read(counter, &mut [0_u8; 8])
                        }) {
                            Ok(_) | Err(rustix::io::Errno::WOULDBLOCK) => {}
                            Err(error) => return Err(error.into()),
                        }
                        Source::Children
                    }
                    id => Source::Client(id),
                });
            }
            if !session.turn(self, &ready)? {
                return Ok(());
            }
        }
    }

    fn device(&self, id: u64) -> Option<&Device> {
        self.poll.get(id).or_else(|| self.parked.get(&id))
    }

    fn socket(&self, source: Source) -> io::Result<&dyn Socket> {
        match self.device(token(source)) {
            Some(Device::Gateway(socket)) => Ok(socket),
            Some(Device::Http(socket)) => Ok(socket),
            Some(Device::Caller(socket)) => Ok(socket),
            _ => Err(ErrorKind::NotConnected.into()),
        }
    }
}

impl Io for Linux {
    fn now(&self) -> Duration {
        Machine.now()
    }

    fn accept(&mut self, endpoint: Endpoint, id: u64) -> io::Result<bool> {
        if id >= CHILDREN {
            return Err(io::Error::other("client IDs exhausted"));
        }
        let incoming = match self.poll.get(token(Source::Listen(endpoint))) {
            Some(Device::Model(listener)) => listener.accept().map(|(socket, _)| {
                let _ = socket.set_nodelay(true);
                Device::Http(socket)
            }),
            Some(Device::Control(listener)) => {
                listener.accept().map(|(socket, _)| Device::Caller(socket))
            }
            _ => return Err(ErrorKind::NotFound.into()),
        };
        match incoming.and_then(|socket| self.poll.add(id, socket, Interest::Read)) {
            Ok(()) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock
                        | ErrorKind::Interrupted
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                ) =>
            {
                Ok(false)
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::ENOSPC)
                ) =>
            {
                Err(io::Error::new(ErrorKind::ResourceBusy, error))
            }
            Err(error) => Err(error),
        }
    }

    fn read(&mut self, source: Source, buf: &mut [u8]) -> io::Result<usize> {
        self.socket(source)?.try_read(buf)
    }

    fn write(&mut self, source: Source, buf: &[u8]) -> io::Result<usize> {
        self.socket(source)?.try_write(buf)
    }

    fn interest(&mut self, source: Source, interest: Option<Interest>) -> io::Result<()> {
        let id = token(source);
        if let Some(interest) = interest {
            if let Some(device) = self.parked.remove(&id) {
                return self.poll.add(id, device, interest);
            }
            return self.poll.interest(id, interest);
        }
        if let Some(device) = self.poll.remove(id)? {
            self.parked.insert(id, device);
        }
        Ok(())
    }

    fn finish(&mut self, id: u64) {
        if let Some(Device::Http(socket)) = self.device(id) {
            let _ = socket.shutdown(Shutdown::Write);
        }
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.parked.remove(&id);
        self.poll.remove(id)?;
        Ok(())
    }
}

impl Host for Linux {
    type Destination = PathBuf;

    fn open(&mut self, path: &Path, root: Root) -> io::Result<PathBuf> {
        files::open_tree(path, root)
    }

    fn collect(&mut self, stream: u32, path: &Path, _: bool) -> Result<Frames, String> {
        files::collect(stream, path)
    }

    fn payload(&mut self, path: &[u8]) -> Result<Box<dyn io::Read>, String> {
        ops::payload(path)
    }

    fn spawn(&mut self, _: u32, launch: &Launch) -> Result<i32, String> {
        commands::spawn(launch, self.device(CONTROL).is_some())
    }

    fn kill(&mut self, pid: i32) -> io::Result<()> {
        process::kill_group(pid)
    }

    fn kill_all(&mut self, running: &[i32]) -> io::Result<()> {
        commands::kill_all(running)
    }

    fn reap(&mut self) -> io::Result<Child> {
        sys::reap()
    }
}
