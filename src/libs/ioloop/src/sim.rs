//! A simulated machine, on which a seed decides when each operation completes, in what order, and
//! how much of a transfer it does.
//!
//! One [`Sim`] performs the operations of every party that a test connects, so both ends of a
//! connection run on one thread. Its clock moves only when nothing else can happen.
//!
//! No connect goes unanswered, no accept fails and no link stalls, as they may on a machine. A
//! connection that breaks loses what had arrived and wasn't read, which a machine still gives.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::Pid;

use crate::backend::Backend;
use crate::ops::{Action, Claim, Got, Handle, Op, Ops, file, handle};

/// How much one end of a connection holds that nobody has read, as a pipe does by default.
const CAPACITY: usize = 64 * 1024;

/// The least time that an operation takes, so that one submitted again and again moves the clock.
const LEAST: Duration = Duration::from_micros(1);

pub struct Sim<T> {
    now: Instant,
    random: u64,
    options: Options,
    listeners: BTreeMap<SocketAddr, Weak<Backlog>>,
    /// When each child exits, by its ID.
    exits: BTreeMap<i32, Instant>,
    ops: Ops<T, End, Held>,
}

/// What a [`Sim`] may do to an operation.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The most time that an operation takes once it can complete.
    pub latency: Duration,
    /// How many transfers in 1000 break their connection instead.
    pub breaks_per_mille: u32,
}

#[derive(Clone, Copy, Default)]
pub struct Held {
    /// When the operation completes, once it can.
    at: Option<Instant>,
    canceled: bool,
}

/// One end of a connection, or a listener.
#[derive(Debug)]
pub enum End {
    Stream(Stream),
    Listener(Rc<Backlog>),
}

/// The ends of connections that nobody has accepted yet.
type Backlog = RefCell<VecDeque<Stream>>;

#[derive(Debug)]
pub struct Stream {
    incoming: Rc<Bytes>,
    /// What arrives at the other end, which holds it as long as that end is open.
    outgoing: Weak<Bytes>,
    /// Whether the connection broke, which both ends share.
    broken: Rc<Cell<bool>>,
}

/// What arrived at one end of a connection and wasn't read.
#[derive(Debug, Default)]
pub struct Bytes {
    held: RefCell<VecDeque<u8>>,
    /// Whether the other end closed on bytes that it hadn't read. Linux gives an error for that,
    /// once, and gVisor always or never, as the socket is Unix or TCP. So a seed decides.
    reset: Cell<bool>,
}

impl Stream {
    /// The stream that `fd` is an end of, unless it broke.
    fn of(fd: &Claim<End>) -> Result<&Self, Errno> {
        match file(fd) {
            End::Stream(stream) if stream.broken.get() => Err(Errno::CONNRESET),
            End::Stream(stream) => Ok(stream),
            End::Listener(_) => Err(Errno::NOTCONN),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(outgoing) = self.outgoing.upgrade()
            && !self.incoming.held.borrow().is_empty()
        {
            outgoing.reset.set(true);
        }
    }
}

fn connection() -> [Stream; 2] {
    let [one, other] = [(); 2].map(|()| Rc::<Bytes>::default());
    let broken = Rc::<Cell<bool>>::default();
    [(&one, &other), (&other, &one)].map(|(incoming, outgoing)| Stream {
        incoming: Rc::clone(incoming),
        outgoing: Rc::downgrade(outgoing),
        broken: Rc::clone(&broken),
    })
}

/// What an operation can do now.
enum Possible {
    /// Read up to `most` bytes, or find the end if that is none.
    Read {
        incoming: Rc<Bytes>,
        most: usize,
    },
    Write {
        outgoing: Rc<Bytes>,
        most: usize,
    },
    /// Write up to `most` bytes that nobody will read, as the other end has closed.
    WriteAfterClose {
        most: usize,
    },
    Accept(Rc<Backlog>),
    Connect(Rc<Backlog>),
    Exit,
}

impl<T> Sim<T> {
    pub fn new(seed: u64, options: Options) -> Self {
        Self {
            now: Instant::now(),
            random: seed,
            options,
            listeners: BTreeMap::new(),
            exits: BTreeMap::new(),
            ops: Ops::default(),
        }
    }

