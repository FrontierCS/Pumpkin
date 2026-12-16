use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use provider::Meeting;
use schema::ir::Name;
use stdx::time::Clock as _;
use stdx::{Context as _, Deadline};

use super::tools::Tools;
use super::{Batch, Connection, Host, Linux, Ready};
use crate::execution::cleanup::{Cleanup, Progress};
use crate::execution::commands::{Action, Job, Spawn};
use crate::execution::ledger::{Next, Reply, Request};
use crate::execution::provision::ResultOf;
use crate::sandbox::{Start, Which};

pub(super) struct Cloud<'p> {
    next: u64,
    jobs: BTreeMap<u64, Job<'p, Connection>>,
    queue: VecDeque<(u64, Spawn)>,
    tools: Tools,
    pub(super) inspections: BTreeMap<Name, u64>,
}

impl<'s> Cloud<'s> {
    pub(super) fn new(tools: Tools) -> Self {
        Self {
            next: 0,
            jobs: BTreeMap::new(),
            queue: VecDeque::new(),
            tools,
            inspections: BTreeMap::new(),
        }
    }

    pub(super) fn submit(&mut self, job: Job<'s, Connection>) -> u64 {
        let handle = self.next;
        self.next += 1;
        self.jobs.insert(handle, job);
        handle
    }

    fn cancel_inspections(&mut self) {
        for (_, handle) in std::mem::take(&mut self.inspections) {
            if self
                .jobs
                .remove(&handle)
                .is_some_and(|job| job.due().is_none())
            {
                self.tools.cancel(handle);
            }
        }
    }

    pub(super) fn begin_drain(&mut self) {
        self.inspections.clear();
        self.jobs
            .retain(|&handle, job| job.drain(|| self.tools.cancel(handle)));
    }

    // Dispatch on entry to the next wait. A fatal completion in the batch
    // that queued this command must get a chance to cancel it first.
    pub(super) fn prepare(
        &mut self,
        now: Duration,
        upper: Duration,
        inventory: &mut crate::sandbox::Inventory,
    ) -> Duration {
        self.queue.retain(|(handle, spawn)| {
            let Some(job) = self.jobs.get_mut(handle) else {
                return false;
            };
            if let Err(why) = spawn.check(now, job.cancelled) {
                job.completed(now, Err(why));
                return false;
            }
            true
        });
        if self.tools.available()
            && let Some((handle, spawn)) = self.queue.pop_front()
        {
            let interruptible = spawn.interruptible();
            let command = spawn.dispatch(inventory);
            self.tools.start(handle, command, interruptible);
        }
        let upper = self
            .jobs
            .values()
            .filter_map(Job::due)
            .chain(self.queue.iter().map(|(_, spawn)| spawn.by()))
            .fold(upper, |wait, when| wait.min(when.saturating_sub(now)));
        self.tools.timeout(now, upper)
    }
}

