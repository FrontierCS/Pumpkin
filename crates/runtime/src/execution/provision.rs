//! The same create and delete operations run on a real service socket or
//! a simulated connection. Only the host knows how to wait for each one.

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use placement::{Placed, Placement};
use provider::operation::{Action, Completion, Input, Peer, Pending, Request as Io, Source, Time};
use provider::{Checkpoint, Create, Created, RunTag, SandboxId, Undeleted};
use schema::ir::Name;
use schema::sandbox::SocketDial;
use schema::workflow::RoleId;
use stdx::reactor::Interest;

use super::cleanup::{Reply, Request};
use super::{Ready, Which, ledger};
use crate::sandbox::{Inventory, Plans, Saved, Start};

pub(super) struct Provision<'p, C> {
    pub listeners: super::listener::Listeners,
    pub plans: Plans<'p>,
    pub active: BTreeMap<u64, Job<'p, C>>,
    pub inventory: Inventory,
    pub(super) persisting: BTreeMap<u64, ledger::Assigned<C>>,
    pub waiting: BTreeMap<u64, Watch>,
    pub draining: bool,
}

// Startup failures have no remaining caller. The sweep owns late allocations,
// but every failed deletion must still reach the caller.
pub(super) fn drained(completions: Vec<Ready>) -> Result<(), String> {
    let mut settled = Ok(());
    for item in completions {
        match item {
            Ready::Deleted(_, result) | Ready::WorkFinished(result) | Ready::Published(result) => {
                settled = crate::failed_also(settled, result);
            }
            Ready::StartFailed(..) | Ready::ReleaseFailedStart(..) | Ready::AdmissionFailed(..) => {
            }
            _ => unreachable!("only provider and record completions can drain"),
        }
    }
    settled
}

#[derive(Clone)]
pub(super) struct Live {
    pub which: Which,
    pub sandbox: SandboxId,
}

pub(super) struct Watch {
    pub by: Duration,
    due: Duration,
    between: Duration,
    provider: Name,
    failed: Option<String>,
}

impl Watch {
    pub(super) fn reason(self, error: &io::Error) -> String {
        match self.failed {
            Some(failed) if error.kind() == io::ErrorKind::TimedOut => {
                format!("{error}; the last list of its provider failed: {failed}")
            }
            _ => error.to_string(),
        }
    }
}

pub(super) struct Job<'p, C> {
    pub wait: Wait,
    pub cancelled: bool,
    work: Work<'p, C>,
}

