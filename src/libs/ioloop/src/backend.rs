//! The part of [`Io`] that every implementation shares: submission, timeouts and turns.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rustix::process::Pid;

use crate::ops::{Action, Direction, Handle, Op, Ops, claim};
use crate::{Done, Io};

/// What tells one implementation of [`Io`] from another.
pub trait Backend {
    type Tag;
    /// What it opens.
    type File;
    /// What it holds for each pending operation.
    type Held: Default;

    fn ops(&mut self) -> &mut Ops<Self::Tag, Self::File, Self::Held>;

    fn now(&self) -> Instant;

    /// Starts `op`, which was just submitted and is no timeout. It may finish `op`.
    fn start(&mut self, op: Op);

    /// Ends `op` early, which is pending and no timeout. It finishes `op`, now or in a later
    /// [`poll`](Self::poll).
    fn stop(&mut self, op: Op);

    /// Looks at every pending operation, and finishes those that are ready. If none is, this waits
    /// for one, for `wait` at most if there is a bound. It may return early.
    fn poll(&mut self, wait: Option<Duration>);
}

fn submit<B: Backend>(backend: &mut B, tag: B::Tag, action: Action<B::File>) -> Op {
    let op = backend.ops().submit(tag, action);
    backend.start(op);
    op
}

impl<B: Backend> Io for B {
    type Tag = B::Tag;
    type Fd = Handle<B::File>;

    fn now(&self) -> Instant {
        Backend::now(self)
    }

    fn read(&mut self, tag: B::Tag, fd: &Self::Fd, buffer: Vec<u8>) -> Op {
        assert!(
            buffer.len() < buffer.capacity(),
            "a read into a full buffer would look like the end of what is read"
        );
        let fd = claim(fd, Direction::Read);
        submit(self, tag, Action::Read { fd, buffer })
    }

    fn write(&mut self, tag: B::Tag, fd: &Self::Fd, buffer: Vec<u8>, from: usize) -> Op {
        assert!(
            from <= buffer.len(),
            "a write from {from} on starts past its buffer's {} bytes",
            buffer.len()
        );
        let fd = claim(fd, Direction::Write);
        submit(self, tag, Action::Write { fd, buffer, from })
    }

    fn accept(&mut self, tag: B::Tag, listener: &Self::Fd) -> Op {
        let listener = claim(listener, Direction::Read);
        submit(self, tag, Action::Accept { listener })
    }

    fn connect(&mut self, tag: B::Tag, address: SocketAddr) -> Op {
        submit(self, tag, Action::Connect { address })
    }

    fn timeout(&mut self, tag: B::Tag, at: Instant) -> Op {
        self.ops().submit(tag, Action::Timeout { at })
    }

    fn exited(&mut self, tag: B::Tag, child: Pid) -> Op {
        submit(self, tag, Action::Exited { child })
    }

    fn cancel(&mut self, op: Op) {
        if self.ops().get(op).is_some() && !self.ops().cancel_timeout(op) {
            self.stop(op);
        }
    }

    // A turn hands back only what had completed when it began, so that what a program submits as
    // it takes them can't extend the turn without end. libxev copies its queue for the same reason:
    // https://github.com/mitchellh/libxev/blob/451a2bc03644c2b70fb28a808313d12989bfa8e3/src/backend/epoll.zig#L371-L376
    fn wait(&mut self) -> Option<(B::Tag, Done<Self::Fd>)> {
        loop {
            if let Some(next) = self.ops().next() {
                return Some(next);
            }
            if self.ops().is_empty() {
                return None;
            }
            let wait = if self.ops().has_finished() {
                Some(Duration::ZERO)
            } else {
                let now = Backend::now(self);
                let at = self.ops().next_timeout();
                at.map(|at| at.saturating_duration_since(now))
            };
            self.poll(wait);
            let now = Backend::now(self);
            self.ops().expire(now);
            self.ops().begin_turn();
        }
    }
}