impl<H: Host> Linux<'_, '_, '_, H> {
    pub(super) fn launch(
        &mut self,
        slot: u64,
        which: Which,
        ops: bool,
        by: Duration,
        expires: Duration,
    ) -> Result<(), String> {
        let (meeting, request) = self.sandboxes.request(
            which,
            ops,
            self.origin.saturating_add(by),
            self.origin.saturating_add(expires),
        );
        let launch = match meeting {
            Meeting::Local(_) => {
                let (dial, listener) = self.sandboxes.listen(&request.name)?;
                return self.provision.create(
                    slot,
                    which,
                    &request,
                    dial,
                    Connection::Listening(listener),
                    self.time(by),
                );
            }
            Meeting::Private(service) => {
                let time = self.time(by);
                let deadline = Deadline::after(by.saturating_sub(self.clock.now()));
                let dial = self
                    .private
                    .as_mut()
                    .ok_or("missing private listener")?
                    .issue(slot, deadline)
                    .context("registering a private sandbox")?;
                let job = service.start(&request, dial, time)?;
                Job::launch(
                    slot,
                    Start::new(which, self.clock.now(), by),
                    job,
                    |(made, check)| Ok((made, Connection::Check(check))),
                )
            }
            Meeting::Listen { service, .. } => {
                let time = self.time(by);
                let (dials, waiting) = self
                    .sandboxes
                    .issue_tunnels(which)
                    .context("creating tunnel grants")?;
                let job = service.start(&request, dials, time)?;
                Job::launch(
                    slot,
                    Start::new(which, self.clock.now(), by),
                    job,
                    move |made| {
                        let tunnels =
                            waiting.connect(made.main, made.relay, |dial, endpoint| {
                                dial.begin(endpoint, by)
                            })?;
                        Ok((made.created, Connection::Tunnel(Box::new(tunnels))))
                    },
                )
            }
        };
        self.cloud.submit(launch);
        Ok(())
    }

    pub(super) fn begin_sweep(&mut self, slot: u64) -> Result<Option<Result<(), String>>, String> {
        self.cloud.cancel_inspections();
        if self.pending() || self.cleanup.is_some() {
            return Err("cleanup began with an outstanding provider operation".into());
        }
        let known = self.provision.admissions.inventory.outstanding().collect();
        let cleanup = Cleanup::new(slot, self.sandboxes.placed, known)?;
        self.advance_sweep(Box::new(cleanup))
    }

    fn advance_sweep(
        &mut self,
        mut cleanup: Box<Cleanup>,
    ) -> Result<Option<Result<(), String>>, String> {
        let id = cleanup.slot;
        let done = cleanup.advance(|role, request| {
            let sandboxes = &self.sandboxes;
            let run = sandboxes.run;
            if let Some(service) = sandboxes.operations(role) {
                self.cloud.submit(Job::cleanup(id, service, run, request)?);
                Ok(())
            } else {
                self.provision
                    .cleanup(id, role, run, self.clock.now(), request)
            }
        });
        match done {
            Progress::Waiting => self.cleanup = Some(cleanup),
            Progress::Record => self.ledger.submit(Request::Receipt(
                cleanup,
                std::mem::take(&mut self.provision.admissions.inventory),
            ))?,
            Progress::Done(result) => return Ok(Some(result)),
        }
        Ok(None)
    }

    pub(super) fn receipts(&mut self, batch: &mut Batch<'_>) -> Result<(), String> {
        for reply in self.ledger.receive(&mut self.sandboxes.logged)? {
            let result = self.receive(reply, batch.ready);
            batch.record(result);
        }
        Ok(())
    }

    fn receive(&mut self, mut reply: Reply, ready: &mut Vec<Ready>) -> Result<(), String> {
        reply.apply(&mut self.provision.admissions.inventory);
        match reply {
            Reply::Published(result) => ready.push(Ready::Published(result)),
            Reply::Issued(handle, result) => self
                .cloud
                .jobs
                .get_mut(&handle)
                .ok_or("missing launch intent")?
                .issued(result),
            Reply::Command(handle, saved) => self
                .cloud
                .jobs
                .get_mut(&handle)
                .ok_or("missing launch claim")?
                .saved(saved)?,
            Reply::Socket(id, saved) => self
                .provision
                .active
                .get_mut(&id)
                .ok_or("missing local checkpoint")?
                .saved(saved),
            Reply::Persisted(id, claim, result) => {
                let made = self.provision.admissions.persisted(id, &claim, result)?;
                ready.extend(self.register(id, Ok(made))?);
            }
            Reply::Deleted(id, result) => ready.push(Ready::Deleted(id, result)),
            Reply::Sweep(cleanup, _) => {
                ready.extend(self.advance_sweep(cleanup)?.map(Ready::WorkFinished));
            }
        }
        Ok(())
    }

    pub(super) fn commands(
        &mut self,
        events: &mut Vec<u64>,
        batch: &mut Batch<'_>,
    ) -> Result<(), String> {
        let completed = self
            .cloud
            .tools
            .advance(&mut self.poll, self.clock, events)
            .context("polling provider commands")?;
        let now = self.clock.now();
        for (handle, output) in completed {
            // A diagnostic may have been cancelled while its command was running.
            if let Some(job) = self.cloud.jobs.get_mut(&handle) {
                job.completed(now, output);
            }
        }
        // A completion can enqueue more work. Give each existing job one turn.
        let due: Vec<_> = self
            .cloud
            .jobs
            .iter()
            .filter_map(|(&handle, job)| job.due().is_some_and(|at| at <= now).then_some(handle))
            .collect();
        for handle in due {
            let job = self
                .cloud
                .jobs
                .get_mut(&handle)
                .ok_or("missing provider command")?;
            let Some(next) = job.advance(
                self.clock.now(),
                handle,
                self.sandboxes.placed,
                &mut self.provision.admissions.inventory,
            ) else {
                continue;
            };
            match next {
                Action::Run(spawn) => self.cloud.queue.push_back((handle, spawn)),
                Action::Write(request) => self.ledger.submit(request)?,
                Action::Done(result) => {
                    let job = self
                        .cloud
                        .jobs
                        .remove(&handle)
                        .ok_or("missing provider command")?;
                    if job.inspecting() {
                        self.cloud.inspections.retain(|_, h| *h != handle);
                    }
                    let done = self.finished(
                        job.slot,
                        job.cancelled,
                        job.into_start(),
                        result,
                        batch.ready,
                    );
                    batch.record(done);
                }
            }
        }
        Ok(())
    }

    pub(super) fn finished(
        &mut self,
        id: u64,
        cancelled: bool,
        start: Option<Start>,
        result: ResultOf<Connection>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        match result {
            ResultOf::Created(result) => {
                let start = start.ok_or("missing launch state")?;
                match self.provision.admissions.begin(
                    id,
                    start,
                    self.clock.now(),
                    cancelled,
                    result,
                    &mut self.sandboxes.logged,
                )? {
                    Next::Persist(write) => self.ledger.submit(write)?,
                    Next::Registered(made) => ready.extend(self.register(id, made)?),
                }
            }
            ResultOf::Inspected(listed) => {
                self.looked(listed, ready)?;
            }
            ResultOf::Cleanup(reply) => {
                let mut cleanup = self.cleanup.take().ok_or("unexpected cleanup result")?;
                cleanup.complete(reply, &self.provision.admissions.inventory);
                ready.extend(self.advance_sweep(cleanup)?.map(Ready::WorkFinished));
            }
            ResultOf::Deleted(live, deleted) => {
                let removals = self.provision.admissions.inventory.after_delete(
                    self.sandboxes.placed,
                    &mut self.sandboxes.logged,
                    live.which,
                    &live.sandbox,
                    deleted,
                );
                self.ledger.submit(Request::Deleted(id, removals))?;
            }
            ResultOf::Console(reason) => ready.push(Ready::AdmissionFailed(id, reason)),
        }
        Ok(())
    }

    pub(super) fn cancel_launch(&mut self, slot: u64) {
        let Some((&handle, launch)) = self
            .cloud
            .jobs
            .iter_mut()
            .find(|(_, launch)| launch.slot == slot && launch.start().is_some())
        else {
            return;
        };
        if launch.unsent() {
            self.cloud.jobs.remove(&handle);
            self.immediate.push(Ready::StartFailed(
                slot,
                crate::sandbox::StartFailure::Released(
                    "the sandbox was stopped before creation".into(),
                ),
            ));
        } else {
            launch.cancel(|| self.cloud.tools.cancel(handle));
        }
    }

    pub(super) fn poll_providers(
        &mut self,
        upper: Duration,
        batch: &mut Batch<'_>,
    ) -> Result<Vec<u64>, String> {
        let timeout = self.cloud.prepare(
            self.clock.now(),
            self.provider_wait(upper),
            &mut self.provision.admissions.inventory,
        );
        let mut events = self
            .poll
            .wait(timeout)
            .context("waiting for provider commands")?;
        self.provider_wake.clear(&mut events)?;
        self.commands(&mut events, batch)?;
        self.providers(&mut events, batch)?;
        self.receipts(batch)?;
        Ok(events)
    }

    pub(super) fn wait_for_providers(&mut self) -> Result<(), String> {
        let mut result = self.cancel_starts();
        if self.drained() {
            return result;
        }
        if let Err(why) = self.rearm() {
            return crate::failed_also(result, Err(why));
        }
        while !self.drained() {
            let mut ready = Vec::new();
            let mut batch = Batch {
                ready: &mut ready,
                result,
            };
            let polled = self.poll_providers(crate::LOOK, &mut batch);
            result = crate::failed_also(batch.result, crate::execution::provision::drained(ready));
            if let Err(why) = polled {
                return crate::failed_also(result, Err(why));
            }
        }
        result
    }

    fn rearm(&mut self) -> Result<(), String> {
        // The wait may have failed. Rearm only the remaining provider operations.
        self.poll = carrier::socket::Poll::new().context("opening the cleanup poller")?;
        self.provider_wake.watch(&mut self.poll)?;
        for job in self.provision.active.values_mut() {
            if job.wait.interest().is_some() {
                job.wait = crate::execution::provision::Wait::Ready;
            }
        }
        self.cloud
            .tools
            .rearm(&mut self.poll)
            .context("watching unfinished provider commands")
    }

    fn pending(&self) -> bool {
        !self.provision.active.is_empty() || !self.cloud.jobs.is_empty() || !self.ledger.idle()
    }

    fn drained(&self) -> bool {
        !self.pending()
            && self.cloud.tools.is_empty()
            && self
                .provider_io
                .as_ref()
                .is_none_or(super::service::ProviderIo::idle)
    }
}
