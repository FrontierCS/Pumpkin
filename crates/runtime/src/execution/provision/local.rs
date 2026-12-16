//! A provider operation on local sockets. Each slot has at most one, and
//! the host performs its socket requests one at a time.

use std::time::Duration;

use placement::Placed;
use provider::operation::{Action, Completion, Input, Peer, Pending, Request as Io, Source};
use provider::{Checkpoint, Created, SandboxId, Undeleted};
use stdx::reactor::Interest;

use super::{Ended, Live, ResultOf};
use crate::execution::cleanup::Reply;
use crate::execution::ledger;
use crate::sandbox::{Inventory, Start};

pub(in crate::execution) struct Job<'p, C> {
    pub wait: Wait,
    pub cancelled: bool,
    pub(super) work: Work<'p, C>,
}

pub(in crate::execution) enum Wait {
    Ready,
    Queued(Io),
    Running,
    Complete(Completion),
    Socket(Interest, Duration),
    Saving,
    Failed(String),
}

impl Wait {
    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(in crate::execution) fn due(&self) -> Option<Duration> {
        match self {
            Self::Ready | Self::Complete(_) | Self::Failed(_) => Some(Duration::ZERO),
            Self::Socket(_, by) => Some(*by),
            Self::Saving | Self::Queued(_) | Self::Running => None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(in crate::execution) fn interest(&self) -> Option<Interest> {
        if let Self::Socket(interest, _) = self {
            Some(*interest)
        } else {
            None
        }
    }
}

pub(super) enum Work<'p, C> {
    Create(Pending<'p, Created>, Start, Option<C>),
    Console(Pending<'p, provider::Console>, String),
    Inspect(Pending<'p, bool>),
    Inventory(Pending<'p, Vec<SandboxId>>),
    Confirm(Pending<'p, ()>),
    Reclaim(Pending<'p, ()>),
    Delete(Pending<'p, ()>, Live),
}

pub(super) enum Advance<C> {
    Write(ledger::Request),
    Done(ResultOf<C>),
}

impl<'p, C> Job<'p, C> {
    pub(super) fn end(self, slot: u64, result: ResultOf<C>) -> Ended<C> {
        let start = match self.work {
            Work::Create(_, start, _) => Some(start),
            _ => None,
        };
        Ended {
            slot,
            cancelled: self.cancelled,
            start,
            result,
        }
    }

    pub(in crate::execution) fn source(&self) -> Option<&Source> {
        match &self.work {
            Work::Create(pending, ..) => pending.source(),
            Work::Console(pending, _) => pending.source(),
            Work::Inspect(pending) => pending.source(),
            Work::Inventory(pending) => pending.source(),
            Work::Confirm(pending) | Work::Reclaim(pending) | Work::Delete(pending, ..) => {
                pending.source()
            }
        }
    }

    pub(in crate::execution) fn peer(&self) -> Option<&'p dyn Peer> {
        match &self.work {
            Work::Create(pending, ..) => pending.peer,
            Work::Console(pending, _) => pending.peer,
            Work::Inspect(pending) => pending.peer,
            Work::Inventory(pending) => pending.peer,
            Work::Confirm(pending) | Work::Reclaim(pending) | Work::Delete(pending, ..) => {
                pending.peer
            }
        }
    }

    pub(in crate::execution) fn request(&mut self) -> Option<Io> {
        if !matches!(self.wait, Wait::Queued(_)) {
            return None;
        }
        let Wait::Queued(request) = std::mem::replace(&mut self.wait, Wait::Running) else {
            unreachable!("only queued provider requests can be dispatched")
        };
        Some(request)
    }

    pub(in crate::execution) fn completed(&mut self, reply: Completion) {
        // Only one request is in flight. A replacement job in the same slot
        // cannot have reached Running before this reply was consumed.
        if matches!(self.wait, Wait::Running) {
            self.wait = Wait::Complete(reply);
        }
    }

    pub(in crate::execution) fn cancel(&mut self) {
        self.cancelled = true;
        if let Wait::Socket(_, by) = &mut self.wait {
            *by = Duration::ZERO;
        } else if let Work::Create(pending, ..) = &self.work
            && pending.connecting()
        {
            // A deferred connection has sent no request and holds no claim.
            self.wait = Wait::Ready;
        }
    }

    pub(in crate::execution) fn inspecting(&self) -> bool {
        matches!(self.work, Work::Inspect(_))
    }

    pub(in crate::execution) fn start(&self) -> Option<&Start> {
        if let Work::Create(_, start, _) = &self.work {
            Some(start)
        } else {
            None
        }
    }

    pub(in crate::execution) fn drain(&mut self) -> bool {
        match self.work {
            Work::Create(..) => {
                // An incomplete send may still need to restore its previous checkpoint.
                self.cancel();
                true
            }
            Work::Console(..) | Work::Inspect(_) => false,
            Work::Delete(..) | Work::Confirm(_) | Work::Reclaim(_) | Work::Inventory(_) => true,
        }
    }

    fn resume(&mut self, now: Duration) -> Result<Input, String> {
        match std::mem::replace(&mut self.wait, Wait::Ready) {
            Wait::Failed(why) => return Err(why),
            Wait::Complete(reply) => return Ok(Input::Complete(now, reply)),
            Wait::Saving | Wait::Queued(_) | Wait::Running => {
                unreachable!("a pending request must complete before the operation resumes")
            }
            Wait::Ready | Wait::Socket(..) => {}
        }
        Ok(if self.cancelled {
            Input::Cancel(now)
        } else {
            Input::Advance(now)
        })
    }

    pub(super) fn step(
        &mut self,
        slot: u64,
        now: Duration,
        placed: &Placed,
        inventory: &mut Inventory,
    ) -> Option<Advance<C>> {
        let input = match self.resume(now) {
            Ok(input) => input,
            Err(why) => return Some(Advance::Done(ResultOf::Created(Err(why)))),
        };
        let step = match &mut self.work {
            Work::Create(pending, start, connection) => match pending.step(input) {
                Action::Checkpoint(Checkpoint::Allocated(_)) if start.claim.is_some() => {
                    let why = pending.checkpoint_failed("duplicate provider creation claim".into());
                    return Some(Advance::Done(ResultOf::Created(Err(why))));
                }
                Action::Checkpoint(at) => {
                    self.wait = Wait::Saving;
                    return Some(Advance::Write(ledger::Request::Socket(
                        slot,
                        start.checkpoint(placed, inventory, at),
                    )));
                }
                action => action.map(|result| {
                    ResultOf::Created(result.and_then(|created| {
                        Ok((
                            created,
                            connection.take().ok_or("missing sandbox listener")?,
                        ))
                    }))
                }),
            },
            Work::Console(pending, reason) => pending.step(input).map(|console| {
                ResultOf::Console(crate::sandbox::startup_error(
                    std::mem::take(reason),
                    console,
                ))
            }),
            Work::Inspect(pending) => pending
                .step(input)
                .map(|r| ResultOf::Inspected(vec![(slot, r)])),
            Work::Inventory(pending) => pending
                .step(input)
                .map(|r| ResultOf::Cleanup(Reply::Listed(r))),
            Work::Confirm(pending) => pending
                .step(input)
                .map(|r| ResultOf::Cleanup(Reply::Checked(r))),
            Work::Reclaim(pending) => pending
                .step(input)
                .map(|r| ResultOf::Cleanup(Reply::Deleted(r))),
            Work::Delete(pending, live) => pending.step(input).map(|r| {
                let deleted = match r {
                    Ok(()) => Ok(()),
                    Err(why) => Undeleted::of(vec![(live.sandbox.clone(), why)]),
                };
                ResultOf::Deleted(live.clone(), deleted)
            }),
        };
        match step {
            Action::Done(result) => Some(Advance::Done(result)),
            Action::Again => None,
            Action::Io(request) => {
                self.wait = Wait::Queued(request);
                None
            }
            Action::Wait(interest, by) => {
                self.wait = Wait::Socket(interest, by);
                None
            }
            Action::Checkpoint(_) => unreachable!("only creation checkpoints ownership"),
        }
    }
}
