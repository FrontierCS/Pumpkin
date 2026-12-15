use std::collections::BTreeMap;
use std::time::Duration;

use provider::Meeting;
use stdx::time::Clock as _;
use stdx::{Context as _, Deadline};

use super::tools::Tools;
use super::{Connection, Host, Linux, Ready};
use crate::execution::cleanup::Cleanup;
use crate::execution::commands::{Job, Next};
use crate::execution::provision::{ResultOf, Start};
use crate::sandbox::Which;

#[derive(Default)]
pub(super) struct Cloud<'p> {
    next: u64,
    jobs: BTreeMap<u64, Job<'p, Connection>>,
    tools: Tools,
    pub(super) inspection: Option<u64>,
}

impl<'s> Cloud<'s> {
    pub(super) fn submit(&mut self, job: Job<'s, Connection>) -> u64 {
        let handle = self.next;
        self.next += 1;
        self.jobs.insert(handle, job);
        handle
    }

    fn cancel_inspection(&mut self) {
        if let Some(inspection) = self.inspection.take()
            && self
                .jobs
                .remove(&inspection)
                .is_some_and(|job| job.due().is_none())
        {
            self.tools.cancel(inspection);
        }
    }

    pub(super) fn timeout(&self, now: Duration, upper: Duration) -> Duration {
        let upper = self
            .jobs
            .values()
            .filter_map(Job::due)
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
        if !self.provision.active.is_empty() || self.cleanup.is_some() {
            return Err("cleanup began with an outstanding provider operation".into());
        }
        self.cloud.cancel_inspection();
        let cleanup = self.sandboxes.cleanup(slot)?;
        Ok(self.advance_sweep(cleanup))
    }

    fn advance_sweep(&mut self, mut cleanup: Cleanup) -> Option<Result<(), String>> {
        let id = cleanup.slot;
        let done = cleanup.advance(self.sandboxes, |sandboxes, role, request| {
            let run = sandboxes.run;
            if let Some(service) = sandboxes.operations(role) {
                self.cloud.submit(Job::cleanup(id, service, run, request)?);
                Ok(())
            } else {
                self.provision
                    .cleanup(id, role, run, self.clock.now(), request)
            }
        });
        if done.is_none() {
            self.cleanup = Some(cleanup);
        }
        done
    }

    pub(super) fn finish_run(&mut self) -> Result<(), String> {
        if let Some(done) = self.begin_sweep(0)? {
            return done;
        }
        self.drain_providers()
    }

    pub(super) fn commands(
        &mut self,
        events: &mut Vec<u64>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        let now = self.clock.now();
        let completed = self
            .cloud
            .tools
            .advance(&mut self.poll, now, events)
            .context("polling provider commands")?;
        for (handle, output) in completed {
            // An inspection may have been cancelled while its command was running.
            if let Some(job) = self.cloud.jobs.get_mut(&handle) {
                job.completed(now, output);
            }
        }
        let mut outcome = Ok(());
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
            let Some(next) = job.advance(now, |which| self.sandboxes.issue(which)) else {
                continue;
            };
            let result = match next {
                Next::Run(command, _) => self
                    .cloud
                    .tools
                    .start(&mut self.poll, handle, command, self.clock.now())
                    .context("starting a provider command"),
                Next::Checkpoint(at) => job.checkpoint(at, |which, claim, at| {
                    self.sandboxes.checkpoint(which, claim, at)
                }),
                Next::Done(result) => {
                    let job = self
                        .cloud
                        .jobs
                        .remove(&handle)
                        .ok_or("missing provider command")?;
                    if job.inspecting() {
                        self.cloud.inspection = None;
                    }
                    self.finished(job.slot, job.cancelled, job.into_start(), result, ready)
                }
            };
            outcome = crate::failed_also(outcome, result);
        }
        outcome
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
            ResultOf::Created(created) => {
                let mut start = start.ok_or("missing launch state")?;
                let result = start.finish(created);
                ready.extend(self.register(id, start, cancelled, result)?);
            }
            ResultOf::Inspected(listed) => {
                self.looked(listed, ready)?;
            }
            ResultOf::Cleanup(reply) => {
                let mut cleanup = self.cleanup.take().ok_or("unexpected cleanup result")?;
                cleanup.complete(reply);
                if let Some(done) = self.advance_sweep(cleanup) {
                    ready.push(Ready::WorkFinished(done));
                }
            }
            ResultOf::Deleted(live, deleted) => {
                let result = self
                    .sandboxes
                    .after_delete(live.which, &live.sandbox, deleted);
                ready.push(Ready::Deleted(id, result));
            }
            ResultOf::Console(console) => {
                ready.push(
                    self.provision
                        .reported(id, &self.live[&id].sandbox, console)?,
                );
            }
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

    pub(super) fn drain_providers(&mut self) -> Result<(), String> {
        let mut result = self.cancel_starts();
        self.cloud.jobs.retain(|&handle, job| {
            if job.start().is_some() {
                job.cancel(|| self.cloud.tools.cancel(handle));
            }
            !job.unsent()
        });

        self.cloud.cancel_inspection();
        if self.drained() {
            return result;
        }
        // The wait may have failed. Only rearm outstanding subprocesses and deletions.
        self.poll = carrier::socket::Poll::new().context("opening the cleanup poller")?;
        for job in self.provision.active.values_mut() {
            job.wait = None;
        }
        self.cloud
            .tools
            .rearm(&mut self.poll)
            .context("watching unfinished provider commands")?;
        while !self.drained() {
            let timeout = self
                .cloud
                .timeout(self.clock.now(), self.provider_wait(crate::LOOK));
            let mut events = self
                .poll
                .wait(timeout)
                .context("waiting for provider commands")?;
            let mut ready = Vec::new();
            self.commands(&mut events, &mut ready)?;
            self.providers(&mut events, &mut ready)?;
            for item in ready {
                if let Ready::Deleted(_, deleted) | Ready::WorkFinished(deleted) = item {
                    result = crate::failed_also(result, deleted);
                }
            }
        }
        result
    }

    fn drained(&self) -> bool {
        self.provision.active.is_empty()
            && self.cloud.jobs.is_empty()
            && self.cloud.tools.is_empty()
    }
}
