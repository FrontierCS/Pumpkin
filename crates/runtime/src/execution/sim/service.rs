use std::collections::{BTreeSet, btree_map};
use std::io;
use std::ops::ControlFlow;
use std::time::Duration;

use provider::operation::{Completion, Peer, Request as Local, Source, Time};
use provider::simulation::Backend;
use provider::{SandboxId, UnixTime};
use schema::ir::Name;

use super::cloud::Check;
use super::{
    Claim, Io, Memory, Observation, Ready, ReapCrash, Sandbox, Shutdown, SimulationFault, Stopped,
    Which, World,
};
use crate::execution::cleanup::{Reply, Sweep, WaitFor};
use crate::execution::ledger;
use crate::execution::provision::{
    Advance, Ended, Job, Live, Note, Parts, Provisioner, ResultOf, Wait,
};
use crate::record::claim::Ownership;
use crate::record::replace::Publication;
use crate::sandbox::Control;

pub(super) struct Deferred<'p> {
    slot: u64,
    due: Duration,
    action: Effect<'p>,
}

enum Effect<'p> {
    Request(&'p dyn Peer, Local),
    Reply(Completion),
}

fn dispatch<'p>(
    busy: &mut Option<Deferred<'p>>,
    slot: u64,
    job: &mut Job<'p, Check<'p>>,
    storage: &Memory,
    disk: &mut super::disk::Disk,
    origin: Duration,
) -> Result<Option<Completion>, String> {
    if busy.is_some() {
        return Ok(None);
    }
    let Some(request) = job.request() else {
        return Ok(None);
    };
    let peer = job
        .peer()
        .ok_or("simulation requires virtual provider I/O")?;
    let fault = storage.fault.get();
    let delay = match (&request, fault) {
        (Local::Connect(_), Some(SimulationFault::FailInspectionConnect(delay)))
            if job.inspecting() =>
        {
            Some(delay)
        }
        (Local::Connect(_), Some(SimulationFault::DelayProviderConnect(delay)))
        | (Local::Tail { .. }, Some(SimulationFault::DelayProviderRead(delay)))
        | (Local::Unlink(_), Some(SimulationFault::DelayProviderUnlink(delay))) => Some(delay),
        _ => None,
    };
    if let (Some(delay), Some(fault)) = (delay, fault) {
        assert!(storage.inject(fault));
        let due = storage
            .clock
            .now()
            .checked_add(delay)
            .filter(|due| origin.checked_add(*due).is_some())
            .ok_or("the provider delay overflows the host clock")?;
        let action = if matches!(fault, SimulationFault::FailInspectionConnect(_)) {
            Effect::Reply(Completion::Connected(Err(io::Error::other(
                "inspection connection failed",
            ))))
        } else {
            Effect::Request(peer, request)
        };
        *busy = Some(Deferred { slot, due, action });
        return Ok(None);
    }
    let reply = match request {
        Local::Unlink(path) if storage.inject(SimulationFault::FailProviderUnlink) => {
            Completion::Unlinked(path, Err(io::Error::other("log removal failed")))
        }
        request => peer.execute(request),
    };
    if matches!(reply, Completion::Unlinked(_, Ok(())))
        && storage.inject(SimulationFault::LoseProviderUnlinkReply)
    {
        disk.crashed = true;
        return Ok(None);
    }
    Ok(Some(reply))
}

#[derive(Clone, Copy)]
enum Key {
    Socket(u64),
    Command(u64),
}

pub(super) enum Reaping {
    Start(Option<ReapCrash>),
    Sweeping { durable: usize, sweep: Sweep },
}