    /// The two ends of a new connection.
    pub fn pair() -> [Handle<End>; 2] {
        connection().map(|end| handle(End::Stream(end)))
    }

    /// Listens at `address`, in place of whatever did.
    pub fn listen(&mut self, address: SocketAddr) -> Handle<End> {
        let backlog = Rc::default();
        self.listeners.insert(address, Rc::downgrade(&backlog));
        handle(End::Listener(backlog))
    }

    /// Until this names it, a child is one that doesn't exist, whose exit can't be waited for.
    pub fn exits(&mut self, child: Pid, at: Instant) {
        self.exits.insert(child.as_raw_pid(), at);
    }

    /// A number below `bound`, which is above 0.
    fn below(&mut self, bound: u64) -> u64 {
        // Vigna's SplitMix64: https://prng.di.unimi.it/splitmix64.c
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.random;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % bound
    }

    /// From 1 to `most`, which is above 0.
    fn some_of(&mut self, most: usize) -> usize {
        let picked = self.below(most as u64);
        usize::try_from(picked).map_or(most, |picked| picked + 1)
    }

    fn latency(&mut self) -> Duration {
        let most = u64::try_from(self.options.latency.as_nanos()).unwrap_or(u64::MAX);
        LEAST + Duration::from_nanos(self.below(most.max(1)))
    }

    /// What `op` can do now, if it needn't wait for something to happen.
    fn possible(&mut self, op: Op) -> Result<Option<Possible>, Errno> {
        Ok(match &self.ops.performing(op).action {
            Action::Read { fd, buffer } => {
                let stream = Stream::of(fd)?;
                let incoming = Rc::clone(&stream.incoming);
                let held = incoming.held.borrow().len();
                let most = held.min(buffer.capacity() - buffer.len());
                let ends = stream.outgoing.strong_count() == 0;
                (held > 0 || ends).then_some(Possible::Read { incoming, most })
            }
            Action::Write { fd, buffer, from } => {
                let left = buffer.len() - from;
                let Some(outgoing) = Stream::of(fd)?.outgoing.upgrade() else {
                    return Ok(Some(Possible::WriteAfterClose { most: left }));
                };
                let room = CAPACITY - outgoing.held.borrow().len();
                let most = room.min(left);
                (room > 0).then_some(Possible::Write { outgoing, most })
            }
            Action::Accept { listener } => {
                let End::Listener(backlog) = file(listener) else {
                    return Err(Errno::INVAL);
                };
                let waits = backlog.borrow().is_empty();
                (!waits).then(|| Possible::Accept(Rc::clone(backlog)))
            }
            Action::Connect { address } => {
                let listener = self.listeners.get(address).and_then(Weak::upgrade);
                Some(Possible::Connect(listener.ok_or(Errno::CONNREFUSED)?))
            }
            Action::Exited { child } => {
                let at = (self.exits.get(&child.as_raw_pid())).ok_or(Errno::SRCH)?;
                (*at <= self.now).then_some(Possible::Exit)
            }
            Action::Timeout { .. } => unreachable!("a timeout is not the machine's to perform"),
        })
    }

    /// Completes `op` if it can and its time has come.
    fn attempt(&mut self, op: Op) {
        let possible = self.possible(op).transpose();
        let Held { at, canceled } = self.ops.performing(op).held;
        if possible.is_none() && !canceled {
            return;
        }
        let at = at.unwrap_or_else(|| self.now + self.latency());
        self.ops.performing(op).held.at = Some(at);
        if at > self.now {
            return;
        }
        // A cancel comes too late for half of what could complete.
        let result = match possible {
            Some(possible) if !canceled || self.below(2) == 0 => {
                possible.and_then(|possible| self.perform(op, possible))
            }
            _ => Err(Errno::CANCELED),
        };
        self.ops.finish(op, result.map_err(Into::into));
    }

