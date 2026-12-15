use std::time::Duration;

use provider::operation::Time;
use provider::simulation::Backend;
use provider::{Checkpoint, Created, SandboxId, UnixTime};
use schema::ir::Name;

use super::cloud::{Active, Check};
use super::{
    Claim, Entry, Files, Io, Live, Memory, Observation, Owner, Ready, ReapCrash, Sandbox,
    SimulationFault, Stopped, Which, World,
};
use crate::execution::cleanup::{Cleanup, Reply, Request};
use crate::execution::commands;
use crate::execution::provision::{Admission, Job, ResultOf, Start};
use crate::record::claim::Ownership;
use crate::sandbox::{Creation, LiveReceipts};

enum Pending<'a, 'p> {
    Socket(&'a mut Job<'p, Check<'p>>),
    Command(&'a mut Active<'p>),
}

impl Pending<'_, '_> {
    fn wait(&self, now: Duration) -> Result<Option<Duration>, String> {
        match self {
            Self::Socket(job) => {
                let grant = job
                    .source()
                    .simulated()
                    .ok_or("simulation requires a virtual provider socket")?;
                Ok(job
                    .wait
                    .filter(|(interest, by)| now < *by && !grant(*interest))
                    .map(|(_, by)| by))
            }
            Self::Command(active) => Ok((active.wake > now).then_some(active.wake)),
        }
    }
}

impl<'p> World<'p> {
    pub(super) fn crash(&mut self, why: &str) -> Stopped {
        self.storage.crashed.set(true);
        why.to_owned().into()
    }

    fn restart(&mut self) -> Result<(), String> {
        self.storage
            .bytes
            .borrow_mut()
            .truncate(self.storage.durable.get());
        self.logged.clear();
        self.cleanup = None;
        self.live.clear();
        self.storage.launches.take();
        self.storage.disk.borrow_mut().restart()?;
        for (id, peer) in std::mem::take(&mut self.peers) {
            self.snapshots.insert(id, peer.contents());
        }
        self.scripts.clear();
        self.responses.clear();
        self.arrivals.clear();
        self.upstreams.clear();
        self.pending.clear();
        let published = self.storage.disk.borrow().verdict().is_some();
        if !published {
            self.storage
                .disk
                .borrow_mut()
                .finish(&crate::record::lost())?;
        }
        self.replan()?;
        let claims = self.storage.disk.borrow().claims()?.len();
        self.storage
            .observe(Observation::Recovered { claims, published });
        Ok(())
    }

    pub(in crate::execution) fn recover(&mut self, reap: Option<ReapCrash>) -> Result<(), String> {
        self.before_reap = Some(self.storage.disk.borrow().before_reap());
        self.restart()?;
        self.reap = reap;
        let durable = self.storage.disk.borrow().receipts().len();
        self.sweep()?;
        if let Some(crash) = self.reap.take() {
            assert_eq!(crash, ReapCrash::AfterReceipt);
            assert!(self.storage.disk.borrow().receipts().len() > durable);
            self.storage.observe(Observation::ReapCrash(crash));
            self.restart()?;
            self.sweep()?;
        }
        assert!(
            self.storage.disk.borrow().claims()?.is_empty(),
            "the reap left an outstanding sandbox claim"
        );
        Ok(())
    }

    pub(in crate::execution) fn shutdown(
        &mut self,
        owner: &mut Owner<'_, Files>,
        completed: Result<(), Stopped>,
    ) -> Result<(), Stopped> {
        if self.restarted() {
            return completed;
        }
        let stopped = owner.shutdown(self, completed);
        self.provision.draining = true;
        crate::failed_also(stopped, self.sweep())
    }