impl World<'_> {
    pub(super) fn crash(&mut self, why: &str) -> Stopped {
        self.disk.crashed = true;
        why.to_owned().into()
    }

    pub(super) fn lost(&mut self) {
        self.storage
            .bytes
            .borrow_mut()
            .truncate(self.storage.durable.get());
        self.logged.clear();
        self.writes.clear();
        self.provider_io = None;
        for (id, peer) in std::mem::take(&mut self.peers) {
            self.snapshots.insert(id, peer.contents());
        }
        self.scripts.clear();
        self.responses.clear();
        self.arrivals.clear();
        self.upstreams.clear();
        self.pending.clear();
        self.listener = None;
        self.tree_request = None;
        self.capture = None;
    }

    fn restart(&mut self) -> Result<(), String> {
        let published = self.disk.restart()?;
        self.replan()?;
        let claims = self.disk.claims()?.len();
        self.storage
            .observe(Observation::Recovered { claims, published });
        Ok(())
    }

    pub(super) fn recover(&mut self, state: Reaping) -> Result<ControlFlow<(), Reaping>, String> {
        let (durable, sweep) = match state {
            Reaping::Start(reap) => {
                self.before_reap = Some(self.disk.before_reap());
                self.restart()?;
                self.reap = reap;
                (self.disk.receipts().len(), Sweep::Drain(Ok(())))
            }
            Reaping::Sweeping { durable, sweep } => (durable, sweep),
        };
        match sweep.advance(self) {
            ControlFlow::Continue(sweep) => {
                return Ok(ControlFlow::Continue(Reaping::Sweeping { durable, sweep }));
            }
            ControlFlow::Break(done) => done?,
        }
        if let Some(crash) = self.reap.take() {
            assert_eq!(crash, ReapCrash::AfterReceipt);
            assert!(self.disk.receipts().len() > durable);
            self.storage.observe(Observation::ReapCrash(crash));
            self.lost();
            self.restart()?;
            return Ok(ControlFlow::Continue(Reaping::Sweeping {
                durable,
                sweep: Sweep::Drain(Ok(())),
            }));
        }
        assert!(
            self.disk.claims()?.is_empty(),
            "the reap left an outstanding sandbox claim"
        );
        self.disk.swept()?;
        self.storage.observe(Observation::Reaped);
        Ok(ControlFlow::Break(()))
    }
}

impl Shutdown for World<'_> {
    fn finish_capture(&mut self) -> Result<Option<crate::model::Completion>, String> {
        self.finish_model()
    }

    fn begin_drain(&mut self) {
        let local = self
            .provision
            .active
            .iter()
            .map(|(&id, job)| (id, job.start()));
        let remote = self
            .provision
            .commands
            .values()
            .map(|job| (job.slot, job.start()));
        for (id, _) in local.chain(remote).filter(|(_, start)| start.is_some()) {
            self.storage.observe(Observation::CancelCreate(id));
        }
        for handle in self.provision.begin_drain() {
            self.stop(handle);
        }
    }

    // Finish deletes under their original deadlines. An interrupted create
    // may still need to roll back a checkpoint for an unsent request.
    fn drain_providers(
        &mut self,
        wait: WaitFor,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>> {
        if self.provision.active.is_empty()
            && self.provision.commands.is_empty()
            && self.writes.is_empty()
            && self.provider_io.is_none()
            && (wait == WaitFor::Providers
                || (self.listener.is_none() && self.provision.listeners.idle()))
        {
            return ControlFlow::Break(settled);
        }
        let mut timeout = Duration::MAX;
        let ready = match self.tick().and_then(|()| self.advance(&mut timeout)) {
            Ok(ready) => ready,
            Err(why) => return ControlFlow::Break(crate::failed_also(settled, Err(why))),
        };
        if ready.is_empty() {
            self.delay = timeout;
        }
        ControlFlow::Continue(crate::failed_also(
            settled,
            crate::execution::provision::drained(ready),
        ))
    }

    fn start_sweep(&mut self) -> Result<(), String> {
        self.verify(0)?.unwrap_or(Ok(()))
    }

    fn finish_sweep(&mut self, cleanup: Result<(), String>) -> Result<(), String> {
        let disk = &self.disk;
        if disk.poisoned() {
            assert!(cleanup.is_err(), "a failed ID repair must block cleanup");
            let remaining = disk.claims()?;
            assert!(
                self.provision.inventory.outstanding().any(|item| {
                    let Ownership::Assigned(claim) = item else {
                        return false;
                    };
                    claim.allocated()
                        && self
                            .resources
                            .get(&claim.provider)
                            .is_some_and(|slots| slots.contains_key(claim.id.as_str()))
                        && remaining.iter().any(|item| {
                            matches!(item, Ownership::Launch(launch)
                                if launch.slot == claim.slot)
                        })
                }),
                "the unwritten sandbox must remain live with a durable launch intent"
            );
            self.disk.crashed = true;
        }
        cleanup
    }

    fn stop_work(&mut self, keep: &BTreeSet<u64>) -> io::Result<()> {
        for (&id, peer) in &mut self.peers {
            if !keep.contains(&id) {
                peer.close();
            }
        }
        Ok(())
    }

    fn wait_for_cleanup(
        &mut self,
        timeout: Duration,
        completions: &mut Vec<Ready>,
    ) -> Result<Vec<Ready>, String> {
        let until = self.now().saturating_add(timeout);
        self.tick()?;
        let mut left = until.saturating_sub(self.now());
        self.guests(&mut left).map_err(|why| why.to_string())?;
        completions.extend(self.advance(&mut left)?);
        let mut ready = Vec::new();
        self.ready(&mut left, &mut ready);
        ready.retain(|event| matches!(event, Ready::Socket(_)));
        self.tree_ready(&mut left, &mut ready);
        if ready.is_empty() {
            self.delay = left;
        }
        Ok(ready)
    }
}

