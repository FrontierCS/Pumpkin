//! Provisioning decisions shared by Linux and simulation. The same create,
//! inspect and delete operations run on a real service or a simulated peer.
//! Only the host knows how to wait for each one.

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use placement::Placed;
use provider::operation::{Action, Completion, Input, Peer, Pending, Request as Io, Source, Time};
use provider::{Checkpoint, Create, Created, RunTag, SandboxId, Undeleted};
use schema::ir::Name;
use schema::sandbox::SocketDial;
use schema::workflow::RoleId;
use stdx::reactor::Interest;

use super::cleanup::{Cleanup, Progress, Reply, Request};
use super::commands::{self, Spawn};
use super::{Ready, Which, ledger, register};
use crate::Entry;
use crate::record::claim::Ownership;
use crate::sandbox::{Control, Controls, Inventory, Saved, Start};

pub(super) struct Provision<'p, C> {
    pub placed: &'p Placed,
    pub run: RunTag,
    controls: Controls<'p>,
    pub listeners: super::listener::Listeners,
    /// Operations on local sockets, by slot.
    pub active: BTreeMap<u64, Job<'p, C>>,
    /// Provider commands, by handle.
    pub commands: BTreeMap<u64, commands::Job<'p, C>>,
    next_command: u64,
    inspections: BTreeMap<Name, u64>,
    pub inventory: Inventory,
    pub(super) persisting: BTreeMap<u64, ledger::Assigned<C>>,
    pub waiting: BTreeMap<u64, Watch>,
    pub live: BTreeMap<u64, Live>,
    pub cleanup: Option<Box<Cleanup>>,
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

enum Advance<C> {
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

/// A provider operation that finished, removed from its table.
pub(super) struct Ended<C> {
    pub slot: u64,
    cancelled: bool,
    start: Option<Start>,
    pub result: ResultOf<C>,
}

pub(super) enum Turn<C> {
    Spawn(Spawn),
    Ended(Ended<C>),
}

impl<'p, C: 'p> Provision<'p, C> {
    pub(super) fn new(
        placed: &'p Placed,
        run: RunTag,
        controls: Controls<'p>,
        inventory: Inventory,
    ) -> Self {
        Self {
            placed,
            run,
            controls,
            listeners: super::listener::Listeners::default(),
            active: BTreeMap::new(),
            commands: BTreeMap::new(),
            next_command: 0,
            inspections: BTreeMap::new(),
            inventory,
            persisting: BTreeMap::new(),
            waiting: BTreeMap::new(),
            live: BTreeMap::new(),
            cleanup: None,
            draining: false,
        }
    }