    fn sweep(&mut self) -> Result<(), String> {
        self.cloud.inspection = None;
        self.provision.active.retain(|&id, job| {
            if job.start().is_some() {
                self.storage.observe(Observation::CancelCreate(id));
                job.cancel();
                true
            } else {
                job.deleting()
            }
        });
        self.cloud.jobs.retain(|&id, active| {
            if active.job.start().is_some() {
                self.storage.observe(Observation::CancelCreate(id));
                active.cancel();
                true
            } else {
                active.job.deleting()
            }
        });
        let drained = self.drain();
        self.cleanup = None;
        self.provision.active.clear();
        self.cloud.jobs.clear();
        let cleanup = match self.verify(0) {
            Ok(Some(done)) => done,
            Ok(None) => self.drain(),
            Err(why) => Err(why),
        };
        let disk = self.storage.disk.borrow();
        if disk.poisoned() {
            assert!(cleanup.is_err(), "a failed ID repair must block cleanup");
            let remaining = disk.claims()?;
            assert!(
                self.storage.launches.borrow().outstanding().any(|item| {
                    let Ownership::Assigned(claim) = item else {
                        return false;
                    };
                    claim.allocated()
                        && self
                            .resources
                            .contains_key(&(claim.provider.clone(), claim.id.as_str().to_owned()))
                        && remaining.iter().any(|item| {
                            matches!(item, Ownership::Launch(launch)
                                if Some(launch.slot.as_str()) == claim.pending_slot())
                        })
                }),
                "the unwritten sandbox must remain live with a durable launch intent"
            );
            self.storage.crashed.set(true);
        }
        crate::failed_also(drained, cleanup)
    }

    // Finish deletes under their original deadlines. An interrupted create
    // may still need to roll back a checkpoint for an unsent request.
    fn drain(&mut self) -> Result<(), String> {
        let mut settled = Ok(());
        while !self.provision.active.is_empty() || !self.cloud.jobs.is_empty() {
            self.tick();
            let mut timeout = Duration::MAX;
            let ready = match self.advance(&mut timeout) {
                Ok(ready) => ready,
                Err(why) => return crate::failed_also(settled, Err(why)),
            };
            if ready.is_empty() {
                self.storage.clock.elapse(timeout);
            }
            for item in ready {
                match item {
                    Ready::Deleted(_, result) | Ready::WorkFinished(result) => {
                        settled = crate::failed_also(settled, result);
                    }
                    // The sweep now owns any confirmed or still pending sandbox.
                    Ready::StartFailed(..)
                    | Ready::ReleaseFailedStart(..)
                    | Ready::AdmissionFailed(..) => {}
                    _ => unreachable!("only provider completions come from advance"),
                }
            }
        }
        settled
    }

    pub(super) fn verify(&mut self, id: u64) -> Result<Option<Result<(), String>>, String> {
        if !self.provision.active.is_empty()
            || !self.cloud.jobs.is_empty()
            || self.cleanup.is_some()
        {
            return Err("work cleanup began with outstanding provider operations".into());
        }
        self.cloud.inspection = None;
        let known = if self.restarted() {
            self.storage.disk.borrow().claims()?
        } else {
            self.storage.launches.borrow().outstanding().collect()
        };
        let cleanup = Cleanup::new(id, self.placed, known)?;
        Ok(self.advance_cleanup(cleanup))
    }

    fn advance_cleanup(&mut self, mut cleanup: Cleanup) -> Option<Result<(), String>> {
        let id = cleanup.slot;
        let now = self.now();
        let service = self.service();
        let restarted = self.restarted();
        let mut issue = |role, request: Request<'_>| {
            if let Some(service) = service {
                self.cloud
                    .submit(commands::Job::cleanup(id, service, &self.run, request)?)
            } else {
                self.provision.cleanup(id, role, &self.run, now, request)
            }
        };
        let done = if restarted {
            cleanup.advance(&mut self.storage, |_, role, request| issue(role, request))
        } else {
            self.storage
                .receipts(self.placed, &mut self.logged, |receipts| {
                    cleanup.advance(receipts, |_, role, request| issue(role, request))
                })
        };
        if done.is_none() {
            self.cleanup = Some(cleanup);
        }
        done
    }

