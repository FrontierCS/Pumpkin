//! Command-backed providers return an ownership claim before the rest of
//! startup. Keep driving a dispatched create through cancellation so that
//! its safeguards and discovery checks get their original deadline.

use std::collections::BTreeMap;
use std::time::Duration;

use provider::command::Operations;
use provider::{Console, Created, Listed, Meeting, SandboxId, Undeleted};
use stdx::time::Clock as _;
use stdx::{Context as _, Deadline};

use super::tools::Tools;
use super::{Connection, Host, Linux, Live, Ready};
use crate::execution::cleanup::{Reply, Request};
use crate::execution::commands::{Next, Purpose, Queue};
use crate::execution::provision::Start;
use crate::sandbox::Which;

#[derive(Default)]
pub(super) struct Cloud<'p> {
    jobs: Queue<'p, ResultOf>,
    tools: Tools,
    starts: BTreeMap<u64, Launch>,
    inspection: Option<u64>,
}

struct Launch {
    slot: u64,
    start: Start,
    cancelled: bool,
}

enum ResultOf {
    Created(Result<(Created, Connection), String>),
    Inspected(Vec<(u64, SandboxId)>, Result<Vec<Listed>, String>),
    Deleted(u64, Live, Result<(), Undeleted>),
    Cleanup(Reply),
    Console(u64, Result<Console, String>),
}

impl Cloud<'_> {
    pub(super) fn timeout(&self, now: Duration, upper: Duration) -> Duration {
        let upper = self.jobs.timeout(now, upper);
        self.tools.timeout(now, upper)
    }
}

impl<'s> Cloud<'s> {
    fn release(
        &mut self,
        service: &'s dyn Operations,
        run: &provider::RunTag,
        request: Request<'_>,
    ) -> Result<(), String> {
        match request {
            Request::List => {
                self.jobs
                    .submit(service.list(run), Purpose::Other, |entries| {
                        ResultOf::Cleanup(Reply::Listed(
                            entries.map(|entries| entries.into_iter().map(|e| e.id).collect()),
                        ))
                    });
            }
            Request::Locate(name) => {
                self.jobs
                    .submit(service.locate(run, name), Purpose::Other, |result| {
                        ResultOf::Cleanup(Reply::Located(result))
                    });
            }
            Request::Confirm(claim) => {
                let token = claim.operation().ok_or("missing claim evidence")?;
                self.jobs.submit(
                    service.confirm(run, &claim.id, token)?,
                    Purpose::Other,
                    |result| ResultOf::Cleanup(Reply::Checked(result)),
                );
            }
            Request::Delete(id) => {
                self.jobs.submit(
                    service.delete(run, std::slice::from_ref(id)),
                    Purpose::Other,
                    |result| {
                        ResultOf::Cleanup(Reply::Deleted(result.map_err(|error| error.to_string())))
                    },
                );
            }
        }
        Ok(())
    }
}

