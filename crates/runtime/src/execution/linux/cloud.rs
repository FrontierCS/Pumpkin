use std::collections::VecDeque;
use std::time::Duration;

use provider::Meeting;
use stdx::time::Clock as _;
use stdx::{Context as _, Deadline};

use super::tools::Tools;
use super::{Batch, Connection, Host, Linux};
use crate::execution::cleanup::WaitFor;
use crate::execution::commands::{Job, Spawn};
use crate::execution::provision::{Provision, Provisioner, Turn};
use crate::sandbox::{Start, Which};

pub(super) struct Cloud {
    queue: VecDeque<(u64, Spawn)>,
    tools: Tools,
}

impl Cloud {
    pub(super) fn new(tools: Tools) -> Self {
        Self {
            queue: VecDeque::new(),
            tools,
        }
    }

    pub(super) fn stop(&mut self, handle: u64) {
        self.tools.cancel(handle);
    }

    // Dispatch on entry to the next wait. A fatal completion in the batch
    // that queued this command must get a chance to cancel it first.
    pub(super) fn prepare(
        &mut self,
        now: Duration,
        upper: Duration,
        provision: &mut Provision<'_, Connection>,
    ) -> Duration {
        self.queue.retain(|(handle, spawn)| {
            let Some(job) = provision.commands.get_mut(handle) else {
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
            let command = spawn.dispatch(&mut provision.inventory);
            self.tools.start(handle, command, interruptible);
        }
        let upper = provision
            .commands
            .values()
            .filter_map(Job::due)
            .chain(self.queue.iter().map(|(_, spawn)| spawn.by()))
            .fold(upper, |wait, when| wait.min(when.saturating_sub(now)));
        self.tools.timeout(now, upper)
    }
}

impl<H: Host> Linux<'_, '_, H> {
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
                self.provision.listeners.open(slot, which, request, by);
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
        self.provision.submit(launch);
        Ok(())
    }

    pub(super) fn receipts(&mut self, batch: &mut Batch<'_>) -> Result<(), String> {
        for mut reply in self.ledger.receive(&mut self.sandboxes.logged)? {
            reply.apply(&mut self.provision.inventory);
            let result = self.received(reply, batch.ready);
            batch.record(result);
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
            if let Some(job) = self.provision.commands.get_mut(&handle) {
                job.completed(now, output);
            }
        }
        // A completion can enqueue more work. Give each existing job one turn.
        let due: Vec<_> = self
            .provision
            .commands
            .iter()
            .filter_map(|(&handle, job)| job.due().is_some_and(|at| at <= now).then_some(handle))
            .collect();
        for handle in due {
            match self.advance_command(handle)? {
                Some(Turn::Spawn(spawn)) => self.cloud.queue.push_back((handle, spawn)),
                Some(Turn::Ended(ended)) => {
                    let done = self.finished(ended, batch.ready);
                    batch.record(done);
                }
                None => {}
            }
        }
        Ok(())
    }

    pub(super) fn poll_providers(
        &mut self,
        upper: Duration,
        batch: &mut Batch<'_>,
    ) -> Result<Vec<u64>, String> {
        self.start_listener()?;
        let timeout = self.cloud.prepare(
            self.clock.now(),
            self.provider_wait(upper),
            &mut self.provision,
        );
        let mut events = self
            .poll
            .wait(timeout)
            .context("waiting for provider commands")?;
        self.provider_wake.clear(&mut events)?;
        self.complete_listener(batch.ready)?;
        self.commands(&mut events, batch)?;
        self.providers(&mut events, batch)?;
        self.receipts(batch)?;
        Ok(events)
    }

    pub(super) fn wait_for_providers(&mut self, wait: WaitFor) -> Result<(), String> {
        let mut result = self.cancel_starts();
        if self.drained(wait) {
            return result;
        }
        if let Err(why) = self.rearm() {
            return crate::failed_also(result, Err(why));
        }
        while !self.drained(wait) {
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

    fn drained(&self, wait: WaitFor) -> bool {
        self.provision.active.is_empty()
            && self.provision.commands.is_empty()
            && !self.saving()
            && self.cloud.tools.is_empty()
            && self.local.as_ref().is_none_or(|local| {
                local.provider.idle()
                    && (wait == WaitFor::Providers
                        || (self.provision.listeners.idle() && local.listeners.idle()))
            })
    }
}
