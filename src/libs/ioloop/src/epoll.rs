//! Epoll, which says when a descriptor is ready. Each operation is tried first, and waits only if
//! it would block.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use std::{io, mem};

use rustix::buffer::spare_capacity;
use rustix::event::Timespec;
use rustix::event::epoll::{self, EventData, EventFlags};
use rustix::io::{Errno, retry_on_intr};
use rustix::net::{AddressFamily, SocketFlags, SocketType, ipproto, sockopt};
use rustix::process::PidfdFlags;

use crate::Machine;
use crate::backend::Backend;
use crate::ops::{Action, Fd, Got, Op, Ops, Pending, canceled, file, handle};

// As many as TigerBeetle's epoll backend takes at a time:
// https://github.com/tigerbeetle/tigerbeetle/blob/d5d023ae2604145ce32c869dcae6915f3bbe32ec/src/stdx/io/linux_epoll.zig#L698
const EVENTS: usize = 256;

// Before `epoll_pwait2`, the timeout is a signed number of milliseconds.
const MAX_WAIT: Duration = Duration::from_millis(i32::MAX as u64);

pub struct Epoll<T> {
    /// The epoll instance.
    watched: OwnedFd,
    events: Vec<epoll::Event>,
    /// Who waits for each descriptor in `watched`, which takes a descriptor only once.
    waiting: BTreeMap<RawFd, Waiting>,
    ops: Ops<T, OwnedFd, Held>,
}

/// The descriptor that an operation opened for itself: the socket of a connect, or the pidfd of
/// the child whose exit it waits for.
type Held = Option<OwnedFd>;

#[derive(Default)]
struct Waiting {
    to_read: Option<Op>,
    to_write: Option<Op>,
}

impl Waiting {
    fn flags(&self) -> EventFlags {
        let mut flags = EventFlags::empty();
        flags.set(EventFlags::IN, self.to_read.is_some());
        flags.set(EventFlags::OUT, self.to_write.is_some());
        flags
    }

    fn side(&mut self, action: &Action<OwnedFd>) -> &mut Option<Op> {
        match action {
            Action::Write { .. } | Action::Connect { .. } => &mut self.to_write,
            _ => &mut self.to_read,
        }
    }
}

impl<T> Machine for Epoll<T> {
    fn new() -> io::Result<Self> {
        Ok(Self {
            watched: epoll::create(epoll::CreateFlags::CLOEXEC)?,
            events: Vec::with_capacity(EVENTS),
            waiting: BTreeMap::new(),
            ops: Ops::default(),
        })
    }

    fn adopt(&mut self, fd: OwnedFd) -> io::Result<Fd> {
        rustix::io::ioctl_fionbio(&fd, true)?;
        Ok(handle(fd))
    }
}

impl<T> Backend for Epoll<T> {
    type Tag = T;
    type File = OwnedFd;
    type Held = Held;

    fn ops(&mut self) -> &mut Ops<T, OwnedFd, Held> {
        &mut self.ops
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn start(&mut self, op: Op) {
        let Pending { action, held, .. } = self.ops.performing(op);
        let tried = begun(action, held).and_then(|()| tried(action, held));
        let result = match tried {
            Err(Errno::AGAIN) => match self.watch(op) {
                Ok(()) => return,
                Err(error) => Err(error.into()),
            },
            tried => tried.map_err(io::Error::from),
        };
        self.finish(op, result);
    }

    fn stop(&mut self, op: Op) {
        self.unwatch(op);
        self.ops.finish(op, Err(canceled()));
    }

    fn poll(&mut self, wait: Option<Duration>) {
        let wait = wait.map(|wait| Timespec::try_from(wait.min(MAX_WAIT)));
        let Ok(wait) = wait.transpose() else {
            unreachable!("a wait of at most {MAX_WAIT:?} fits a `Timespec`")
        };
        match epoll::wait(
            &self.watched,
            spare_capacity(&mut self.events),
            wait.as_ref(),
        ) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => unreachable!("waiting on this loop's own epoll failed: {error}"),
        }
        let mut events = mem::take(&mut self.events);
        for event in events.drain(..) {
            self.woke(event);
        }
        self.events = events;
    }
}

impl<T> Epoll<T> {
    fn woke(&mut self, event: epoll::Event) {
        let Ok(fd) = RawFd::try_from(event.data.u64()) else {
            unreachable!("each event carries the descriptor that it was registered with")
        };
        let Some(&Waiting { to_read, to_write }) = self.waiting.get(&fd) else {
            unreachable!("descriptor {fd} is in the epoll, though nothing waits for it")
        };
        // The kernel need not add the direction to either of these, which end both.
        let flags = event.flags;
        let ended = flags.intersects(EventFlags::ERR | EventFlags::HUP);
        for (op, flag) in [(to_read, EventFlags::IN), (to_write, EventFlags::OUT)] {
            if let Some(op) = op
                && (ended || flags.contains(flag))
            {
                self.retry(op);
            }
        }
    }