    fn deleted(&mut self, on: &Name, key: &SandboxId) -> Result<(), String> {
        // A list can reveal a create whose reply never reached the driver.
        let Some(id) = self
            .resources
            .remove(&(on.clone(), key.as_str().to_owned()))
        else {
            return Ok(());
        };
        self.deleted.push(id);
        self.storage.observe(Observation::Deleted(id));
        if self.storage.crashed.get() {
            return Ok(());
        }
        let live = self.live.remove(&id).ok_or("missing sandbox id")?;
        let which = live.which;
        for member in which.members(id, self.placed.workflow()) {
            if let Some(peer) = self.peers.remove(&member) {
                self.snapshots.insert(member, peer.contents());
            }
        }
        Ok(())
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
            &self.run,
            self.placed,
            images.get(which.role()).clone(),
            self.sandboxd(),
            ops,
            (UnixTime::after_epoch(by), UnixTime::after_epoch(expires)),
        );
        create.assets = self.assets.get(&which.role()).cloned().unwrap_or_default();
        self.launch(id, which, &create, self.time(by))
    }

    fn time(&self, by: Duration) -> Time {
        let now = self.now();
        Time {
            machine: now,
            now,
            by,
            unix: UnixTime::after_epoch(now),
        }
    }

    fn created(
        &mut self,
        id: u64,
        start: Start,
        result: Result<(Created, Check<'p>), String>,
        cancelled: bool,
    ) -> Result<Option<Ready>, String> {
        let which = start.which;
        let on = &self.placed.placement(which.role()).provider;
        let at = self.now();
        let allocated = start.claim.as_ref().is_some_and(Claim::allocated);
        let made = self
            .storage
            .receipts(self.placed, &mut self.logged, |receipts| {
                receipts.created(which, start.began, at, start.claim, result)
            });
        let (sandbox, connection) = match made? {
            Creation::Assigned { id, connection } => (id, connection),
            Creation::Failed(failure) => return Ok(Some(Ready::StartFailed(id, failure))),
        };
        if !allocated {
            let key = (on.clone(), sandbox.as_str().to_owned());
            if self.resources.insert(key, id).is_some() {
                return Err("the provider returned a duplicate sandbox id".into());
            }
            self.live.insert(id, Live { which, sandbox });
        }
        let check = match self.provision.admission(connection, cancelled) {
            Admission::Sweep => return Ok(None),
            Admission::Dispose(reason) => return self.dispose(id, reason),
            Admission::Connect(check) => check,
        };
        let now = self.now();
        self.provision.watch(id, start.by, now);
        // The launch may have succeeded even though boot has failed. Keep
        // inspection armed so the driver discovers the exit itself.
        let sandbox = &self.live[&id].sandbox;
        let boot = match self.provider.backend() {
            Backend::Local(peer) => peer.running(sandbox).then_some(Duration::ZERO),
            Backend::Private { peer, .. } => peer.boot(sandbox),
            Backend::Tunnel { .. } => Some(Duration::ZERO),
        };
        if let Some(mut delay) = boot {
            if let Some(fault @ SimulationFault::DelayAdmission(extra)) = self.storage.fault.get()
                && self.storage.inject(fault)
            {
                delay = delay.saturating_add(extra);
            }
            self.arrivals.insert(id, (now.saturating_add(delay), check));
        }
        Ok(None)
    }

    pub(super) fn cancel_inspection(&mut self, id: u64) {
        if self.provision.active.get(&id).is_some_and(Job::inspecting) {
            self.provision.active.remove(&id);
        }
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
                self.cancel_inspection(id);
                self.provision.waiting.remove(&id);
                if let Err(reason) = check(&self.live[&id].sandbox) {
                    return self.dispose(id, reason);
                }
                self.storage.observe(Observation::Accept(id));
                let which = self.live[&id].which;
                for member in which.members(id, self.placed.workflow()) {
                    let peer =
                        Sandbox::new(member, which, self.scripts.get(&member), &self.storage)
                            .map_err(|why| why.to_string())?;
                    if self.peers.insert(member, peer).is_some()
                        || self.snapshots.contains_key(&member)
                    {
                        return Err(format!("sandbox socket {member} was created twice"));
                    }
                }
                return Ok(Some(Ready::Connected(id)));
            }
            *timeout = (*timeout).min(at.saturating_sub(now));
        }
        if let Some((id, due)) = self
            .provision
            .next_look(&self.live, self.cloud.inspection.is_some())
        {
            *timeout = (*timeout).min(due.saturating_sub(now));
            if now >= due {
                let live = &self.live[&id];
                if let Some(service) = self.service() {
                    let slots = self.provision.batch(id, &self.live, self.placed);
                    for &(slot, _) in &slots {
                        self.storage.observe(Observation::Inspect(slot));
                    }
                    self.cloud
                        .submit(commands::Job::inspect(id, service, &self.run, slots))?;
                } else {
                    self.storage.observe(Observation::Inspect(id));
                    self.provision
                        .inspect(id, live, self.time(self.provision.waiting[&id].by))?;
                }
            }
        }
        Ok(None)
    }

    pub(super) fn dispose(&mut self, id: u64, reason: String) -> Result<Option<Ready>, String> {
        self.arrivals.remove(&id);
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        let live = &self.live[&id];
        let failed = self.provision.release(id, live, reason);
        self.storage.observe(Observation::Console(id));
        if let Some(service) = self.service() {
            self.cloud.submit(commands::Job::console(
                id,
                service,
                &self.run,
                &live.sandbox,
            ))?;
        } else if let Err(error) = self.provision.console(id, live, &self.run, self.now()) {
            return self
                .provision
                .reported(id, &live.sandbox, Err(error))
                .map(Some);
        }
        Ok(failed)
    }

    pub(super) fn delete(&mut self, id: u64) -> Result<(), String> {
        self.storage.observe(Observation::Delete(id));
        let live = self.live.get(&id).ok_or("unknown simulated sandbox")?;
        if let Some(service) = self.service() {
            self.cloud
                .submit(commands::Job::delete(id, service, &self.run, live.clone()))
        } else {
            self.provision
                .delete(id, live.clone(), &self.run, self.now())
        }
    }

    pub(super) fn has_checkpoint(&self) -> bool {
        let local = self.provision.active.values().filter_map(Job::start);
        let remote = self
            .cloud
            .jobs
            .values()
            .filter_map(|active| active.job.start());
        local.chain(remote).any(|start| start.claim.is_some())
    }

    pub(super) fn advance(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        let count = self.provision.active.len()
            + self.cloud.jobs.len()
            + usize::from(self.cloud.inspection.is_some());
        if count == 0 {
            return Ok(Vec::new());
        }
        let now = self.now();
        let [.., high, low, batch] = self.schedule.to_be_bytes();
        let first = usize::from(u16::from_be_bytes([high, low])) % count;
        let mut budget = 1 + usize::from(batch) % count;
        let recovering = self.restarted();
        for range in [first..count, 0..first] {
            let sockets = self
                .provision
                .active
                .iter_mut()
                .map(|(&id, job)| (id, Pending::Socket(job)));
            let commands = self
                .cloud
                .jobs
                .values_mut()
                .chain(&mut self.cloud.inspection)
                .map(|active| (active.job.slot, Pending::Command(active)));
            for (id, pending) in sockets.chain(commands).skip(range.start).take(range.len()) {
                if let Some(by) = pending.wait(now)? {
                    *timeout = (*timeout).min(by.saturating_sub(now));
                    continue;
                }
                // A job yielding after a short write can run on the next turn.
                *timeout = Duration::ZERO;
                let checkpoint = |which: Which, claim: &mut Option<Claim>, at: Checkpoint<'_>| {
                    let written = self.storage.checkpoint(id, which, self.placed, claim, at);
                    if let Some(allocated) = claim.as_ref().filter(|c| c.allocated()) {
                        let on = &self.placed.placement(which.role()).provider;
                        let key = (on.clone(), allocated.id.as_str().to_owned());
                        if self.resources.insert(key, id).is_some() {
                            return Err("the provider returned a duplicate sandbox id".into());
                        }
                        self.live.insert(
                            id,
                            Live {
                                which,
                                sandbox: allocated.id.clone(),
                            },
                        );
                    }
                    written
                };
                let result = match pending {
                    Pending::Socket(job) => job.step(id, now, checkpoint),
                    Pending::Command(active) => {
                        active.step(now, self.placed, &self.storage, self.provider, checkpoint)?
                    }
                };
                if let Some(result) = result {
                    return self.finished(id, result);
                }
                budget -= 1;
                if budget == 0 || (!recovering && self.storage.crashed.get()) {
                    return Ok(Vec::new());
                }
            }
        }
        Ok(Vec::new())
    }

    fn finished(&mut self, id: u64, result: ResultOf<Check<'p>>) -> Result<Vec<Ready>, String> {
        let mut ready = Vec::new();
        let (cancelled, start) = if let Some(job) = self.provision.active.remove(&id) {
            (job.cancelled, job.into_start())
        } else {
            let active = if matches!(result, ResultOf::Inspected(_)) {
                self.cloud.inspection.take()
            } else {
                self.cloud.jobs.remove(&id)
            };
            let job = active.ok_or("lost provider operation")?.job;
            (job.cancelled, job.into_start())
        };
        match result {
            ResultOf::Cleanup(reply) => {
                let mut cleanup = self.cleanup.take().ok_or("missing cleanup")?;
                if matches!(reply, Reply::Deleted(Ok(()))) {
                    let (on, key) = cleanup.deleting().ok_or("unexpected cleanup deletion")?;
                    self.deleted(on, key)?;
                    if self.reap == Some(ReapCrash::BeforeReceipt) {
                        self.reap = None;
                        self.storage
                            .observe(Observation::ReapCrash(ReapCrash::BeforeReceipt));
                        self.restart()?;
                        ready.extend(self.verify(0)?.map(Ready::WorkFinished));
                        return Ok(ready);
                    }
                }
                cleanup.complete(reply);
                ready.extend(self.advance_cleanup(cleanup).map(Ready::WorkFinished));
            }
            ResultOf::Console(console) => {
                ready.push(
                    self.provision
                        .reported(id, &self.live[&id].sandbox, console)?,
                );
            }
            ResultOf::Inspected(listed) => {
                for (slot, ended) in listed {
                    if let Some(reason) = self.provision.looked(slot, self.now(), ended) {
                        ready.extend(self.dispose(slot, reason)?);
                    }
                }
            }
            ResultOf::Created(result) => {
                let mut start = start.ok_or("missing launch state")?;
                let result = start.finish(result);
                ready.extend(self.created(id, start, result, cancelled)?);
            }
            ResultOf::Deleted(request, deleted) => {
                let which = request.which;
                let key = request.sandbox;
                let live = self
                    .live
                    .get(&id)
                    .ok_or("missing sandbox for deletion receipt")?;
                if live.sandbox != key || live.which.role() != which.role() {
                    return Err("unexpected sandbox deletion receipt".into());
                }
                if deleted.is_ok() {
                    self.deleted(&self.placed.placement(which.role()).provider, &key)?;
                }
                let result = self
                    .storage
                    .receipts(self.placed, &mut self.logged, |receipts| {
                        receipts.after_delete(which, &key, deleted)
                    });
                ready.push(Ready::Deleted(id, result));
            }
        }
        Ok(ready)
    }
}