impl<'p> World<'p> {
    // A conflicting allocation must leave the first slot in place, even across a crash.
    fn observe_allocation(&mut self, id: u64, live: &Live) -> bool {
        let on = &self.placed.placement(live.which.role()).provider;
        let slots = self.resources.entry(on).or_default();
        let btree_map::Entry::Vacant(slot) = slots.entry(live.sandbox.as_str().to_owned()) else {
            return false;
        };
        slot.insert((id, live.which));
        true
    }

    pub(super) fn verify(&mut self, id: u64) -> Result<Option<Result<(), String>>, String> {
        let known = if self.disk.crashed {
            self.disk.claims()?
        } else {
            self.provision.inventory.outstanding().collect()
        };
        self.begin_sweep(id, known)
    }

    /// Returns the slot that allocated the sandbox.
    fn deleted(&mut self, on: &Name, key: &SandboxId) -> Option<u64> {
        // A list can reveal a create whose reply never reached the driver.
        let Some((id, which)) = self
            .resources
            .get_mut(on)
            .and_then(|slots| slots.remove(key.as_str()))
        else {
            self.storage.observe(Observation::Reclaimed {
                provider: on.clone(),
                id: key.as_str().to_owned(),
            });
            return None;
        };
        self.deleted.push(id);
        self.storage.observe(Observation::Deleted(id));
        for member in which.members(id, self.placed.workflow()) {
            if let Some(peer) = self.peers.remove(&member) {
                self.snapshots.insert(member, peer.contents());
            }
        }
        Some(id)
    }

    pub(super) fn create(
        &mut self,
        id: u64,
        which: Which,
        ops: bool,
        by: Duration,
        expires: Duration,
    ) -> Result<(), String> {
        let images = self
            .images
            .as_ref()
            .ok_or("launch before publishing images")?;
        let mut create = which.request(
            &self.provision.run,
            self.placed,
            images.get(which.role()).clone(),
            self.sandboxd(which.role()),
            ops,
            (self.unix(by), self.unix(expires)),
        );
        create.assets = self.assets.get(&which.role()).cloned().unwrap_or_default();
        self.launch(id, which, create, self.time(by))
    }

    fn unix(&self, at: Duration) -> UnixTime {
        UnixTime::after_epoch(self.origin.saturating_add(at))
    }

    pub(super) fn admission(&mut self, timeout: &mut Duration) -> Result<Option<Ready>, String> {
        let now = self.now();
        // An admission retires its own socket check. A shared listing stays in flight.
        if let Some((&id, &(at, _))) = self.arrivals.iter().min_by_key(|(_, (at, _))| *at) {
            if now >= at {
                let (_, check) = self
                    .arrivals
                    .remove(&id)
                    .ok_or("missing sandbox registration")?;
                self.cancel_inspection(id)?;
                self.provision.waiting.remove(&id);
                let live = &self.provision.live[&id];
                if let Err(reason) = check(&live.sandbox) {
                    return self.dispose(id, &reason);
                }
                self.storage.observe(Observation::Accept(id));
                let which = live.which;
                let script = match which {
                    Which::Agent(agent) => self.scripts.get(&agent),
                    _ => None,
                };
                for member in which.members(id, self.placed.workflow()) {
                    let peer = Sandbox::new(member, which, script, self.storage)
                        .map_err(|why| why.to_string())?;
                    if self.peers.insert(member, peer).is_some()
                        || self.snapshots.contains_key(&member)
                    {
                        return Err(format!("sandbox socket {member} was created twice"));
                    }
                }
                if matches!(self.provision.control(which.role()), Control::Local(_)) {
                    self.peer(id).map_err(|e| e.to_string())?.interest = None;
                    self.provision.listeners.accept(id);
                    return Ok(None);
                }
                return Ok(Some(Ready::Connected(id)));
            }
            *timeout = (*timeout).min(at.saturating_sub(now));
        }
        if let Some(left) = self.look()? {
            *timeout = (*timeout).min(left);
        }
        Ok(None)
    }