    /// Tries `op` again. One that still would block stays in the epoll.
    fn retry(&mut self, op: Op) {
        let Pending { action, held, .. } = self.ops.performing(op);
        let tried = tried(action, held);
        if !matches!(tried, Err(Errno::AGAIN)) {
            self.unwatch(op);
            self.finish(op, tried.map_err(io::Error::from));
        }
    }

    fn finish(&mut self, op: Op, result: io::Result<Got<OwnedFd>>) {
        let Pending { action, held, .. } = self.ops.performing(op);
        let result = result.map(|got| match (action, held.take()) {
            (Action::Connect { .. }, Some(socket)) => Got::Opened(socket),
            _ => got,
        });
        self.ops.finish(op, result);
    }

    fn watch(&mut self, op: Op) -> rustix::io::Result<()> {
        self.set_waiter(op, Some(op))
    }

    fn unwatch(&mut self, op: Op) {
        if let Err(error) = self.set_waiter(op, None) {
            unreachable!("changing what this loop's own epoll watches failed: {error}")
        }
    }

    /// Has `waiter` wait for the descriptor that `op` uses, in the direction that `op` does.
    fn set_waiter(&mut self, op: Op, waiter: Option<Op>) -> rustix::io::Result<()> {
        let Pending { action, held, .. } = self.ops.performing(op);
        let fd = used(action, held);
        let waiting = self.waiting.entry(fd.as_raw_fd()).or_default();
        let before = waiting.flags();
        let previous = mem::replace(waiting.side(action), waiter);
        let after = waiting.flags();
        let data = EventData::new_u64(fd.as_raw_fd().cast_unsigned().into());
        let changed = if before.is_empty() {
            epoll::add(&self.watched, fd, data, after)
        } else if after.is_empty() {
            epoll::delete(&self.watched, fd)
        } else {
            epoll::modify(&self.watched, fd, data, after)
        };
        if changed.is_err() {
            *waiting.side(action) = previous;
        }
        if waiting.flags().is_empty() {
            self.waiting.remove(&fd.as_raw_fd());
        }
        changed
    }
}

/// The descriptor whose readiness says that `action` can go on.
fn used<'a>(action: &'a Action<OwnedFd>, held: &'a Held) -> BorrowedFd<'a> {
    match (action, held) {
        (
            Action::Read { fd, .. } | Action::Write { fd, .. } | Action::Accept { listener: fd },
            _,
        ) => file(fd).as_fd(),
        (Action::Connect { .. } | Action::Exited { .. }, Some(held)) => held.as_fd(),
        (Action::Connect { .. } | Action::Exited { .. }, None) => {
            unreachable!("a connect or an exit is watched only once its descriptor is open")
        }
        (Action::Timeout { .. }, _) => unreachable!("a timeout uses no descriptor"),
    }
}

/// Opens the socket of a connect, or the pidfd of a child, for `action` to wait for. Gives
/// `AGAIN` if it does have to wait.
fn begun(action: &Action<OwnedFd>, held: &mut Held) -> rustix::io::Result<()> {
    match action {
        Action::Connect { address } => {
            let family = match address {
                SocketAddr::V4(_) => AddressFamily::INET,
                SocketAddr::V6(_) => AddressFamily::INET6,
            };
            let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
            let socket =
                rustix::net::socket_with(family, SocketType::STREAM, flags, Some(ipproto::TCP))?;
            let connected = rustix::net::connect(&socket, address);
            *held = Some(socket);
            match connected {
                Err(Errno::INPROGRESS) => Err(Errno::AGAIN),
                connected => connected,
            }
        }
        // A pidfd is readable once its process has exited, which libxev waits for too:
        // https://github.com/mitchellh/libxev/blob/451a2bc03644c2b70fb28a808313d12989bfa8e3/src/watcher/process.zig#L42-L53
        // https://github.com/mitchellh/libxev/blob/451a2bc03644c2b70fb28a808313d12989bfa8e3/src/watcher/process.zig#L81-L93
        Action::Exited { child } => {
            *held = Some(rustix::process::pidfd_open(*child, PidfdFlags::empty())?);
            Err(Errno::AGAIN)
        }
        _ => Ok(()),
    }
}

/// Performs `action`, or gives `AGAIN` if it would block.
fn tried(action: &mut Action<OwnedFd>, held: &Held) -> rustix::io::Result<Got<OwnedFd>> {
    match action {
        Action::Read { fd, buffer } => {
            let read = || rustix::io::read(file(fd), spare_capacity(buffer));
            retry_on_intr(read).map(Got::Bytes)
        }
        Action::Write { fd, buffer, from } => {
            let write = || rustix::io::write(file(fd), &buffer[*from..]);
            retry_on_intr(write).map(Got::Bytes)
        }
        Action::Accept { listener } => {
            let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
            let accept = || rustix::net::accept_with(file(listener), flags);
            retry_on_intr(accept).map(Got::Opened)
        }
        Action::Connect { .. } => {
            let Some(socket) = held else {
                unreachable!("a connect is tried only once its socket is open")
            };
            sockopt::socket_error(socket)??;
            Ok(Got::Nothing)
        }
        Action::Exited { .. } => Ok(Got::Nothing),
        Action::Timeout { .. } => unreachable!("a timeout is not the epoll's to perform"),
    }
}
