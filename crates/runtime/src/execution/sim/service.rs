use std::collections::{BTreeMap, btree_map};
use std::ops::ControlFlow;
use std::time::Duration;

use provider::operation::Time;
use provider::simulation::Backend;
use provider::{Checkpoint, Created, SandboxId, UnixTime};
use schema::ir::Name;

use super::cloud::{Active, Check};
use super::{
    Claim, Entry, Io, Live, Memory, Observation, Ready, ReapCrash, Sandbox, SimulationFault,
    Stopped, Which, World,
};
use crate::execution::cleanup::{Cleanup, Reply, Request};
use crate::execution::commands;
use crate::execution::provision::{Admission, Job, ResultOf};
use crate::record::claim::Ownership;
use crate::sandbox::{Creation, Inventory, LiveReceipts, Start};

enum Pending<'a, 'p> {
    Socket(&'a mut Job<'p, Check<'p>>),
    Command(&'a mut Active<'p>),
}

impl Pending<'_, '_> {
    fn ready(&self, now: Duration, timeout: &mut Duration) -> Result<bool, String> {
        let wait = match self {
            Self::Socket(job) => {
                let grant = job
                    .source()
                    .simulated()
                    .ok_or("simulation requires a virtual provider socket")?;
                job.wait
                    .filter(|(interest, by)| now < *by && !grant(*interest))
                    .map(|(_, by)| by)
            }
            Self::Command(active) => (active.wake > now).then_some(active.wake),
        };
        if let Some(by) = wait {
            *timeout = (*timeout).min(by.saturating_sub(now));
            return Ok(false);
        }
        // A job yielding after a short write can run on the next turn.
        *timeout = Duration::ZERO;
        Ok(true)
    }
}

// Only the observer needs the pre-crash slot. Leave the original mapping
// intact if the inventory rejects a conflicting allocation.
fn observe_allocation(
    resources: &mut BTreeMap<(Name, String), u64>,
    live: &mut BTreeMap<u64, Live>,
    id: u64,
    provider: &Name,
    which: Which,
    sandbox: SandboxId,
) -> bool {
    let key = (provider.clone(), sandbox.as_str().to_owned());
    let btree_map::Entry::Vacant(resource) = resources.entry(key) else {
        return false;
    };
    resource.insert(id);
    live.insert(id, Live { which, sandbox });
    true
}

pub(super) enum Sweep {
    Drain(Result<(), String>),
    Verify {
        drained: Result<(), String>,
        cleanup: Result<(), String>,
    },
}

pub(super) enum Reaping {
    Start(Option<ReapCrash>),
    Sweeping { durable: usize, sweep: Sweep },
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
        self.launches = Inventory::default();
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

    pub(super) fn recover(&mut self, state: Reaping) -> Result<ControlFlow<(), Reaping>, String> {
        let (durable, sweep) = match state {
            Reaping::Start(reap) => {
                self.before_reap = Some(self.storage.disk.borrow().before_reap());
                self.restart()?;
                self.reap = reap;
                (
                    self.storage.disk.borrow().receipts().len(),
                    Sweep::Drain(Ok(())),
                )
            }
            Reaping::Sweeping { durable, sweep } => (durable, sweep),
        };
        match self.sweep(sweep) {
            ControlFlow::Continue(sweep) => {
                return Ok(ControlFlow::Continue(Reaping::Sweeping { durable, sweep }));
            }
            ControlFlow::Break(done) => done?,
        }
        if let Some(crash) = self.reap.take() {
            assert_eq!(crash, ReapCrash::AfterReceipt);
            assert!(self.storage.disk.borrow().receipts().len() > durable);
            self.storage.observe(Observation::ReapCrash(crash));
            self.restart()?;
            return Ok(ControlFlow::Continue(Reaping::Sweeping {
                durable,
                sweep: Sweep::Drain(Ok(())),
            }));
        }
        assert!(
            self.storage.disk.borrow().claims()?.is_empty(),
            "the reap left an outstanding sandbox claim"
        );
        self.storage.observe(Observation::Reaped);
        Ok(ControlFlow::Break(()))
    }

    pub(super) fn cancel_providers(&mut self) {
        self.provision.draining = true;
        self.cloud.inspection = None;
        self.provision.active.retain(|&id, job| {
            if job.start().is_some() {
                self.storage.observe(Observation::CancelCreate(id));
            }
            job.drain()
        });
        self.cloud.jobs.retain(|&id, active| {
            if active.job.start().is_some() {
                self.storage.observe(Observation::CancelCreate(id));
            }
            active.drain()
        });
    }

    pub(super) fn sweep(&mut self, sweep: Sweep) -> ControlFlow<Result<(), String>, Sweep> {
        let (drained, cleanup) = match sweep {
            Sweep::Drain(result) => {
                let drained = match self.drain(result) {
                    ControlFlow::Continue(result) => {
                        return ControlFlow::Continue(Sweep::Drain(result));
                    }
                    ControlFlow::Break(done) => done,
                };
                self.cleanup = None;
                self.provision.active.clear();
                self.cloud.jobs.clear();
                let cleanup = match self.verify(0) {
                    Ok(Some(done)) => done,
                    Ok(None) => {
                        return ControlFlow::Continue(Sweep::Verify {
                            drained,
                            cleanup: Ok(()),
                        });
                    }
                    Err(why) => Err(why),
                };
                (drained, cleanup)
            }
            Sweep::Verify { drained, cleanup } => match self.drain(cleanup) {
                ControlFlow::Continue(cleanup) => {
                    return ControlFlow::Continue(Sweep::Verify { drained, cleanup });
                }
                ControlFlow::Break(done) => (drained, done),
            },
        };
        ControlFlow::Break(crate::failed_also(drained, self.checked(cleanup)))
    }