    fn perform(&mut self, op: Op, possible: Possible) -> Result<Got<End>, Errno> {
        if let Possible::Read { most: 1.., .. } | Possible::Write { most: 1.., .. } = possible
            && self.below(1000) < u64::from(self.options.breaks_per_mille)
        {
            if let Action::Read { fd, .. } | Action::Write { fd, .. } =
                &self.ops.performing(op).action
            {
                Stream::of(fd)?.broken.set(true);
            }
            return Err(Errno::CONNRESET);
        }
        Ok(match possible {
            Possible::Read { incoming, most: 0 } => {
                if incoming.reset.take() && self.below(2) == 0 {
                    return Err(Errno::CONNRESET);
                }
                Got::Bytes(0)
            }
            Possible::Write { most: 0, .. } => Got::Bytes(0),
            Possible::Read { incoming, most } => {
                let moved = self.some_of(most);
                if let Action::Read { buffer, .. } = &mut self.ops.performing(op).action {
                    buffer.extend(incoming.held.borrow_mut().drain(..moved));
                }
                Got::Bytes(moved)
            }
            Possible::Write { outgoing, most } => {
                let moved = self.some_of(most);
                if let Action::Write { buffer, from, .. } = &self.ops.performing(op).action {
                    let sent = &buffer[*from..][..moved];
                    outgoing.held.borrow_mut().extend(sent);
                }
                Got::Bytes(moved)
            }
            // A Unix socket and a pipe fail at once. TCP may take writes until it hears that the
            // other end is gone.
            Possible::WriteAfterClose { most } => match self.below(3) {
                0 => return Err(Errno::PIPE),
                1 => return Err(Errno::CONNRESET),
                _ => Got::Bytes(if most == 0 { 0 } else { self.some_of(most) }),
            },
            Possible::Accept(backlog) => {
                let accepted = backlog.borrow_mut().pop_front();
                Got::Opened(End::Stream(accepted.ok_or(Errno::AGAIN)?))
            }
            Possible::Connect(backlog) => {
                let [near, far] = connection();
                backlog.borrow_mut().push_back(far);
                Got::Opened(End::Stream(near))
            }
            Possible::Exit => Got::Nothing,
        })
    }

    /// When something next changes, after now.
    fn next_change(&self) -> Option<Instant> {
        let changes = (self.ops.performed()).filter_map(|(_, pending)| match &pending.action {
            Action::Exited { child } if pending.held.at.is_none() => {
                self.exits.get(&child.as_raw_pid()).copied()
            }
            _ => pending.held.at,
        });
        changes.filter(|at| *at > self.now).min()
    }
}

impl<T> Backend for Sim<T> {
    type Tag = T;
    type File = End;
    type Held = Held;

    fn ops(&mut self) -> &mut Ops<T, End, Held> {
        &mut self.ops
    }

    fn now(&self) -> Instant {
        self.now
    }

    /// Every operation starts once a poll first looks at it.
    fn start(&mut self, _: Op) {}

    fn stop(&mut self, op: Op) {
        let held = &mut self.ops.performing(op).held;
        if !held.canceled {
            let (at, canceled) = (None, true);
            *held = Held { at, canceled };
        }
    }

    #[expect(
        clippy::panic,
        reason = "a test that would hang without end fails here instead"
    )]
    fn poll(&mut self, wait: Option<Duration>) {
        let until = wait.map(|wait| self.now + wait);
        loop {
            let now = self.now;
            let due = |held: Held| held.at.is_none_or(|at| at <= now);
            let mut left: Vec<Op> = (self.ops.performed())
                .filter_map(|(op, pending)| due(pending.held).then_some(op))
                .collect();
            while !left.is_empty() {
                let index = self.some_of(left.len()) - 1;
                self.attempt(left.swap_remove(index));
            }
            if self.ops.has_finished() || until.is_some_and(|until| until <= self.now) {
                return;
            }
            let next = match (self.next_change(), until) {
                (Some(change), Some(until)) => change.min(until),
                (Some(at), None) | (None, Some(at)) => at,
                (None, None) => panic!(
                    "every operation waits for something that nothing pending will bring: expected \
                     the test to keep each party going, or to end what it leaves"
                ),
            };
            // A machine may wake late, and finds all that is due by then. It wakes on time often
            // enough that a program also sees each thing alone.
            self.now = match self.below(4) {
                0 => next + self.latency(),
                _ => next,
            };
        }
    }
}