    pub(super) fn has_checkpoint(&self) -> bool {
        let local = self.provision.active.values().filter_map(Job::start);
        let remote = self
            .provision
            .commands
            .values()
            .filter_map(|job| job.start());
        local.chain(remote).any(|start| start.claim.is_some())
    }

    fn provider_reply(&mut self, timeout: &mut Duration) {
        if let Some(io) = &self.provider_io {
            let left = io.due.saturating_sub(self.now());
            *timeout = (*timeout).min(left);
            if left.is_zero()
                && let Some(io) = self.provider_io.take()
            {
                let reply = match io.action {
                    Effect::Request(peer, request) => peer.execute(request),
                    Effect::Reply(completion) => completion,
                };
                if let Some(job) = self.provision.active.get_mut(&io.slot) {
                    job.completed(reply);
                }
            }
        }
    }

    fn runnable(
        &mut self,
        key: Key,
        now: Duration,
        timeout: &mut Duration,
    ) -> Result<bool, String> {
        let wait = match key {
            Key::Socket(id) => {
                let job = &self.provision.active[&id];
                match job.wait {
                    Wait::Saving | Wait::Running => return Ok(false),
                    Wait::Queued(_) if self.provider_io.is_some() => return Ok(false),
                    Wait::Socket(interest, by) if now < by => {
                        let grant = job
                            .source()
                            .and_then(Source::simulated)
                            .ok_or("simulation requires a virtual provider socket")?;
                        let turn = grant(interest);
                        self.socket_bytes += turn.transferred;
                        (!turn.ready).then_some(by)
                    }
                    _ => None,
                }
            }
            Key::Command(handle) => {
                let wake = self.wake(handle, &self.provision.commands[&handle]);
                (wake > now).then_some(wake)
            }
        };
        if let Some(by) = wait {
            *timeout = (*timeout).min(by.saturating_sub(now));
            return Ok(false);
        }
        // A job yielding after a short write can run on the next turn.
        *timeout = Duration::ZERO;
        Ok(true)
    }

