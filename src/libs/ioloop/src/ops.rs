//! What every implementation keeps of the operations that it performs.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::time::Instant;

use rustix::io::Errno;
use rustix::process::Pid;

use crate::Done;

/// Names one operation, and no other that the same [`Io`](crate::Io) ever performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Op(u64);

/// The number that names `op` to a kernel, which [`numbered`] takes back.
pub fn number(op: Op) -> u64 {
    op.0
}

pub fn numbered(number: u64) -> Op {
    Op(number)
}

/// Something open, which its clones and the operations that use it share.
#[derive(Debug)]
pub struct Handle<F>(Rc<Open<F>>);

/// An open descriptor of this process.
pub type Fd = Handle<OwnedFd>;

#[derive(Debug)]
struct Open<F> {
    file: F,
    reading: Cell<bool>,
    writing: Cell<bool>,
}

/// Shares `file`, which an implementation opened or [`adopt`](crate::Machine::adopt)ed.
pub fn handle<F>(file: F) -> Handle<F> {
    let (reading, writing) = (Cell::new(false), Cell::new(false));
    Handle(Rc::new(Open {
        file,
        reading,
        writing,
    }))
}

/// The use of a descriptor by one operation, in one direction. A descriptor takes one in each at a
/// time.
pub struct Claim<F> {
    handle: Handle<F>,
    direction: Direction,
}

#[derive(Clone, Copy)]
pub enum Direction {
    Read,
    Write,
}

/// Claims `direction` of `handle` until the claim is dropped.
pub fn claim<F>(handle: &Handle<F>, direction: Direction) -> Claim<F> {
    assert!(
        !busy(handle, direction).replace(true),
        "a descriptor takes one operation in each direction at a time"
    );
    let handle = handle.clone();
    Claim { handle, direction }
}

fn busy<F>(handle: &Handle<F>, direction: Direction) -> &Cell<bool> {
    match direction {
        Direction::Read => &handle.0.reading,
        Direction::Write => &handle.0.writing,
    }
}

impl<F> Drop for Claim<F> {
    fn drop(&mut self) {
        busy(&self.handle, self.direction).set(false);
    }
}

pub fn file<F>(claim: &Claim<F>) -> &F {
    &claim.handle.0.file
}

impl<F> Clone for Handle<F> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

/// What an operation does, with what it uses.
pub enum Action<F> {
    Read {
        fd: Claim<F>,
        buffer: Vec<u8>,
    },
    Write {
        fd: Claim<F>,
        buffer: Vec<u8>,
        from: usize,
    },
    Accept {
        listener: Claim<F>,
    },
    Connect {
        address: SocketAddr,
    },
    Exited {
        child: Pid,
    },
    Timeout {
        at: Instant,
    },
}

/// What an operation that succeeded gives.
pub enum Got<F> {
    Bytes(usize),
    Opened(F),
    Nothing,
}

impl<F> Action<F> {
    fn done(self, result: io::Result<Got<F>>) -> Done<Handle<F>> {
        let bytes = |got| match got {
            Got::Bytes(bytes) => bytes,
            Got::Opened(_) | Got::Nothing => unreachable!("a transfer gives how much it moved"),
        };
        let opened = |got| match got {
            Got::Opened(file) => handle(file),
            Got::Bytes(_) | Got::Nothing => unreachable!("a new connection gives what it opened"),
        };
        match self {
            Self::Read { buffer, .. } => Done::Read {
                buffer,
                result: result.map(bytes),
            },
            Self::Write { buffer, .. } => Done::Wrote {
                buffer,
                result: result.map(bytes),
            },
            Self::Accept { .. } => Done::Accepted(result.map(opened)),
            Self::Connect { .. } => Done::Connected(result.map(opened)),
            Self::Exited { .. } => Done::Exited(result.map(drop)),
            Self::Timeout { .. } => Done::Timeout(result.map(drop)),
        }
    }
}

pub struct Pending<T, F, H> {
    tag: T,
    pub action: Action<F>,
    /// What the implementation holds for the operation while it is pending.
    pub held: H,
}

