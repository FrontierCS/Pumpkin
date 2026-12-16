//! Keep command pipes and exit notifications on the owner's socket poller.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;
use std::thread::Scope;
use std::time::Duration;

use carrier::socket::Poll;
use provider::command::{Cause, Command, Failure, Output};
use stdx::process::{Channel, Running, Started};
use stdx::time::Clock;
use tls::streams::Watch as _;

use super::worker::{Wake, Worker};

pub(super) const TOKENS: Range<u64> =
    (Poll::EXTERNAL.start + (1 << 60))..(Poll::EXTERNAL.start + (1 << 61));
const CHANNELS: usize = 4;

struct Request {
    command: Command,
    interruptible: bool,
}

struct Starting {
    id: u64,
    cancelled: bool,
}

pub(super) struct Tools {
    spawner: Worker<Request, Result<Started, Failure>>,
    starting: Option<Starting>,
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
    pub(super) fn new<'scope>(
        scope: &'scope Scope<'scope, '_>,
        wake: &Wake,
        clock: &'scope (impl Clock + Sync),
    ) -> Result<Self, String> {
        // Keep the queue on the owner so cancellation can still prevent dispatch.
        let spawner = Worker::start(scope, "command spawner", wake, 1, |request: Request| {
            let command = request.command;
            let mut child = command.process();
            // A signal can arrive during command preparation, after the owner checked.
            if request.interruptible && crate::interruption::signal().is_some() {
                return Err(Failure {
                    cause: Cause::Unstarted,
                    message: "the run was interrupted before dispatch".into(),
                });
            }
            Started::spawn(&mut child, command.input, || clock.now(), command.by)
                .map_err(Into::into)
        })?;
        Ok(Self {
            spawner,
            starting: None,
            active: BTreeMap::new(),
            ready: BTreeSet::new(),
            completed: Vec::new(),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.spawner.idle() && self.active.is_empty() && self.completed.is_empty()
    }

    pub(super) fn available(&self) -> bool {
        self.spawner.idle()
    }

    pub(super) fn start(&mut self, id: u64, command: Command, interruptible: bool) {
        let submitted = if id >= (TOKENS.end - TOKENS.start) / CHANNELS as u64 {
            Err("too many provider commands".into())
        } else {
            self.spawner.submit(Request {
                command,
                interruptible,
            })
        };
        match submitted {
            Ok(()) => {
                self.starting = Some(Starting {
                    id,
                    cancelled: false,
                });
            }
            Err(message) => self.completed.push((
                id,
                Err(Failure {
                    message,
                    cause: Cause::Unstarted,
                }),
            )),
        }
    }

    fn receive(&mut self) {
        let result = match self.spawner.receive() {
            Ok(Some(result)) => result,
            Ok(None) => return,
            // Once accepted, a missing reply cannot prove the command never ran.
            Err(message) => Err(Failure {
                message,
                cause: Cause::Unwatched,
            }),
        };
        let Some(Starting { id, cancelled }) = self.starting.take() else {
            unreachable!("only a pending spawn can complete")
        };
        match result {
            Ok(child) => {
                let mut process = child.watch();
                if cancelled {
                    process.cancel();
                }
                let tool = Tool {
                    process,
                    watched: [false; CHANNELS],
                };
                assert!(self.active.insert(id, tool).is_none());
                self.ready.insert(id);
            }
            Err(why) => self.completed.push((id, Err(why))),
        }
    }

    pub(super) fn cancel(&mut self, id: u64) {
        if let Some(starting) = &mut self.starting
            && starting.id == id
        {
            starting.cancelled = true;
        }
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
        self.receive();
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