    fn step_socket(&mut self, id: u64, now: Duration) -> Result<Option<Ended<Check<'p>>>, String> {
        let provision = &mut self.provision;
        let job = provision
            .active
            .get_mut(&id)
            .ok_or("missing provider operation")?;
        let mut step = None;
        if !matches!(job.wait, Wait::Queued(_)) {
            step = job.step(id, now, provision.placed, &mut provision.inventory);
        }
        if step.is_none()
            && let Some(reply) = dispatch(
                &mut self.provider_io,
                id,
                job,
                self.storage,
                &mut self.disk,
                self.origin,
            )?
        {
            job.completed(reply);
            step = job.step(id, now, provision.placed, &mut provision.inventory);
        }
        match step {
            None => Ok(None),
            Some(Advance::Write(write)) => {
                self.save(write)?;
                Ok(None)
            }
            Some(Advance::Done(result)) => self.provision.end_local(id, result).map(Some),
        }
    }

    pub(super) fn providers(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        self.provider_reply(timeout);
        let ready = self.flush_writes(timeout)?;
        self.forget_processes();
        let keys: Vec<_> = (self.provision.active.keys().map(|&id| Key::Socket(id)))
            .chain(
                self.provision
                    .commands
                    .keys()
                    .map(|&handle| Key::Command(handle)),
            )
            .collect();
        let count = keys.len();
        if count == 0 || !ready.is_empty() {
            return Ok(ready);
        }
        let [.., high, low, batch] = self.schedule.to_be_bytes();
        let first = usize::from(u16::from_be_bytes([high, low])) % count;
        let mut budget = 1 + usize::from(batch) % count;
        let recovering = self.disk.crashed;
        for &key in keys[first..].iter().chain(&keys[..first]) {
            let now = self.storage.clock.now();
            if !self.runnable(key, now, timeout)? {
                continue;
            }
            let ended = match key {
                Key::Socket(id) => self.step_socket(id, now)?,
                Key::Command(handle) => self.step_command(handle)?,
            };
            if !recovering && self.disk.crashed {
                return Ok(ready);
            }
            if let Some(ended) = ended {
                return self.deliver(ended, timeout, recovering);
            }
            budget -= 1;
            if budget == 0 {
                break;
            }
        }
        self.flush_writes(timeout)
    }

    fn deliver(
        &mut self,
        ended: Ended<Check<'p>>,
        timeout: &mut Duration,
        recovering: bool,
    ) -> Result<Vec<Ready>, String> {
        let mut ready = self.flush_writes(timeout)?;
        if recovering || !self.disk.crashed {
            self.finish(ended, &mut ready)?;
            ready.extend(self.flush_writes(timeout)?);
        }
        Ok(ready)
    }

    fn flush_writes(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        let mut ready = Vec::new();
        while let Some((at, request)) = self.writes.front_mut() {
            let fault = self.storage.fault.get();
            let delay = match (&*request, fault) {
                (
                    ledger::Request::Command(..) | ledger::Request::Socket(..),
                    Some(SimulationFault::DelayCheckpoint(delay)),
                )
                | (
                    ledger::Request::Publish(Publication::File(_)),
                    Some(SimulationFault::DelayVerdictFile(delay)),
                )
                | (
                    ledger::Request::Publish(Publication::Directory(_)),
                    Some(SimulationFault::DelayVerdictDirectory(delay)),
                ) => Some(delay),
                _ => None,
            };
            if let (Some(delay), Some(fault)) = (delay, fault) {
                assert!(self.storage.inject(fault));
                // The driver may have used up the remaining headroom since admission.
                *at = at
                    .checked_add(delay)
                    .filter(|at| self.origin.checked_add(*at).is_some())
                    .ok_or("the record delay overflows the host clock")?;
            }
            let left = at.saturating_sub(self.storage.clock.now());
            *timeout = (*timeout).min(left);
            if !left.is_zero() {
                break;
            }
            let (_, request) = self.writes.pop_front().ok_or("missing record request")?;
            if let Some(next) = self.write(request, &mut ready)? {
                self.writes
                    .push_front((self.now(), ledger::Request::Publish(next)));
                break;
            }
            if self.disk.crashed {
                break;
            }
        }
        Ok(ready)
    }

    fn finish(&mut self, ended: Ended<Check<'p>>, ready: &mut Vec<Ready>) -> Result<(), String> {
        match &ended.result {
            ResultOf::Cleanup(Reply::Deleted(Ok(()))) => {
                let cleanup = self.provision.cleanup.as_ref().ok_or("missing cleanup")?;
                let (on, key) = cleanup.deleting().ok_or("unexpected cleanup deletion")?;
                let (on, key) = (on.clone(), key.clone());
                self.deleted(&on, &key);
                if self.reap == Some(ReapCrash::BeforeReceipt) {
                    self.reap = None;
                    self.storage
                        .observe(Observation::ReapCrash(ReapCrash::BeforeReceipt));
                    self.restart()?;
                    ready.extend(self.verify(0)?.map(Ready::WorkFinished));
                    return Ok(());
                }
            }
            ResultOf::Deleted(live, Ok(())) => {
                let on = &self.placed.placement(live.which.role()).provider;
                let deleted = self.deleted(on, &live.sandbox.clone());
                assert_eq!(deleted, Some(ended.slot), "deleted another slot's sandbox");
            }
            _ => {}
        }
        self.finished(ended, ready)
    }

    fn write(
        &mut self,
        request: ledger::Request,
        ready: &mut Vec<Ready>,
    ) -> Result<Option<Publication>, String> {
        let disk = &mut self.disk;
        let mut torn = false;
        if let ledger::Request::Command(_, update) | ledger::Request::Socket(_, update) = &request {
            if update.next.is_none() {
                disk.withdrawing(&update.slot);
            } else if update.next.as_ref().is_some_and(Claim::allocated) {
                torn = self
                    .storage
                    .inject(SimulationFault::CrashAfterTornAllocation);
                if torn {
                    disk.tear_allocation();
                } else if self.storage.inject(SimulationFault::FailAllocationWrite) {
                    disk.fail_write();
                } else if self.storage.inject(SimulationFault::CrashAfterFailedRepair) {
                    disk.reject_allocation();
                }
            }
        }
        let mut reply = match request {
            // Recovery records receipts beside the run record, as a reap does.
            ledger::Request::Receipt(mut cleanup, inventory) if disk.crashed => {
                cleanup.record(self);
                ledger::Reply::Sweep(cleanup, inventory)
            }
            request => match disk.write(request, &mut self.logged, self.storage) {
                ControlFlow::Continue(next) => return Ok(Some(next)),
                ControlFlow::Break(reply) => reply,
            },
        };
        reply.apply(&mut self.provision.inventory);
        if let ledger::Reply::Command(id, saved) | ledger::Reply::Socket(id, saved) = &reply {
            if let Some(claim) = saved.claim.as_ref().filter(|c| c.allocated()) {
                assert_eq!(
                    claim.provider,
                    self.placed.placement(saved.which.role()).provider
                );
                let observed = self.observe_allocation(
                    *id,
                    &Live {
                        which: saved.which,
                        sandbox: claim.id.clone(),
                    },
                );
                assert!(observed || saved.result.is_err());
            }
            if torn {
                assert!(saved.result.is_err() && self.disk.claims().is_err());
                self.disk.crashed = true;
            }
            if saved.result.is_ok() {
                self.storage.observe(Observation::Checkpoint(*id));
                if self.storage.inject(SimulationFault::LoseCheckpoint) {
                    self.disk.crashed = true;
                    return Ok(None);
                }
            }
        }
        match &reply {
            ledger::Reply::Published(result) if self.disk.crashed => {
                result.clone()?;
                return Err("the driver stopped after syncing the verdict directory".into());
            }
            ledger::Reply::Issued(id, Ok(_)) => self.storage.observe(Observation::Issued(*id)),
            ledger::Reply::Deleted(id, Ok(())) => {
                self.storage.observe(Observation::ReleaseRecorded(*id));
            }
            _ => {}
        }
        self.received(reply, ready)?;
        Ok(None)
    }
}