pub(super) enum Wait {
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
    pub(super) fn due(&self) -> Option<Duration> {
        match self {
            Self::Ready | Self::Complete(_) | Self::Failed(_) => Some(Duration::ZERO),
            Self::Socket(_, by) => Some(*by),
            Self::Saving | Self::Queued(_) | Self::Running => None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(super) fn interest(&self) -> Option<Interest> {
        if let Self::Socket(interest, _) = self {
            Some(*interest)
        } else {
            None
        }
    }
}

enum Work<'p, C> {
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

pub(super) enum ResultOf<C> {
    Created(Result<(Created, C), String>),
    Inspected(Vec<(u64, Result<bool, String>)>),
    Console(String),
    Cleanup(Reply),
    Deleted(Live, Result<(), Undeleted>),
}

impl<'p, C> Provision<'p, C> {
    pub(super) fn new(plans: Plans<'p>, inventory: Inventory) -> Self {
        Self {
            listeners: super::listener::Listeners::default(),
            plans,
            active: BTreeMap::new(),
            inventory,
            persisting: BTreeMap::new(),
            waiting: BTreeMap::new(),
            draining: false,
        }
    }

    pub(super) fn watch(&mut self, id: u64, by: Duration, now: Duration, on: &Placement) {
        let between = Duration::from_secs(15).min(on.startup / 40);
        super::register(
            &mut self.waiting,
            id,
            Watch {
                by,
                due: now.saturating_add(between),
                between,
                provider: on.provider.clone(),
                failed: None,
            },
        );
    }

    pub(super) fn next_look<T>(&self, listings: &BTreeMap<Name, T>) -> Option<(u64, Duration)> {
        self.waiting
            .iter()
            .filter(|(id, watch)| {
                !self.active.contains_key(id) && !listings.contains_key(&watch.provider)
            })
            .map(|(&id, watch)| (id, watch.due))
            .min_by_key(|(_, due)| *due)
    }

    // A listing can only speak for starts waiting on this provider when it was requested.
    pub(super) fn batch(&self, on: &Name, live: &BTreeMap<u64, Live>) -> Vec<(u64, SandboxId)> {
        self.waiting
            .iter()
            .filter(|(_, watch)| &watch.provider == on)
            .map(|(&slot, _)| (slot, live[&slot].sandbox.clone()))
            .collect()
    }

    // Slots are never reused. Admission or cancellation removes the watch even
    // when another sandbox still needs the pending listing.
    pub(super) fn looked(
        &mut self,
        id: u64,
        now: Duration,
        ended: Result<bool, String>,
    ) -> Option<String> {
        let watch = self.waiting.get_mut(&id)?;
        if now >= watch.by {
            return None;
        }
        if matches!(ended, Ok(true)) {
            self.waiting.remove(&id);
            return Some("it ended before it met the gateway: expected its `sandboxd` to run until it connects".into());
        }
        watch.failed = ended.err();
        watch.due = now.saturating_add(watch.between);
        None
    }

    pub(super) fn stopped(&mut self, id: u64, now: Duration) -> Option<String> {
        let watch = self.waiting.remove(&id)?;
        Some(if now >= watch.by {
            watch.reason(&io::Error::new(
                io::ErrorKind::TimedOut,
                "the sandbox did not connect by its startup deadline",
            ))
        } else {
            "the sandbox was stopped during admission".into()
        })
    }

    pub(super) fn create(
        &mut self,
        id: u64,
        which: Which,
        request: &Create,
        dial: SocketDial,
        connection: C,
        time: Time,
    ) -> Result<(), String> {
        let began = time.now;
        let by = time.by;
        let pending = self.plans[&which.role()].create(request, dial, time)?;
        self.insert(
            id,
            Work::Create(pending, Start::new(which, began, by), Some(connection)),
        )
    }

    pub(super) fn socket_saved(&mut self, id: u64, saved: Saved) -> Result<(), String> {
        let job = self.active.get_mut(&id).ok_or("missing local checkpoint")?;
        assert!(matches!(job.wait, Wait::Saving));
        let Work::Create(pending, start, _) = &mut job.work else {
            unreachable!("only a launch can be waiting for a checkpoint")
        };
        job.wait = match start.saved(saved) {
            Ok(()) => Wait::Ready,
            Err(why) => Wait::Failed(pending.checkpoint_failed(why)),
        };
        Ok(())
    }

    pub(super) fn cleanup(
        &mut self,
        id: u64,
        role: RoleId,
        run: &RunTag,
        now: Duration,
        request: Request<'_>,
    ) -> Result<(), String> {
        let plan = &self.plans[&role];
        let work = match request {
            Request::List => Work::Inventory(plan.inventory(run, now)?),
            Request::Locate(_) => return Err("this plan cannot locate a launch by name".into()),
            Request::Confirm(claim) => {
                let token = claim.operation().ok_or("missing claim evidence")?;
                Work::Confirm(plan.confirm(run, &claim.id, token, now)?)
            }
            Request::Delete(id) => Work::Reclaim(plan.delete(run, id, now)?),
        };
        self.insert(id, work)
    }

    pub(super) fn diagnose(
        &mut self,
        id: u64,
        live: &Live,
        reason: &str,
        run: &RunTag,
        now: Duration,
        remote: impl FnOnce(String) -> Result<(), String>,
    ) -> Result<Option<Ready>, String> {
        let reason = format!("sandbox {}: {reason}", live.sandbox.as_str());
        let failed = matches!(live.which, Which::Agent(_) | Which::Shared(_))
            .then(|| Ready::ReleaseFailedStart(id, reason.clone()));
        if let Some(plan) = self.plans.get(&live.which.role()) {
            let pending = match plan.console(run, &live.sandbox, now) {
                Ok(pending) => pending,
                Err(error) => {
                    let message = crate::sandbox::startup_error(reason, Err(error));
                    return Ok(Some(Ready::AdmissionFailed(id, message)));
                }
            };
            self.insert(id, Work::Console(pending, reason))?;
        } else {
            remote(reason)?;
        }
        Ok(failed)
    }

    pub(super) fn inspect(&mut self, id: u64, live: &Live, time: Time) -> Result<(), String> {
        let now = time.now;
        match self.plans[&live.which.role()].ended(&live.sandbox, time) {
            Ok(pending) => self.insert(id, Work::Inspect(pending)),
            Err(error) => {
                self.looked(id, now, Err(error));
                Ok(())
            }
        }
    }

    pub(super) fn delete(
        &mut self,
        id: u64,
        live: Live,
        run: &RunTag,
        began: Duration,
        placed: &Placed,
        logged: &mut Vec<crate::Entry>,
    ) -> Result<Option<ledger::Request>, String> {
        match self.plans[&live.which.role()].delete(run, &live.sandbox, began) {
            Ok(pending) => {
                self.insert(id, Work::Delete(pending, live))?;
                Ok(None)
            }
            Err(why) => {
                let deleted = Undeleted::of(vec![(live.sandbox.clone(), why)]);
                let removals =
                    self.inventory
                        .after_delete(placed, logged, live.which, &live.sandbox, deleted);
                Ok(Some(ledger::Request::Deleted(id, removals)))
            }
        }
    }

    fn insert(&mut self, id: u64, work: Work<'p, C>) -> Result<(), String> {
        let std::collections::btree_map::Entry::Vacant(slot) = self.active.entry(id) else {
            return Err("the sandbox already has a pending provider operation".into());
        };
        slot.insert(Job {
            work,
            cancelled: false,
            wait: Wait::Ready,
        });
        Ok(())
    }
}

impl<'p, C> Job<'p, C> {
    pub(super) fn source(&self) -> Option<&Source> {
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

    pub(super) fn peer(&self) -> Option<&'p dyn Peer> {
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

    pub(super) fn request(&mut self) -> Option<Io> {
        if !matches!(self.wait, Wait::Queued(_)) {
            return None;
        }
        let Wait::Queued(request) = std::mem::replace(&mut self.wait, Wait::Running) else {
            unreachable!("only queued provider requests can be dispatched")
        };
        Some(request)
    }

    pub(super) fn completed(&mut self, reply: Completion) {
        // Only one request is in flight. A replacement job in the same slot
        // cannot have reached Running before this reply was consumed.
        if matches!(self.wait, Wait::Running) {
            self.wait = Wait::Complete(reply);
        }
    }

    pub(super) fn cancel(&mut self) {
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

    pub(super) fn inspecting(&self) -> bool {
        matches!(self.work, Work::Inspect(_))
    }

    pub(super) fn start(&self) -> Option<&Start> {
        if let Work::Create(_, start, _) = &self.work {
            Some(start)
        } else {
            None
        }
    }

    pub(super) fn into_start(self) -> Option<Start> {
        if let Work::Create(_, start, _) = self.work {
            Some(start)
        } else {
            None
        }
    }

    pub(super) fn drain(&mut self) -> bool {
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