    pub(super) fn control(&self, role: RoleId) -> &Control<'p> {
        self.controls.get(role)
    }

    pub(super) fn submit(&mut self, job: commands::Job<'p, C>) -> u64 {
        // Launch records name the slot, so each slot launches once.
        assert!(job.start().is_none() || self.launching(job.slot).is_none());
        let handle = self.next_command;
        self.next_command += 1;
        register(&mut self.commands, handle, job);
        handle
    }

    fn watch(&mut self, id: u64, by: Duration, now: Duration) {
        let on = self.placed.placement(self.live[&id].which.role());
        let between = Duration::from_secs(15).min(on.startup / 40);
        register(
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

    fn next_look(&self) -> Option<(u64, Duration)> {
        self.waiting
            .iter()
            .filter(|(id, watch)| {
                !self.active.contains_key(id) && !self.inspections.contains_key(&watch.provider)
            })
            .map(|(&id, watch)| (id, watch.due))
            .min_by_key(|(_, due)| *due)
    }

    // A listing can only speak for starts waiting on this provider when it was requested.
    fn look(&mut self, id: u64, time: Time) -> Result<Vec<u64>, String> {
        let live = &self.live[&id];
        let role = live.which.role();
        match self.controls.get(role) {
            Control::Local(plan) => {
                let now = time.now;
                match plan.ended(&live.sandbox, time) {
                    Ok(pending) => self.insert(id, Work::Inspect(pending))?,
                    Err(error) => {
                        self.looked(id, now, Err(error));
                    }
                }
            }
            &Control::Remote(service) => {
                let on = &self.placed.placement(role).provider;
                let slots: Vec<_> = self
                    .waiting
                    .iter()
                    .filter(|(_, watch)| &watch.provider == on)
                    .map(|(&slot, _)| (slot, self.live[&slot].sandbox.clone()))
                    .collect();
                let looked = slots.iter().map(|&(slot, _)| slot).collect();
                let job = commands::Job::inspect(id, role, service, &self.run, slots);
                let handle = self.submit(job);
                register(&mut self.inspections, on.clone(), handle);
                return Ok(looked);
            }
        }
        Ok(vec![id])
    }

    // Slots are never reused. Admission or cancellation removes the watch even
    // when another sandbox still needs the pending listing.
    fn looked(&mut self, id: u64, now: Duration, ended: Result<bool, String>) -> Option<String> {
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

    fn stopped(&mut self, id: u64, now: Duration) -> Option<String> {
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
        let Control::Local(plan) = self.controls.get(which.role()) else {
            unreachable!("only a local provider binds a listener before creation")
        };
        let pending = plan.create(request, dial, time)?;
        self.insert(
            id,
            Work::Create(pending, Start::new(which, began, by), Some(connection)),
        )
    }

    fn socket_saved(&mut self, id: u64, saved: Saved) -> Result<(), String> {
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

    fn sweep(
        &mut self,
        id: u64,
        role: RoleId,
        now: Duration,
        request: Request<'_>,
    ) -> Result<(), String> {
        let run = &self.run;
        let work = match self.controls.get(role) {
            &Control::Remote(service) => {
                let job = commands::Job::cleanup(id, role, service, run, request)?;
                self.submit(job);
                return Ok(());
            }
            Control::Local(plan) => match request {
                Request::List => Work::Inventory(plan.inventory(run, now)?),
                Request::Locate(_) => {
                    return Err("this plan cannot locate a launch by name".into());
                }
                Request::Confirm(claim) => {
                    let token = claim.operation().ok_or("missing claim evidence")?;
                    Work::Confirm(plan.confirm(run, &claim.id, token, now)?)
                }
                Request::Delete(id) => Work::Reclaim(plan.delete(run, id, now)?),
            },
        };
        self.insert(id, work)
    }

    fn diagnose(&mut self, id: u64, reason: &str, now: Duration) -> Result<Option<Ready>, String> {
        let live = self.live.get(&id).ok_or("missing sandbox registration")?;
        let reason = format!("sandbox {}: {reason}", live.sandbox.as_str());
        let failed = matches!(live.which, Which::Agent(_) | Which::Shared(_))
            .then(|| Ready::ReleaseFailedStart(id, reason.clone()));
        let role = live.which.role();
        match self.controls.get(role) {
            Control::Local(plan) => match plan.console(&self.run, &live.sandbox, now) {
                Ok(pending) => self.insert(id, Work::Console(pending, reason))?,
                Err(error) => {
                    let message = crate::sandbox::startup_error(reason, Err(error));
                    return Ok(Some(Ready::AdmissionFailed(id, message)));
                }
            },
            &Control::Remote(service) => {
                let job =
                    commands::Job::console(id, role, service, &self.run, &live.sandbox, reason);
                self.submit(job);
            }
        }
        Ok(failed)
    }

    fn delete(
        &mut self,
        id: u64,
        began: Duration,
        logged: &mut Vec<Entry>,
    ) -> Result<Option<ledger::Request>, String> {
        let live = self
            .live
            .remove(&id)
            .ok_or_else(|| format!("unknown sandbox {id}"))?;
        let role = live.which.role();
        self.inventory
            .deleting(self.placed, live.which, &live.sandbox);
        match self.controls.get(role) {
            &Control::Remote(service) => {
                self.submit(commands::Job::delete(id, service, &self.run, live));
            }
            Control::Local(plan) => match plan.delete(&self.run, &live.sandbox, began) {
                Ok(pending) => self.insert(id, Work::Delete(pending, live))?,
                Err(why) => {
                    let deleted = Undeleted::of(vec![(live.sandbox.clone(), why)]);
                    let removals = self.inventory.after_delete(
                        self.placed,
                        logged,
                        live.which,
                        &live.sandbox,
                        deleted,
                    );
                    return Ok(Some(ledger::Request::Deleted(id, removals)));
                }
            },
        }
        Ok(None)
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

    fn launching(&mut self, id: u64) -> Option<(u64, &mut commands::Job<'p, C>)> {
        let (&handle, job) = self
            .commands
            .iter_mut()
            .find(|(_, job)| job.slot == id && job.start().is_some())?;
        Some((handle, job))
    }

    // An unsent remote launch needs no command to stop. Its job resolves the
    // cancellation on its next turn.
    fn cancel_start(&mut self, id: u64) -> Option<u64> {
        if let Some(job) = self.active.get_mut(&id) {
            job.cancel();
            return None;
        }
        let (handle, job) = self.launching(id)?;
        let mut stop = false;
        job.cancel(|| stop = true);
        stop.then_some(handle)
    }

    /// Stops admission work for the drain and returns the commands to stop.
    pub(super) fn begin_drain(&mut self) -> Vec<u64> {
        self.draining = true;
        self.listeners.drain();
        self.inspections.clear();
        self.active.retain(|_, job| job.drain());
        let mut stopped = Vec::new();
        self.commands
            .retain(|&handle, job| job.drain(|| stopped.push(handle)));
        stopped
    }

    fn cancel_inspections(&mut self) -> Vec<u64> {
        let mut stopped = Vec::new();
        for (_, handle) in std::mem::take(&mut self.inspections) {
            if self
                .commands
                .remove(&handle)
                .is_some_and(|job| job.due().is_none())
            {
                stopped.push(handle);
            }
        }
        stopped
    }
}

pub(super) struct Parts<'a, 'p, C> {
    pub provision: &'a mut Provision<'p, C>,
    pub logged: &'a mut Vec<Entry>,
}

/// The provisioning transitions that simulation traces.
pub(super) enum Note<'a> {
    /// Creation returned an ID that no saved claim had recorded as allocated.
    Created(u64, &'a Live),
    Inspect(u64),
    Console(u64),
    Delete(u64),
}

/// Linux and simulation make the same provisioning decisions. The host
/// supplies the I/O that saves records, meets sandboxes and stops commands.
pub(super) trait Provisioner<'p>: super::Io {
    type Connection: 'p;

    fn parts(&mut self) -> Parts<'_, 'p, Self::Connection>;
    fn time(&self, by: Duration) -> Time;
    /// Queues a record write. The host applies its reply to the inventory
    /// and passes it to [`Self::received`].
    fn save(&mut self, request: ledger::Request) -> Result<(), String>;
    fn saving(&self) -> bool;
    fn connect(&mut self, id: u64, connection: Self::Connection) -> Result<(), String>;
    /// Ends the slot's admission and session I/O. Repeating it does nothing.
    fn withdraw(&mut self, id: u64) -> Result<(), String>;
    /// Releases what the host watches for a local operation removed before it ended.
    fn unwatch(&mut self, id: u64) -> Result<(), String>;
    /// Stops a running provider command. A remaining job still receives its output.
    fn stop(&mut self, handle: u64);
    fn note(&mut self, _: Note<'_>) {}

    fn provision(&mut self) -> &mut Provision<'p, Self::Connection> {
        self.parts().provision
    }

    fn register(
        &mut self,
        id: u64,
        made: ledger::Registration<Self::Connection>,
    ) -> Result<Option<Ready>, String> {
        let ledger::Assigned {
            live,
            by,
            allocated,
            connection,
        } = match made {
            Ok(assigned) => assigned,
            Err(failure) => {
                self.provision().listeners.close(id);
                self.withdraw(id)?;
                return Ok(Some(Ready::StartFailed(id, failure)));
            }
        };
        if !allocated {
            self.note(Note::Created(id, &live));
        }
        let provision = self.provision();
        if provision.draining {
            return Ok(None);
        }
        register(&mut provision.live, id, live);
        if let Err(reason) = connection.and_then(|connection| self.connect(id, connection)) {
            return self.dispose(id, &reason);
        }
        let now = self.now();
        self.provision().watch(id, by, now);
        Ok(None)
    }

    fn dispose(&mut self, id: u64, reason: &str) -> Result<Option<Ready>, String> {
        self.provision().listeners.close(id);
        self.withdraw(id)?;
        self.note(Note::Console(id));
        let now = self.now();
        self.provision().diagnose(id, reason, now)
    }

    fn delete(&mut self, id: u64) -> Result<(), String> {
        // After interruption the sweep owns all remaining sandboxes.
        if self.provision().draining {
            return Ok(());
        }
        self.note(Note::Delete(id));
        self.provision().listeners.close(id);
        let now = self.now();
        let Parts { provision, logged } = self.parts();
        if let Some(request) = provision.delete(id, now, logged)? {
            self.save(request)?;
        }
        Ok(())
    }

    /// Stops a slot's admission and any start still pending.
    fn cancel(&mut self, id: u64) -> Result<Vec<Ready>, String> {
        let mut ready = Vec::from_iter(self.provision().listeners.cancel(id));
        self.withdraw(id)?;
        self.cancel_inspection(id)?;
        let provision = self.provision();
        provision.cancel_admission(id);
        if let Some(handle) = provision.cancel_start(id) {
            self.stop(handle);
        }
        let now = self.now();
        if let Some(reason) = self.provision().stopped(id, now) {
            ready.extend(self.dispose(id, &reason)?);
        }
        Ok(ready)
    }

    fn cancel_inspection(&mut self, id: u64) -> Result<(), String> {
        let provision = self.provision();
        if provision.active.get(&id).is_some_and(Job::inspecting) {
            provision.active.remove(&id);
            self.unwatch(id)?;
        }
        Ok(())
    }

    /// Starts the next inspection that is due. Returns the time until one is.
    fn look(&mut self) -> Result<Option<Duration>, String> {
        let now = self.now();
        let provision = self.provision();
        let Some((id, due)) = provision.next_look() else {
            return Ok(None);
        };
        let left = due.saturating_sub(now);
        if !left.is_zero() {
            return Ok(Some(left));
        }
        let by = provision.waiting[&id].by;
        let time = self.time(by);
        for slot in self.provision().look(id, time)? {
            self.note(Note::Inspect(slot));
        }
        Ok(Some(Duration::ZERO))
    }

    fn finished(
        &mut self,
        ended: Ended<Self::Connection>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        let Ended {
            slot: id,
            cancelled,
            start,
            result,
        } = ended;
        let now = self.now();
        match result {
            ResultOf::Created(result) => {
                let start = start.ok_or("missing launch state")?;
                let Parts { provision, logged } = self.parts();
                match provision.created(id, start, now, cancelled, result, logged)? {
                    ledger::Next::Persist(write) => self.save(write)?,
                    ledger::Next::Registered(made) => ready.extend(self.register(id, made)?),
                }
            }
            ResultOf::Inspected(listed) => {
                for (slot, ended) in listed {
                    if let Some(reason) = self.provision().looked(slot, now, ended) {
                        ready.extend(self.dispose(slot, &reason)?);
                    }
                }
            }
            ResultOf::Cleanup(reply) => {
                let provision = self.provision();
                let mut cleanup = provision
                    .cleanup
                    .take()
                    .ok_or("unexpected cleanup result")?;
                cleanup.complete(reply, &provision.inventory);
                ready.extend(self.advance_sweep(cleanup)?.map(Ready::WorkFinished));
            }
            ResultOf::Deleted(live, deleted) => {
                let Parts { provision, logged } = self.parts();
                let removals = provision.inventory.after_delete(
                    provision.placed,
                    logged,
                    live.which,
                    &live.sandbox,
                    deleted,
                );
                self.save(ledger::Request::Deleted(id, removals))?;
            }
            ResultOf::Console(reason) => ready.push(Ready::AdmissionFailed(id, reason)),
        }
        Ok(())
    }

    /// Advances a due provider command. Returns the command it asks the host
    /// to run, or the result for the host to pass to [`Self::finished`].
    fn advance_command(&mut self, handle: u64) -> Result<Option<Turn<Self::Connection>>, String> {
        let now = self.now();
        let provision = self.provision();
        let job = provision
            .commands
            .get_mut(&handle)
            .ok_or("missing provider command")?;
        let Some(action) = job.advance(now, provision.placed, &mut provision.inventory) else {
            return Ok(None);
        };
        Ok(match action {
            commands::Action::Run(spawn) => Some(Turn::Spawn(spawn)),
            commands::Action::Write(request) => {
                self.save(request)?;
                None
            }
            commands::Action::Done(result) => {
                let job = provision
                    .commands
                    .remove(&handle)
                    .ok_or("missing provider command")?;
                provision
                    .inspections
                    .retain(|_, inspection| *inspection != handle);
                Some(Turn::Ended(Ended {
                    slot: job.slot,
                    cancelled: job.cancelled,
                    start: job.into_start(),
                    result,
                }))
            }
        })
    }

    /// Advances a local operation. Returns its result once it ends, for the
    /// host to pass to [`Self::finished`].
    fn advance_local(&mut self, id: u64) -> Result<Option<Ended<Self::Connection>>, String> {
        let now = self.now();
        let provision = self.provision();
        let job = provision
            .active
            .get_mut(&id)
            .ok_or("missing provider operation")?;
        match job.step(id, now, provision.placed, &mut provision.inventory) {
            None => Ok(None),
            Some(Advance::Write(write)) => {
                self.save(write)?;
                Ok(None)
            }
            Some(Advance::Done(result)) => {
                let job = self
                    .provision()
                    .active
                    .remove(&id)
                    .ok_or("missing provider operation")?;
                Ok(Some(job.end(id, result)))
            }
        }
    }

    /// Delivers a saved record once the host has applied it to the inventory.
    fn received(&mut self, reply: ledger::Reply, ready: &mut Vec<Ready>) -> Result<(), String> {
        let provision = self.provision();
        match reply {
            ledger::Reply::Published(result) => ready.push(Ready::Published(result)),
            ledger::Reply::Issued(id, result) => provision
                .launching(id)
                .ok_or("missing launch intent")?
                .1
                .issued(result),
            ledger::Reply::Command(id, saved) => provision
                .launching(id)
                .ok_or("missing launch claim")?
                .1
                .saved(saved)?,
            ledger::Reply::Socket(id, saved) => provision.socket_saved(id, saved)?,
            ledger::Reply::Persisted(id, claim, result) => {
                let made = provision.persisted(id, &claim, result)?;
                ready.extend(self.register(id, Ok(made))?);
            }
            ledger::Reply::Deleted(id, result) => ready.push(Ready::Deleted(id, result)),
            ledger::Reply::Sweep(cleanup, _) => {
                ready.extend(self.advance_sweep(cleanup)?.map(Ready::WorkFinished));
            }
        }
        Ok(())
    }

    fn begin_sweep(
        &mut self,
        slot: u64,
        known: Vec<Ownership>,
    ) -> Result<Option<Result<(), String>>, String> {
        for handle in self.provision().cancel_inspections() {
            self.stop(handle);
        }
        let saving = self.saving();
        let provision = self.provision();
        if saving
            || !provision.active.is_empty()
            || !provision.commands.is_empty()
            || provision.cleanup.is_some()
        {
            return Err("cleanup began with an outstanding provider operation".into());
        }
        let cleanup = Cleanup::new(slot, provision.placed, known)?;
        self.advance_sweep(Box::new(cleanup))
    }

    fn advance_sweep(
        &mut self,
        mut cleanup: Box<Cleanup>,
    ) -> Result<Option<Result<(), String>>, String> {
        let id = cleanup.slot;
        let now = self.now();
        let provision = self.provision();
        match cleanup.advance(|role, request| provision.sweep(id, role, now, request)) {
            Progress::Waiting => provision.cleanup = Some(cleanup),
            Progress::Record => {
                let inventory = std::mem::take(&mut provision.inventory);
                self.save(ledger::Request::Receipt(cleanup, inventory))?;
            }
            Progress::Done(result) => return Ok(Some(result)),
        }
        Ok(None)
    }
}

impl<'p, C> Job<'p, C> {
    fn end(self, slot: u64, result: ResultOf<C>) -> Ended<C> {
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

    fn step(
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