pub struct Ops<T, F, H> {
    submitted: u64,
    pending: BTreeMap<Op, Pending<T, F, H>>,
    timeouts: BTreeSet<(Instant, Op)>,
    /// What completed since the turn began, which the next turn hands back.
    finished: VecDeque<Finished<T, F>>,
    /// What is left of what this turn hands back.
    turn: VecDeque<Finished<T, F>>,
}

/// An operation that completed. It keeps its claim until it is handed back, so that no caller finds
/// a descriptor free on one implementation and busy on another.
struct Finished<T, F> {
    tag: T,
    action: Action<F>,
    result: io::Result<Got<F>>,
}

impl<T, F, H> Default for Ops<T, F, H> {
    fn default() -> Self {
        Self {
            submitted: 0,
            pending: BTreeMap::new(),
            timeouts: BTreeSet::new(),
            finished: VecDeque::new(),
            turn: VecDeque::new(),
        }
    }
}

impl<T, F, H: Default> Ops<T, F, H> {
    pub fn submit(&mut self, tag: T, action: Action<F>) -> Op {
        let op = Op(self.submitted);
        self.submitted += 1;
        if let Action::Timeout { at } = action {
            self.timeouts.insert((at, op));
        }
        let held = H::default();
        self.pending.insert(op, Pending { tag, action, held });
        op
    }
}

impl<T, F, H> Ops<T, F, H> {
    pub fn get(&mut self, op: Op) -> Option<&mut Pending<T, F, H>> {
        self.pending.get_mut(&op)
    }

    /// Only for an operation that the implementation hasn't finished.
    pub fn performing(&mut self, op: Op) -> &mut Pending<T, F, H> {
        let Some(pending) = self.pending.get_mut(&op) else {
            unreachable!("{op:?} is performed after it completed")
        };
        pending
    }

    /// Each operation that the implementation performs, which is every one but the timeouts.
    pub fn performed(&self) -> impl Iterator<Item = (Op, &Pending<T, F, H>)> {
        let pending = self.pending.iter().map(|(op, pending)| (*op, pending));
        pending.filter(|(_, pending)| !matches!(pending.action, Action::Timeout { .. }))
    }

    /// Completes `op`, which is pending, for the next turn to hand back.
    pub fn finish(&mut self, op: Op, result: io::Result<Got<F>>) {
        let Some(Pending { tag, action, .. }) = self.pending.remove(&op) else {
            unreachable!("{op:?} completed twice")
        };
        self.finished.push_back(Finished {
            tag,
            action,
            result,
        });
    }

    /// Whether `op` was a timeout, which this cancels.
    pub fn cancel_timeout(&mut self, op: Op) -> bool {
        let Some(&Action::Timeout { at }) = self.pending.get(&op).map(|pending| &pending.action)
        else {
            return false;
        };
        self.timeouts.remove(&(at, op));
        self.finish(op, Err(canceled()));
        true
    }

    /// Completes each timeout that is due by `now`.
    pub fn expire(&mut self, now: Instant) {
        while let Some(&(at, op)) = self.timeouts.first() {
            if at > now {
                break;
            }
            self.timeouts.pop_first();
            self.finish(op, Ok(Got::Nothing));
        }
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        self.timeouts.first().map(|&(at, _)| at)
    }

    pub fn next(&mut self) -> Option<(T, Done<Handle<F>>)> {
        let Finished {
            tag,
            action,
            result,
        } = self.turn.pop_front()?;
        Some((tag, action.done(result)))
    }

    /// Whether something completed since the turn began.
    pub fn has_finished(&self) -> bool {
        !self.finished.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.finished.is_empty() && self.turn.is_empty()
    }

    /// Begins a turn, whose predecessor has handed back everything.
    pub fn begin_turn(&mut self) {
        std::mem::swap(&mut self.turn, &mut self.finished);
    }
}

pub fn canceled() -> io::Error {
    Errno::CANCELED.into()
}