    fn checked(&self, cleanup: Result<(), String>) -> Result<(), String> {
        let disk = self.storage.disk.borrow();
        if disk.poisoned() {
            assert!(cleanup.is_err(), "a failed ID repair must block cleanup");
            let remaining = disk.claims()?;
            assert!(
                self.launches.outstanding().any(|item| {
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
        cleanup
    }

    // Finish deletes under their original deadlines. An interrupted create
    // may still need to roll back a checkpoint for an unsent request.
    fn drain(
        &mut self,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>> {
        if self.provision.active.is_empty() && self.cloud.jobs.is_empty() {
            return ControlFlow::Break(settled);
        }
        self.tick();
        let mut timeout = Duration::MAX;
        let ready = match self.advance(&mut timeout) {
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
            self.launches.outstanding().collect()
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
            self.storage.receipts(
                &mut self.launches,
                self.placed,
                &mut self.logged,
                |receipts| cleanup.advance(receipts, |_, role, request| issue(role, request)),
            )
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
            (self.unix(by), self.unix(expires)),
        );
        create.assets = self.assets.get(&which.role()).cloned().unwrap_or_default();
        self.launch(id, which, &create, self.time(by))
    }

    fn unix(&self, at: Duration) -> UnixTime {
        UnixTime::after_epoch(self.origin.saturating_add(at))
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
        let by = start.by;
        let allocated = start.claim.as_ref().is_some_and(Claim::allocated);
        let made = self.storage.receipts(
            &mut self.launches,
            self.placed,
            &mut self.logged,
            |receipts| receipts.created(start, at, result),
        );
        let (sandbox, connection) = match made? {
            Creation::Assigned { id, connection } => (id, connection),
            Creation::Failed(failure) => return Ok(Some(Ready::StartFailed(id, failure))),
        };
        if !allocated {
            assert!(observe_allocation(
                &mut self.resources,
                &mut self.live,
                id,
                on,
                which,
                sandbox
            ));
        }
        let check = match self.provision.admission(connection, cancelled) {
            Admission::Sweep => return Ok(None),
            Admission::Dispose(reason) => return self.dispose(id, &reason),
            Admission::Connect(check) => check,
        };
        let now = self.now();
        self.provision.watch(id, by, now);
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
                    return self.dispose(id, &reason);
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

    pub(super) fn dispose(&mut self, id: u64, reason: &str) -> Result<Option<Ready>, String> {
        self.arrivals.remove(&id);
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        let live = &self.live[&id];
        self.storage.observe(Observation::Console(id));
        let service = self.service();
        self.provision
            .diagnose(id, live, reason, &self.run, self.now(), |reason| {
                self.cloud.submit(commands::Job::console(
                    id,
                    service.ok_or("missing console service")?,
                    &self.run,
                    &live.sandbox,
                    reason,
                ))
            })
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
                let now = self.storage.clock.now();
                if !pending.ready(now, timeout)? {
                    continue;
                }
                let placed = self.placed;
                let storage = &self.storage;
                let mut checkpoint = |launches: &mut Inventory,
                                      which,
                                      claim: &mut Option<Claim>,
                                      at: Checkpoint<'_>| {
                    let written = storage.checkpoint(launches, id, which, placed, claim, at);
                    if let Some(allocated) = claim.as_ref().filter(|c| c.allocated()) {
                        let on = &placed.placement(which.role()).provider;
                        let observed = observe_allocation(
                            &mut self.resources,
                            &mut self.live,
                            id,
                            on,
                            which,
                            allocated.id.clone(),
                        );
                        assert!(observed || written.is_err());
                    }
                    written
                };
                let result = match pending {
                    Pending::Socket(job) => job.step(id, now, |which, claim, at| {
                        checkpoint(&mut self.launches, which, claim, at)
                    }),
                    Pending::Command(active) => active.step(
                        placed,
                        storage,
                        self.provider,
                        &mut self.launches,
                        checkpoint,
                    )?,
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
            ResultOf::Console(reason) => ready.push(Ready::AdmissionFailed(id, reason)),
            ResultOf::Inspected(listed) => {
                for (slot, ended) in listed {
                    if let Some(reason) = self.provision.looked(slot, self.now(), ended) {
                        ready.extend(self.dispose(slot, &reason)?);
                    }
                }
            }
            ResultOf::Created(result) => {
                let start = start.ok_or("missing launch state")?;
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
                let result = self.storage.receipts(
                    &mut self.launches,
                    self.placed,
                    &mut self.logged,
                    |receipts| receipts.after_delete(which, &key, deleted),
                );
                ready.push(Ready::Deleted(id, result));
            }
        }
        Ok(ready)
    }
}

impl Memory {
    fn receipts<T>(
        &self,
        inventory: &mut Inventory,
        placed: &placement::Placed,
        logged: &mut Vec<Entry>,
        write: impl FnOnce(&mut LiveReceipts<'_, super::disk::Buffer>) -> T,
    ) -> T {
        write(&mut LiveReceipts {
            inventory,
            journal: &mut self.disk.borrow_mut().journal,
            placed,
            logged,
        })
    }

    fn checkpoint(
        &self,
        launches: &mut Inventory,
        id: u64,
        which: Which,
        placed: &placement::Placed,
        claim: &mut Option<Claim>,
        checkpoint: Checkpoint<'_>,
    ) -> Result<(), String> {
        launches.checkpoint(which, placed, claim, checkpoint, |dir, next, previous| {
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
        })?;
        self.observe(Observation::Checkpoint(id));
        Ok(())
    }
}
