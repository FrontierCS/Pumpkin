use std::collections::btree_map::Entry;
use std::io;
use std::ops::Range;
use std::time::Duration;

use carrier::socket::Poll;
use provider::operation::{Completion, Request, Source, Time};
use stdx::Context as _;
use stdx::time::Clock as _;
use tls::streams::Watch as _;

use super::worker::{Wake, Worker};
use super::{Batch, Host, Linux};
use crate::execution::provision::{Advance, Job, Wait};

pub(super) type ProviderIo = Worker<(u64, Request), (u64, Completion)>;

pub(super) fn start<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    wake: &Wake,
) -> Result<ProviderIo, String> {
    Worker::start(
        scope,
        "provider I/O",
        wake,
        1,
        |(id, request): (u64, Request)| (id, request.execute()),
    )
}

// Sandbox slots and upstream requests both have monotone, run-local numbers.
pub(super) const TOKENS: Range<u64> = (Poll::EXTERNAL.start + (1 << 61))..Poll::EXTERNAL.end;

impl<H: Host> Linux<'_, '_, '_, H> {
    pub(super) fn time(&self, by: Duration) -> Time {
        let now = self.clock.now();
        Time {
            machine: stdx::time::Machine.now(),
            now,
            by,
            unix: self.origin.saturating_add(now),
        }
    }

    pub(super) fn provider_wait(&self, upper: Duration) -> Duration {
        let due = self
            .provision
            .active
            .values()
            .filter_map(|job| job.wait.due())
            .min();
        due.map_or(upper, |at| upper.min(at.saturating_sub(self.clock.now())))
    }

    pub(super) fn providers(
        &mut self,
        events: &mut Vec<u64>,
        batch: &mut Batch<'_>,
    ) -> Result<(), String> {
        if let Some(local) = &mut self.local {
            match local.provider.receive() {
                Ok(Some((id, reply))) => {
                    if let Some(job) = self.provision.active.get_mut(&id) {
                        job.completed(reply);
                    }
                }
                Ok(None) => {}
                Err(why) => self.provider_stopped(why),
            }
        }
        let now = self.clock.now();
        let mut runnable = std::collections::BTreeSet::new();
        for token in events.extract_if(.., |id| TOKENS.contains(id)) {
            let id = token - TOKENS.start;
            if self
                .provision
                .active
                .get(&id)
                .is_some_and(|job| job.wait.interest().is_some())
            {
                runnable.insert(id);
            } else {
                self.poll
                    .close(token)
                    .context("closing a cancelled provider watch")?;
            }
        }
        runnable.extend(
            self.provision
                .active
                .iter()
                .filter_map(|(&id, job)| job.wait.due().is_some_and(|at| now >= at).then_some(id)),
        );
        for id in runnable {
            self.advance_provider(id, batch)?;
        }
        if let Some(local) = &mut self.local
            && local.provider.idle()
            && let Some(request) = self
                .provision
                .active
                .iter_mut()
                .find_map(|(&id, job)| job.request().map(|request| (id, request)))
            && let Err(why) = local.provider.submit(request)
        {
            self.provider_stopped(why);
        }
        Ok(())
    }

    fn provider_stopped(&mut self, why: String) {
        if let Some(job) = self
            .provision
            .active
            .values_mut()
            .find(|job| matches!(job.wait, Wait::Running))
        {
            job.completed(Completion::Stopped(why));
        }
    }

    fn advance_provider(&mut self, id: u64, batch: &mut Batch<'_>) -> Result<(), String> {
        let token = TOKENS
            .start
            .checked_add(id)
            .filter(|id| TOKENS.contains(id))
            .ok_or("too many provider operations")?;
        let Entry::Occupied(mut active) = self.provision.active.entry(id) else {
            return Err("missing provider operation".into());
        };
        let job = active.get_mut();
        let now = self.clock.now();
        let previous = job.wait.interest();
        let step = job.step(
            id,
            now,
            self.sandboxes.placed,
            &mut self.provision.admissions.inventory,
        );
        let watch = match (previous, job.wait.interest()) {
            (None, Some(interest)) => {
                let Some(Source::Socket(socket)) = job.source() else {
                    return Err("the live provider did not supply a socket".into());
                };
                self.poll.observe(token, socket.clone(), interest)
            }
            (Some(old), Some(new)) if old != new => self.poll.interest(token, new),
            (Some(_), None) => self.poll.close(token),
            _ => Ok(()),
        }
        .context("updating a provider watch");
        match step {
            None => {}
            Some(Advance::Write(write)) => self.ledger.submit(write)?,
            Some(Advance::Done(result)) => {
                let job = active.remove();
                let done = self.finished(id, job.cancelled, job.into_start(), result, batch.ready);
                if !self.provision.draining {
                    return crate::failed_also(done, watch);
                }
                batch.record(done);
            }
        }
        watch
    }

    pub(super) fn cancel_inspection(&mut self, id: u64) -> io::Result<()> {
        if self.provision.active.get(&id).is_some_and(Job::inspecting) {
            self.provision.active.remove(&id);
            self.poll.close(TOKENS.start + id)?;
        }
        Ok(())
    }

    pub(super) fn cancel_starts(&mut self) -> Result<(), String> {
        // Restore incomplete sends even if opening the cleanup poller fails.
        let mut waiting = Vec::new();
        let mut finished = Vec::new();
        for (id, mut job) in self.provision.active.extract_if(.., |_, job| {
            job.start().is_some() && job.wait.due().is_some()
        }) {
            loop {
                match job.step(
                    id,
                    self.clock.now(),
                    self.sandboxes.placed,
                    &mut self.provision.admissions.inventory,
                ) {
                    Some(Advance::Write(write)) => {
                        self.ledger.submit(write)?;
                        waiting.push((id, job));
                        break;
                    }
                    Some(Advance::Done(result)) => {
                        finished.push((id, job.into_start(), result));
                        break;
                    }
                    None if matches!(job.wait, Wait::Ready) => {}
                    None => {
                        waiting.push((id, job));
                        break;
                    }
                }
            }
        }
        self.provision.active.extend(waiting);
        let mut settled = Ok(());
        for (id, start, result) in finished {
            settled = crate::failed_also(
                settled,
                self.finished(id, true, start, result, &mut Vec::new()),
            );
        }
        settled
    }
}