impl<'p> Provisioner<'p> for World<'p> {
    type Connection = Check<'p>;

    fn parts(&mut self) -> Parts<'_, 'p, Check<'p>> {
        Parts {
            provision: &mut self.provision,
            logged: &mut self.logged,
        }
    }

    fn time(&self, by: Duration) -> Time {
        let now = self.now();
        Time {
            machine: self.origin.saturating_add(now),
            now,
            by,
            unix: self.unix(now),
        }
    }

    fn save(&mut self, request: ledger::Request) -> Result<(), String> {
        self.writes.push_back((self.now(), request));
        Ok(())
    }

    fn saving(&self) -> bool {
        !self.writes.is_empty()
    }

    // The launch may have succeeded even though boot has failed. Keep
    // inspection armed so the driver discovers the exit itself.
    fn connect(&mut self, id: u64, check: Check<'p>) -> Result<(), String> {
        let live = &self.provision.live[&id];
        let boot = match self.backend(live.which.role()) {
            Backend::Local(peer) => peer.running(&live.sandbox).then_some(Duration::ZERO),
            Backend::Private { peer, .. } => peer.boot(&live.sandbox),
            Backend::Tunnel { .. } => Some(Duration::ZERO),
        };
        if let Some(mut delay) = boot {
            if let Some(fault @ SimulationFault::DelayAdmission(extra)) = self.storage.fault.get()
                && self.storage.inject(fault)
            {
                delay = delay.saturating_add(extra);
            }
            self.arrivals
                .insert(id, (self.now().saturating_add(delay), check));
        }
        Ok(())
    }

    fn withdraw(&mut self, id: u64) -> Result<(), String> {
        self.arrivals.remove(&id);
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        Ok(())
    }

    fn unwatch(&mut self, _: u64) -> Result<(), String> {
        Ok(())
    }

    fn stop(&mut self, handle: u64) {
        self.stop_process(handle);
    }

    fn note(&mut self, note: Note<'_>) {
        let observation = match note {
            Note::Created(id, live) => {
                assert!(self.observe_allocation(id, live));
                return;
            }
            Note::Inspect(id) => Observation::Inspect(id),
            Note::Console(id) => Observation::Console(id),
            Note::Delete(id) => Observation::Delete(id),
        };
        self.storage.observe(observation);
    }
}