impl Memory {
    fn receipts<T>(
        &self,
        placed: &placement::Placed,
        logged: &mut Vec<Entry>,
        write: impl FnOnce(&mut LiveReceipts<'_, super::disk::Buffer>) -> T,
    ) -> T {
        write(&mut LiveReceipts {
            inventory: &mut self.launches.borrow_mut(),
            journal: &mut self.disk.borrow_mut().journal,
            placed,
            logged,
        })
    }

    fn checkpoint(
        &self,
        id: u64,
        which: Which,
        placed: &placement::Placed,
        claim: &mut Option<Claim>,
        checkpoint: Checkpoint<'_>,
    ) -> Result<(), String> {
        self.launches.borrow_mut().checkpoint(
            which,
            placed,
            claim,
            checkpoint,
            |dir, next, previous| {
                let mut disk = self.disk.borrow_mut();
                let allocated = next.is_some_and(Claim::allocated);
                let torn = allocated && self.inject(SimulationFault::CrashAfterTornAllocation);
                if torn {
                    disk.tear_allocation();
                } else if allocated {
                    if self.inject(SimulationFault::FailAllocationWrite) {
                        disk.fail_write();
                    } else if self.inject(SimulationFault::CrashAfterFailedRepair) {
                        disk.reject_allocation();
                    }
                }
                let result = disk.checkpoint(dir, next, previous);
                if torn {
                    assert!(result.is_err() && disk.claims().is_err());
                    self.crashed.set(true);
                }
                result
            },
        )?;
        self.observe(Observation::Checkpoint(id));
        Ok(())
    }
}