impl<'s, H: Host> Linux<'_, 's, '_, H> {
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
        let handle = match meeting {
            Meeting::Local(_) => {
                let (dial, listener) = self.sandboxes.listen(&request.name)?;
                self.provision
                    .create(slot, which, &request, || dial, self.time(by))?;
                self.listeners.insert(slot, listener);
                return Ok(());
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
                self.cloud
                    .jobs
                    .submit(job, Purpose::Launch(which), |result| {
                        ResultOf::Created(
                            result.map(|(made, check)| (made, Connection::Check(check))),
                        )
                    })
            }
            Meeting::Listen { service, .. } => {
                let time = self.time(by);
                let (dials, waiting) = self
                    .sandboxes
                    .issue_tunnels(which)
                    .context("creating tunnel grants")?;
                let job = service.start(&request, dials, time)?;
                self.cloud
                    .jobs
                    .submit(job, Purpose::Launch(which), move |result| {
                        ResultOf::Created(result.and_then(|made| {
                            let tunnels =
                                waiting.connect(made.main, made.relay, |dial, endpoint| {
                                    dial.begin(endpoint, by)
                                })?;
                            Ok((made.created, Connection::Tunnel(Box::new(tunnels))))
                        }))
                    })
            }
        };
        self.cloud.starts.insert(
            handle,
            Launch {
                slot,
                start: Start::new(which, self.clock.now(), by),
                cancelled: false,
            },
        );
        Ok(())
    }

    pub(super) fn inspect_remote(
        &mut self,
        service: &'s dyn Operations,
        slots: Vec<(u64, SandboxId)>,
    ) {
        let job = service.list(self.sandboxes.run);
        self.cloud.inspection = Some(self.cloud.jobs.submit(job, Purpose::Other, move |result| {
            ResultOf::Inspected(slots, result)
        }));
    }

    pub(super) fn begin_sweep(&mut self, slot: u64) -> Result<Option<Result<(), String>>, String> {
        if !self.provision.active.is_empty() || self.cleanup.is_some() {
            return Err("cleanup began with an outstanding provider operation".into());
        }
        self.cleanup = Some(self.sandboxes.cleanup(slot)?);
        self.advance_sweep()
    }

    pub(super) fn resume_sweep(
        &mut self,
        reply: Reply,
    ) -> Result<Option<Result<(), String>>, String> {
        self.cleanup
            .as_mut()
            .ok_or("unexpected cleanup result")?
            .complete(reply);
        self.advance_sweep()
    }

    fn advance_sweep(&mut self) -> Result<Option<Result<(), String>>, String> {
        let mut cleanup = self.cleanup.take().ok_or("missing cleanup state")?;
        let id = cleanup.slot;
        let done = cleanup.advance(self.sandboxes, |sandboxes, role, request| {
            let run = sandboxes.run;
            if let Some(service) = sandboxes.operations(role) {
                self.cloud.release(service, run, request)
            } else {
                self.provision
                    .cleanup(id, role, run, self.clock.now(), request)
            }
        });
        if done.is_none() {
            self.cleanup = Some(cleanup);
        }
        Ok(done)
    }

    pub(super) fn finish_run(&mut self) -> Result<(), String> {
        if let Some(done) = self.begin_sweep(0)? {
            return done;
        }
        self.drain_providers()
    }

    pub(super) fn remove_remote(&mut self, service: &'s dyn Operations, id: u64, live: Live) {
        let job = service.delete(self.sandboxes.run, std::slice::from_ref(&live.sandbox));
        self.cloud.jobs.submit(job, Purpose::Other, move |result| {
            ResultOf::Deleted(id, live, result)
        });
    }

    pub(super) fn failed_remote(&mut self, service: &'s dyn Operations, id: u64) {
        let job = service.console(self.sandboxes.run, &self.live[&id].sandbox);
        self.cloud.jobs.submit(job, Purpose::Other, move |result| {
            ResultOf::Console(id, result)
        });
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
        let mut outcome = Ok(());
        for (id, next) in self.cloud.jobs.advance(now, completed) {
            let result = match next {
                Next::Run(dispatch) => match dispatch.run(
                    |which| self.sandboxes.issue(which),
                    |command, _| {
                        self.cloud
                            .tools
                            .start(&mut self.poll, id, command, self.clock.now())
                    },
                ) {
                    Ok(started) => started.context("starting a provider command"),
                    Err(error) => {
                        self.cloud.jobs.cancel(id);
                        self.launched(id, Err(error), ready)
                    }
                },
                Next::Checkpoint(at) => {
                    let launch = self
                        .cloud
                        .starts
                        .get_mut(&id)
                        .ok_or("missing provider start")?;
                    launch.start.checkpoint(at, |which, claim, at| {
                        self.sandboxes.checkpoint(which, claim, at)
                    })
                }
                Next::Done(result) => self.finished_remote(id, result, ready),
                Next::Sleep(_) => continue,
            };
            outcome = crate::failed_also(outcome, result);
        }
        outcome
    }

    fn finished_remote(
        &mut self,
        handle: u64,
        result: ResultOf,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        match result {
            ResultOf::Created(created) => self.launched(handle, created, ready)?,
            ResultOf::Inspected(slots, result) => {
                self.cloud.inspection = None;
                self.listing = false;
                let listed = slots
                    .into_iter()
                    .map(|(slot, id)| {
                        let ended = result
                            .as_ref()
                            .map(|list| !list.iter().any(|item| item.id == id && !item.ended))
                            .map_err(Clone::clone);
                        (slot, ended)
                    })
                    .collect();
                self.looked(listed, ready)?;
            }
            ResultOf::Cleanup(reply) => {
                if let Some(done) = self.resume_sweep(reply)? {
                    ready.push(Ready::WorkFinished(done));
                }
            }
            ResultOf::Deleted(id, live, deleted) => {
                let result = self
                    .sandboxes
                    .after_delete(live.which, &live.sandbox, deleted);
                ready.push(self.removed(id, result)?);
            }
            ResultOf::Console(id, console) => self.startup_console(id, console)?,
        }
        Ok(())
    }

    fn launched(
        &mut self,
        handle: u64,
        result: Result<(Created, Connection), String>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        let mut launch = self
            .cloud
            .starts
            .remove(&handle)
            .ok_or("missing provider start")?;
        let result = launch.start.finish(result);
        ready.extend(self.register(launch.slot, launch.start, launch.cancelled, result)?);
        Ok(())
    }

    pub(super) fn cancel_launch(&mut self, slot: u64) {
        let Some((&handle, launch)) = self
            .cloud
            .starts
            .iter_mut()
            .find(|(_, launch)| launch.slot == slot)
        else {
            return;
        };
        if self.cloud.jobs.cancel_unsent(handle) {
            self.cloud.starts.remove(&handle);
            self.immediate.push(Ready::StartFailed(
                slot,
                crate::sandbox::StartFailure::Released(
                    "the sandbox was stopped before creation".into(),
                ),
            ));
        } else {
            launch.cancelled = true;
        }
    }

    pub(super) fn drain_providers(&mut self) -> Result<(), String> {
        let mut result = self.cancel_starts();
        self.cloud
            .starts
            .retain(|&id, _| !self.cloud.jobs.cancel_unsent(id));

        if let Some(inspection) = self.cloud.inspection.take()
            && self.cloud.jobs.cancel(inspection)
        {
            self.cloud.tools.cancel(inspection);
        }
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
