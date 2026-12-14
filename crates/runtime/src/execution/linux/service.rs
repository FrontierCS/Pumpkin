use std::collections::btree_map::Entry;
use std::io;
use std::ops::Range;
use std::time::Duration;

use carrier::socket::Poll;
use provider::operation::{Source, Time};
use stdx::Context as _;
use stdx::time::Clock as _;
use tls::streams::Watch as _;

use super::{Connection, Creation, Host, Linux, Live, Ready};
use crate::execution::provision::{Job, ResultOf};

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

    pub(super) fn delete_local(&mut self, id: u64, live: Live) -> Result<(), String> {
        self.provision.delete(
            id,
            live.which,
            self.sandboxes.run,
            live.sandbox,
            self.clock.now(),
        )
    }

    pub(super) fn provider_wait(&self, upper: Duration) -> Duration {
        let due = self
            .provision
            .active
            .values()
            .map(|job| job.wait.map_or(Duration::ZERO, |(_, by)| by))
            .min();
        due.map_or(upper, |at| upper.min(at.saturating_sub(self.clock.now())))
    }

    pub(super) fn providers(
        &mut self,
        events: &mut Vec<u64>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        let now = self.clock.now();
        let mut runnable = std::collections::BTreeSet::new();
        for token in events.extract_if(.., |id| TOKENS.contains(id)) {
            let id = token - TOKENS.start;
            if self.provision.active.contains_key(&id) {
                runnable.insert(id);
            }
        }
        runnable.extend(
            self.provision
                .active
                .iter()
                .filter_map(|(&id, job)| job.wait.is_none_or(|(_, at)| now >= at).then_some(id)),
        );
        for id in runnable {
            self.advance_provider(id, ready)?;
        }
        Ok(())
    }

    fn advance_provider(&mut self, id: u64, ready: &mut Vec<Ready>) -> Result<(), String> {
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
        let previous = job.wait;
        let step = job.step(now, |which, claim, at| {
            self.sandboxes.checkpoint(which, claim, at)
        });
        let watch = match (previous, job.wait) {
            (None, Some((interest, _))) => {
                let Source::Socket(socket) = job.source() else {
                    return Err("the live provider did not supply a socket".into());
                };
                self.poll.observe(token, socket.clone(), interest)
            }
            (Some((old, _)), Some((new, _))) if old != new => self.poll.interest(token, new),
            (Some(_), None) => self.poll.close(token),
            _ => Ok(()),
        }
        .context("updating a provider watch");
        let Some(result) = step else { return watch };
        let job = active.remove();
        match result {
            ResultOf::Console(result) => self.startup_console(id, result)?,
            ResultOf::Cleanup(reply) => {
                if let Some(done) = self.resume_sweep(reply)? {
                    ready.push(Ready::WorkFinished(done));
                }
            }
            ResultOf::Ended(result) => self.looked(vec![(id, result)], ready)?,
            ResultOf::Create(made) => {
                let cancelled = job.cancelled;
                let start = job.into_start().ok_or("missing launch state")?;
                let listener = self.listeners.remove(&id).ok_or("lost sandbox listener")?;
                let result = made.map(|created| (created, Connection::Listening(listener)));
                ready.extend(self.register(id, start, cancelled, result)?);
            }
            ResultOf::Delete(which, sandbox, result) => {
                let deleted = match result {
                    Ok(()) => Ok(()),
                    Err(why) => provider::Undeleted::of(vec![(sandbox.clone(), why)]),
                };
                let result = self.sandboxes.after_delete(which, &sandbox, deleted);
                ready.push(self.removed(id, result)?);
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
        let mut result = Ok(());
        for (_, mut job) in self
            .provision
            .active
            .extract_if(.., |_, job| !job.deleting())
        {
            if !job.creating() {
                continue;
            }
            job.cancel();
            // Even when interrupted, an incomplete send must restore the
            // previous checkpoint before the sweep tries to confirm it.
            let made = loop {
                match job.step(self.clock.now(), |which, claim, at| {
                    self.sandboxes.checkpoint(which, claim, at)
                }) {
                    Some(ResultOf::Create(made)) => break made,
                    Some(_) => unreachable!("only creates are cancelled"),
                    None if job.wait.is_none() => {}
                    None => break Err("a cancelled create still awaits I/O".into()),
                }
            };
            let job = job.into_start().ok_or("missing cancelled launch")?;
            if let Err(reason)
            | Ok(Creation::Assigned {
                connection: Err(reason),
                ..
            }) = self.sandboxes.created(
                job.which,
                job.began,
                self.clock.now(),
                job.claim,
                made.map(|created| (created, ())),
            ) {
                result = crate::failed_also(result, Err(reason));
            }
        }
        result
    }
}
