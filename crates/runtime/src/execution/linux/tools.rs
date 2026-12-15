//! Keep command pipes and exit notifications on the owner's socket poller.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;
use std::time::Duration;

use carrier::socket::Poll;
use provider::command::{Cause, Command, Failure, Output};
use stdx::process::{Channel, Running};
use stdx::time::Clock;
use tls::streams::Watch as _;

use crate::execution::commands::Dispatch;

pub(super) const TOKENS: Range<u64> =
    (Poll::EXTERNAL.start + (1 << 60))..(Poll::EXTERNAL.start + (1 << 61));
const CHANNELS: usize = 4;

#[derive(Default)]
pub(super) struct Tools {
    active: BTreeMap<u64, Tool>,
    ready: BTreeSet<u64>,
    completed: Vec<(u64, Output)>,
}

struct Tool {
    process: Running,
    watched: [bool; CHANNELS],
}

impl Tool {
    fn observe(&mut self, poll: &mut Poll, id: u64) -> io::Result<()> {
        let mut live = [const { None }; CHANNELS];
        for source in self.process.sources() {
            let index = match source.channel {
                Channel::Stdin => 0,
                Channel::Stdout => 1,
                Channel::Stderr => 2,
                Channel::Exit => 3,
            };
            live[index] = Some(source);
        }
        // Poll keeps its own reference. Retire the input writer before waiting
        // for a child that may need EOF to exit.
        for (index, (watched, source)) in self.watched.iter_mut().zip(live).enumerate() {
            let token = TOKENS.start + id * CHANNELS as u64 + index as u64;
            match (*watched, source) {
                (false, Some(source)) => {
                    poll.observe(token, source.fd, source.interest)?;
                    *watched = true;
                }
                (true, None) => {
                    poll.close(token)?;
                    *watched = false;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Tools {
    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.completed.is_empty()
    }

    pub(super) fn start(
        &mut self,
        poll: &mut Poll,
        id: u64,
        command: Command,
        dispatch: Dispatch,
        clock: &impl Clock,
    ) -> io::Result<()> {
        if id >= (TOKENS.end - TOKENS.start) / CHANNELS as u64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Entry::Vacant(slot) = self.active.entry(id) else {
            return Err(io::ErrorKind::AlreadyExists.into());
        };
        let mut child = command.process();
        // A signal can arrive while the provider prepares the command
        // or while the writer is saving the intent or ID.
        if matches!(dispatch, Dispatch::Launch(_) | Dispatch::Setup)
            && crate::interruption::signal().is_some()
        {
            self.completed.push((
                id,
                Err(Failure {
                    cause: Cause::Unstarted,
                    message: "the run was interrupted before dispatch".into(),
                }),
            ));
            return Ok(());
        }
        match Running::start(&mut child, command.input, || clock.now(), command.by) {
            Ok(process) => {
                slot.insert(Tool {
                    process,
                    watched: [false; CHANNELS],
                });
                self.step(poll, id, clock)
            }
            Err(why) => {
                self.completed.push((id, Err(why.into())));
                Ok(())
            }
        }
    }

    pub(super) fn cancel(&mut self, id: u64) {
        if let Some(tool) = self.active.get_mut(&id) {
            tool.process.cancel();
            self.ready.insert(id);
        }
    }

    pub(super) fn rearm(&mut self, poll: &mut Poll) -> io::Result<()> {
        for (&id, tool) in &mut self.active {
            tool.watched.fill(false);
            tool.observe(poll, id)?;
        }
        Ok(())
    }

    pub(super) fn timeout(&self, now: Duration, upper: Duration) -> Duration {
        if !self.completed.is_empty() || !self.ready.is_empty() {
            return Duration::ZERO;
        }
        self.active
            .values()
            .filter_map(|tool| tool.process.deadline())
            .fold(upper, |wait, at| wait.min(at.saturating_sub(now)))
    }

    pub(super) fn advance(
        &mut self,
        poll: &mut Poll,
        clock: &impl Clock,
        events: &mut Vec<u64>,
    ) -> io::Result<Vec<(u64, Output)>> {
        // One step pumps every pipe, even if several channels woke together.
        self.ready.extend(
            events
                .extract_if(.., |token| TOKENS.contains(token))
                .map(|token| (token - TOKENS.start) / CHANNELS as u64),
        );
        let now = clock.now();
        self.ready
            .extend(self.active.iter().filter_map(|(&id, tool)| {
                tool.process
                    .deadline()
                    .is_some_and(|at| now >= at)
                    .then_some(id)
            }));
        while let Some(id) = self.ready.pop_first() {
            self.step(poll, id, clock)?;
        }
        Ok(std::mem::take(&mut self.completed))
    }

    fn step(&mut self, poll: &mut Poll, id: u64, clock: &impl Clock) -> io::Result<()> {
        let Some(tool) = self.active.get_mut(&id) else {
            return Ok(());
        };
        let result = tool.process.step(|| clock.now());
        let watch = tool.observe(poll, id);
        if let Some(result) = result {
            self.active.remove(&id);
            self.completed
                .push((id, result.map(|output| output.stdout).map_err(Into::into)));
        }
        watch
    }
}
