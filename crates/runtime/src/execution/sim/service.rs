use std::collections::{BTreeSet, btree_map};
use std::io;
use std::ops::ControlFlow;
use std::time::Duration;

use provider::operation::{Completion, Peer, Request as Local, Source, Time};
use provider::simulation::Backend;
use provider::{SandboxId, UnixTime};
use schema::ir::Name;

use super::cloud::{Active, Check};
use super::{
    Claim, Io, Live, Memory, Observation, Ready, ReapCrash, Sandbox, Shutdown, SimulationFault,
    Stopped, Which, World,
};
use crate::execution::cleanup::{Cleanup, Progress, Reply, Request, Sweep, WaitFor};
use crate::execution::provision::{Advance, Job, ResultOf, Wait};
use crate::execution::{commands, ledger};
use crate::record::claim::Ownership;
use crate::record::replace::Publication;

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
        storage.crashed.set(true);
        return Ok(None);
    }
    Ok(Some(reply))
}

enum Pending<'a, 'p> {
    Socket(&'a mut Job<'p, Check<'p>>),
    Command(&'a mut Active<'p>),
}

impl Pending<'_, '_> {
    fn ready(
        &self,
        now: Duration,
        timeout: &mut Duration,
        bytes: &mut u64,
        busy: bool,
    ) -> Result<bool, String> {
        let wait = match self {
            Self::Socket(job) => match job.wait {
                Wait::Saving | Wait::Running => return Ok(false),
                Wait::Queued(_) if busy => return Ok(false),
                Wait::Socket(interest, by) if now < by => {
                    let grant = job
                        .source()
                        .and_then(Source::simulated)
                        .ok_or("simulation requires a virtual provider socket")?;
                    let turn = grant(interest);
                    *bytes += turn.transferred;
                    (!turn.ready).then_some(by)
                }
                _ => None,
            },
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

pub(super) enum Reaping {
    Start(Option<ReapCrash>),
    Sweeping { durable: usize, sweep: Sweep },
}

impl World<'_> {
    pub(super) fn crash(&mut self, why: &str) -> Stopped {
        self.storage.crashed.set(true);
        why.to_owned().into()
    }

    pub(super) fn lost(&mut self) {
        self.storage
            .bytes
            .borrow_mut()
            .truncate(self.storage.durable.get());
        self.logged.clear();
        self.cleanup = None;
        self.writes.clear();
        self.provider_io = None;
        self.live.clear();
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
        self.disk.restart()?;
        let published = self.disk.verdict().is_some();
        if !published {
            self.disk.finish(&crate::record::lost())?;
        }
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
        self.storage.observe(Observation::Reaped);
        Ok(ControlFlow::Break(()))
    }
}

impl Shutdown for World<'_> {
    fn finish_capture(&mut self) -> Result<Option<crate::model::Completion>, String> {
        self.finish_model()
    }

    fn begin_drain(&mut self) {
        self.provision.draining = true;
        self.provision.listeners.drain();
        self.cloud.inspections.clear();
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

    // Finish deletes under their original deadlines. An interrupted create
    // may still need to roll back a checkpoint for an unsent request.
    fn drain_providers(
        &mut self,
        wait: WaitFor,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>> {
        if self.provision.active.is_empty()
            && self.cloud.jobs.is_empty()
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

    fn finish_sweep(&self, cleanup: Result<(), String>) -> Result<(), String> {
        let disk = &self.disk;
        if disk.poisoned() {
            assert!(cleanup.is_err(), "a failed ID repair must block cleanup");
            let remaining = disk.claims()?;
            assert!(
                self.provision
                    .admissions
                    .inventory
                    .outstanding()
                    .any(|item| {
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
            self.storage.crashed.set(true);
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
    fn observe_allocation(&mut self, id: u64, live: Live) -> bool {
        let on = &self.placed.placement(live.which.role()).provider;
        let slots = self.resources.entry(on).or_default();
        let btree_map::Entry::Vacant(slot) = slots.entry(live.sandbox.as_str().to_owned()) else {
            return false;
        };
        slot.insert(id);
        self.live.insert(id, live);
        true
    }

    pub(super) fn verify(&mut self, id: u64) -> Result<Option<Result<(), String>>, String> {
        if !self.provision.active.is_empty()
            || !self.cloud.jobs.is_empty()
            || self.cleanup.is_some()
        {
            return Err("work cleanup began with outstanding provider operations".into());
        }
        self.cloud.inspections.clear();
        let known = if self.restarted() {
            self.disk.claims()?
        } else {
            self.provision.admissions.inventory.outstanding().collect()
        };
        let cleanup = Cleanup::new(id, self.placed, known)?;
        Ok(self.advance_cleanup(Box::new(cleanup)))
    }

    fn advance_cleanup(&mut self, mut cleanup: Box<Cleanup>) -> Option<Result<(), String>> {
        let id = cleanup.slot;
        let now = self.now();
        let restarted = self.restarted();
        loop {
            match cleanup.advance(|role, request: Request<'_>| {
                if let Some(remote) = self.remote(role) {
                    self.cloud.submit(
                        remote.peer,
                        commands::Job::cleanup(id, remote.service, &self.run, request)?,
                    )
                } else {
                    self.provision.cleanup(id, role, &self.run, now, request)
                }
            }) {
                Progress::Waiting => {
                    self.cleanup = Some(cleanup);
                    return None;
                }
                Progress::Record if restarted => cleanup.record(self),
                Progress::Record => {
                    let inventory = std::mem::take(&mut self.provision.admissions.inventory);
                    self.enqueue(ledger::Request::Receipt(cleanup, inventory));
                    return None;
                }
                Progress::Done(done) => return Some(done),
            }
        }
    }

    fn deleted(&mut self, on: &Name, key: &SandboxId) -> Result<(), String> {
        // A list can reveal a create whose reply never reached the driver.
        let Some(id) = self
            .resources
            .get_mut(on)
            .and_then(|slots| slots.remove(key.as_str()))
        else {
            self.storage.observe(Observation::Reclaimed {
                provider: on.clone(),
                id: key.as_str().to_owned(),
            });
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

    pub(super) fn time(&self, by: Duration) -> Time {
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
        result: ledger::Registration<Check<'p>>,
    ) -> Result<Option<Ready>, String> {
        let ledger::Assigned {
            live,
            by,
            allocated,
            connection,
        } = match result {
            Ok(assigned) => assigned,
            Err(failure) => {
                self.provision.listeners.close(id);
                return Ok(Some(Ready::StartFailed(id, failure)));
            }
        };
        let which = live.which;
        if !allocated {
            assert!(self.observe_allocation(id, live));
        }
        if self.provision.draining {
            return Ok(None);
        }
        let check = match connection {
            Err(reason) => return self.dispose(id, &reason),
            Ok(check) => check,
        };
        let now = self.now();
        self.provision
            .watch(id, by, now, self.placed.placement(which.role()));
        // The launch may have succeeded even though boot has failed. Keep
        // inspection armed so the driver discovers the exit itself.
        let sandbox = &self.live[&id].sandbox;
        let boot = match self.backend(which.role()) {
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
                let script = match which {
                    Which::Agent(agent) => self.scripts.get(&agent),
                    _ => None,
                };
                for member in which.members(id, self.placed.workflow()) {
                    let peer = Sandbox::new(member, which, script, &self.storage)
                        .map_err(|why| why.to_string())?;
                    if self.peers.insert(member, peer).is_some()
                        || self.snapshots.contains_key(&member)
                    {
                        return Err(format!("sandbox socket {member} was created twice"));
                    }
                }
                if self.provision.plans.contains_key(&which.role()) {
                    self.peer(id).map_err(|e| e.to_string())?.interest = None;
                    self.provision.listeners.accept(id);
                    return Ok(None);
                }
                return Ok(Some(Ready::Connected(id)));
            }
            *timeout = (*timeout).min(at.saturating_sub(now));
        }
        if let Some((id, due)) = self.provision.next_look(&self.cloud.inspections) {
            *timeout = (*timeout).min(due.saturating_sub(now));
            if now >= due {
                let live = &self.live[&id];
                if let Some(remote) = self.remote(live.which.role()) {
                    let on = &self.placed.placement(live.which.role()).provider;
                    let slots = self.provision.batch(on, &self.live);
                    for &(slot, _) in &slots {
                        self.storage.observe(Observation::Inspect(slot));
                    }
                    let job = commands::Job::inspect(id, remote.service, &self.run, slots);
                    let active = Active::new(remote.peer, job);
                    crate::execution::register(&mut self.cloud.inspections, on.clone(), active);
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
        self.provision.listeners.close(id);
        self.arrivals.remove(&id);
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        let live = &self.live[&id];
        self.storage.observe(Observation::Console(id));
        let remote = self.remote(live.which.role());
        self.provision
            .diagnose(id, live, reason, &self.run, self.now(), |reason| {
                let remote = remote.ok_or("missing console service")?;
                self.cloud.submit(
                    remote.peer,
                    commands::Job::console(id, remote.service, &self.run, &live.sandbox, reason),
                )
            })
    }

    pub(super) fn delete(&mut self, id: u64) -> Result<(), String> {
        self.provision.listeners.close(id);
        self.storage.observe(Observation::Delete(id));
        let live = self.live.get(&id).ok_or("unknown simulated sandbox")?;
        self.provision
            .admissions
            .inventory
            .deleting(self.placed, live.which, &live.sandbox);
        if let Some(remote) = self.remote(live.which.role()) {
            self.cloud.submit(
                remote.peer,
                commands::Job::delete(id, remote.service, &self.run, live.clone()),
            )
        } else {
            if let Some(write) = self.provision.delete(
                id,
                live.clone(),
                &self.run,
                self.now(),
                self.placed,
                &mut self.logged,
            )? {
                self.enqueue(write);
            }
            Ok(())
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

    pub(super) fn providers(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        self.provider_reply(timeout);
        let ready = self.flush_writes(timeout)?;
        if !ready.is_empty() {
            return Ok(ready);
        }
        let count =
            self.provision.active.len() + self.cloud.jobs.len() + self.cloud.inspections.len();
        if count == 0 {
            return Ok(Vec::new());
        }
        let [.., high, low, batch] = self.schedule.to_be_bytes();
        let first = usize::from(u16::from_be_bytes([high, low])) % count;
        let mut budget = 1 + usize::from(batch) % count;
        let recovering = self.restarted();
        'batch: for range in [first..count, 0..first] {
            let sockets = self
                .provision
                .active
                .iter_mut()
                .map(|(&id, job)| (id, Pending::Socket(job)));
            let commands = self
                .cloud
                .jobs
                .values_mut()
                .chain(self.cloud.inspections.values_mut())
                .map(|active| (active.job.slot, Pending::Command(active)));
            for (id, pending) in sockets.chain(commands).skip(range.start).take(range.len()) {
                let now = self.storage.clock.now();
                let busy = self.provider_io.is_some();
                if !pending.ready(now, timeout, &mut self.socket_bytes, busy)? {
                    continue;
                }
                let result = match pending {
                    Pending::Socket(job) => {
                        let inventory = &mut self.provision.admissions.inventory;
                        if !matches!(job.wait, Wait::Queued(_))
                            && let Some(done) = job.step(id, now, self.placed, inventory)
                        {
                            Some(done)
                        } else if let Some(reply) =
                            dispatch(&mut self.provider_io, id, job, &self.storage, self.origin)?
                        {
                            job.completed(reply);
                            job.step(id, now, self.placed, inventory)
                        } else {
                            None
                        }
                    }
                    Pending::Command(active) => active.step(
                        self.placed,
                        &self.storage,
                        &mut self.disk,
                        &mut self.provision.admissions.inventory,
                        &mut self.cloud.spawn_at,
                    ),
                };
                match result {
                    Some(Advance::Write(write)) => self.writes.push_back((now, write)),
                    Some(Advance::Done(done)) => {
                        return self.deliver(id, done, timeout, recovering);
                    }
                    None => {}
                }
                budget -= 1;
                if budget == 0 || (!recovering && self.storage.crashed.get()) {
                    break 'batch;
                }
            }
        }
        self.flush_writes(timeout)
    }

    fn deliver(
        &mut self,
        id: u64,
        done: ResultOf<Check<'p>>,
        timeout: &mut Duration,
        recovering: bool,
    ) -> Result<Vec<Ready>, String> {
        let mut ready = self.flush_writes(timeout)?;
        if recovering || !self.restarted() {
            ready.extend(self.finished(id, done)?);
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
            if self.restarted() {
                break;
            }
        }
        Ok(ready)
    }

    fn finished(&mut self, id: u64, result: ResultOf<Check<'p>>) -> Result<Vec<Ready>, String> {
        let mut ready = Vec::new();
        let (cancelled, start) = if let Some(job) = self.provision.active.remove(&id) {
            (job.cancelled, job.into_start())
        } else if matches!(result, ResultOf::Inspected(_)) {
            self.cloud
                .inspections
                .retain(|_, active| active.job.slot != id);
            (false, None)
        } else {
            let job = self
                .cloud
                .jobs
                .remove(&id)
                .ok_or("lost provider operation")?
                .job;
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
                cleanup.complete(reply, &self.provision.admissions.inventory);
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
                match self.provision.admissions.begin(
                    id,
                    start,
                    self.now(),
                    cancelled,
                    result,
                    &mut self.logged,
                )? {
                    ledger::Next::Persist(request) => self.enqueue(request),
                    ledger::Next::Registered(made) => ready.extend(self.created(id, made)?),
                }
            }
            ResultOf::Deleted(request, deleted) => {
                self.removed(id, &request, deleted)?;
            }
        }
        Ok(ready)
    }

    fn removed(
        &mut self,
        id: u64,
        request: &Live,
        deleted: Result<(), provider::Undeleted>,
    ) -> Result<(), String> {
        let which = request.which;
        let key = &request.sandbox;
        let live = self
            .live
            .get(&id)
            .ok_or("missing sandbox for deletion receipt")?;
        if &live.sandbox != key || live.which.role() != which.role() {
            return Err("unexpected sandbox deletion receipt".into());
        }
        if deleted.is_ok() {
            self.deleted(&self.placed.placement(which.role()).provider, key)?;
        }
        let removals = self.provision.admissions.inventory.after_delete(
            self.placed,
            &mut self.logged,
            which,
            key,
            deleted,
        );
        self.enqueue(ledger::Request::Deleted(id, removals));
        Ok(())
    }

    pub(super) fn enqueue(&mut self, request: ledger::Request) {
        self.writes.push_back((self.now(), request));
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
        let mut reply = match disk.write(request, &mut self.logged, &self.storage) {
            ControlFlow::Continue(next) => return Ok(Some(next)),
            ControlFlow::Break(reply) => reply,
        };
        reply.apply(&mut self.provision.admissions.inventory);
        if let ledger::Reply::Command(id, saved) | ledger::Reply::Socket(id, saved) = &reply {
            if let Some(claim) = saved.claim.as_ref().filter(|c| c.allocated()) {
                assert_eq!(
                    claim.provider,
                    self.placed.placement(saved.which.role()).provider
                );
                let observed = self.observe_allocation(
                    *id,
                    Live {
                        which: saved.which,
                        sandbox: claim.id.clone(),
                    },
                );
                assert!(observed || saved.result.is_err());
            }
            if torn {
                assert!(saved.result.is_err() && self.disk.claims().is_err());
                self.storage.crashed.set(true);
            }
            if saved.result.is_ok() {
                self.storage.observe(Observation::Checkpoint(*id));
                if self.storage.inject(SimulationFault::LoseCheckpoint) {
                    self.storage.crashed.set(true);
                    return Ok(None);
                }
            }
        }
        self.received(reply, ready)?;
        Ok(None)
    }

    fn received(&mut self, reply: ledger::Reply, ready: &mut Vec<Ready>) -> Result<(), String> {
        match reply {
            ledger::Reply::Published(result) if self.restarted() => {
                result?;
                return Err("the driver stopped after syncing the verdict directory".into());
            }
            ledger::Reply::Published(result) => ready.push(Ready::Published(result)),
            ledger::Reply::Issued(id, result) => {
                let active = self
                    .cloud
                    .jobs
                    .get_mut(&id)
                    .ok_or("missing launch intent")?;
                active.job.issued(result);
                match active.step(
                    self.placed,
                    &self.storage,
                    &mut self.disk,
                    &mut self.provision.admissions.inventory,
                    &mut self.cloud.spawn_at,
                ) {
                    Some(Advance::Write(write)) => self.enqueue(write),
                    Some(Advance::Done(done)) => ready.extend(self.finished(id, done)?),
                    None => {}
                }
            }
            ledger::Reply::Command(id, saved) => {
                let active = self.cloud.jobs.get_mut(&id).ok_or("missing launch claim")?;
                active.job.saved(saved)?;
                if let Some(due) = active.job.due() {
                    active.wake = due;
                }
            }
            ledger::Reply::Socket(id, saved) => self
                .provision
                .active
                .get_mut(&id)
                .ok_or("missing local checkpoint")?
                .saved(saved),
            ledger::Reply::Persisted(id, claim, result) => {
                let made = self.provision.admissions.persisted(id, &claim, result)?;
                ready.extend(self.created(id, Ok(made))?);
            }
            ledger::Reply::Deleted(id, result) => {
                if result.is_ok() {
                    self.storage.observe(Observation::ReleaseRecorded(id));
                }
                ready.push(Ready::Deleted(id, result));
            }
            ledger::Reply::Sweep(cleanup, _) => {
                ready.extend(self.advance_cleanup(cleanup).map(Ready::WorkFinished));
            }
        }
        Ok(())
    }
}
