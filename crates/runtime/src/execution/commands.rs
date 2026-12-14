//! A provider owns the protocol. The execution host runs the requested
//! external commands and returns each result on a later turn.

use std::time::Duration;

use provider::Checkpoint;
use provider::command::{Cause, Command, Output, Pending, Step};

use super::Which;

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Launch(Which),
    Other,
}

enum Phase {
    Queued(Which),
    Issued,
    Claimed,
    Withdrawn,
    Other,
}

pub(super) struct Dispatch {
    launch: Option<Which>,
    command: Command,
}

impl Dispatch {
    pub(super) fn run<T>(
        self,
        issue: impl FnOnce(Which) -> Result<(), String>,
        send: impl FnOnce(Command, Option<Which>) -> T,
    ) -> Result<T, String> {
        if let Some(which) = self.launch {
            issue(which)?;
        }
        Ok(send(self.command, self.launch))
    }
}

pub(super) enum Next<T> {
    Run(Dispatch),
    Checkpoint(Checkpoint<'static>),
    Sleep(Duration),
    Done(T),
}

enum Wait {
    At(Duration, Option<Output>),
    Running,
}

pub(super) struct Active<'a, T> {
    job: Pending<'a, T>,
    wait: Wait,
    phase: Phase,
}

impl<'a, T> Active<'a, T> {
    pub(super) fn new(job: Pending<'a, T>, purpose: Purpose) -> Self {
        Self {
            job,
            wait: Wait::At(Duration::ZERO, None),
            phase: match purpose {
                Purpose::Launch(which) => Phase::Queued(which),
                Purpose::Other => Phase::Other,
            },
        }
    }

    pub(super) fn unsent(&self) -> bool {
        matches!(self.phase, Phase::Queued(_))
    }

    pub(super) fn completed(&mut self, at: Duration, output: Output) {
        assert!(matches!(self.wait, Wait::Running));
        self.wait = Wait::At(at, Some(output));
    }

    pub(super) fn advance(&mut self, now: Duration) -> Option<Next<T>> {
        if let Wait::At(at, output) = &self.wait {
            if *at > now {
                return Some(Next::Sleep(*at));
            }
            if matches!(self.phase, Phase::Issued)
                && let Some(Err(failure)) = output
                && matches!(failure.cause, Cause::Unstarted | Cause::Expired)
            {
                self.phase = Phase::Withdrawn;
                return Some(Next::Checkpoint(Checkpoint::Withdrawn));
            }
        }
        let output = match std::mem::replace(&mut self.wait, Wait::Running) {
            Wait::Running => return None,
            Wait::At(_, output) => output,
        };
        Some(match self.job.step(now, output) {
            Step::Sleep(at) => {
                self.wait = Wait::At(at, None);
                Next::Sleep(at)
            }
            Step::Claim(allocation) => {
                assert!(
                    matches!(self.phase, Phase::Issued),
                    "only an issued launch can claim an ID"
                );
                self.phase = Phase::Claimed;
                self.wait = Wait::At(now, None);
                Next::Checkpoint(Checkpoint::Allocated(allocation))
            }
            Step::Run(command) => {
                let launch = match self.phase {
                    Phase::Queued(which) => {
                        self.phase = Phase::Issued;
                        Some(which)
                    }
                    Phase::Other | Phase::Claimed => None,
                    Phase::Issued | Phase::Withdrawn => {
                        unreachable!("a launch must claim its ID before another command")
                    }
                };
                Next::Run(Dispatch { launch, command })
            }
            Step::Done(result) => Next::Done(result),
        })
    }
}

#[cfg(all(target_os = "linux", feature = "live"))]
pub(super) use queue::Queue;

#[cfg(all(target_os = "linux", feature = "live"))]
mod queue {
    use std::collections::BTreeMap;

    use provider::command::Job;

    use super::{Active, Duration, Next, Output, Pending, Purpose, Step, Wait};

    pub(in crate::execution) struct Queue<'a, T> {
        next: u64,
        active: BTreeMap<u64, Active<'a, T>>,
    }

    impl<T> Default for Queue<'_, T> {
        fn default() -> Self {
            Self {
                next: 0,
                active: BTreeMap::new(),
            }
        }
    }

    impl<'a, T> Queue<'a, T> {
        pub(in crate::execution) fn submit<R: 'a>(
            &mut self,
            job: Pending<'a, R>,
            purpose: Purpose,
            finish: impl FnOnce(R) -> T + 'a,
        ) -> u64 {
            let number = self.next;
            self.next += 1;
            let job = Box::new(Mapped {
                job,
                finish: Some(finish),
            });
            self.active.insert(number, Active::new(job, purpose));
            number
        }

        pub(in crate::execution) fn timeout(&self, now: Duration, upper: Duration) -> Duration {
            self.active
                .values()
                .fold(upper, |wait, job| match job.wait {
                    Wait::At(when, _) => wait.min(when.saturating_sub(now)),
                    Wait::Running => wait,
                })
        }

        pub(in crate::execution) fn is_empty(&self) -> bool {
            self.active.is_empty()
        }

        pub(in crate::execution) fn cancel_unsent(&mut self, number: u64) -> bool {
            if self.active.get(&number).is_some_and(Active::unsent) {
                self.active.remove(&number);
                true
            } else {
                false
            }
        }

        pub(in crate::execution) fn cancel(&mut self, number: u64) -> bool {
            self.active
                .remove(&number)
                .is_some_and(|job| matches!(job.wait, Wait::Running))
        }

        pub(in crate::execution) fn advance(
            &mut self,
            now: Duration,
            completed: Vec<(u64, Output)>,
        ) -> Vec<(u64, Next<T>)> {
            for (id, result) in completed {
                // A cancelled inspection may already have been retired.
                if let Some(job) = self.active.get_mut(&id) {
                    job.completed(now, result);
                }
            }
            let mut ready = Vec::new();
            self.active.retain(|&id, active| {
                let Some(step) = active.advance(now) else {
                    return true;
                };
                let done = matches!(step, Next::Done(_));
                if !matches!(step, Next::Sleep(_)) {
                    ready.push((id, step));
                }
                !done
            });
            ready
        }
    }

    struct Mapped<'a, R, F> {
        job: Pending<'a, R>,
        finish: Option<F>,
    }

    impl<R, T, F: FnOnce(R) -> T> Job<T> for Mapped<'_, R, F> {
        fn step(&mut self, now: Duration, output: Option<Output>) -> Step<T> {
            match self.job.step(now, output) {
                Step::Run(command) => Step::Run(command),
                Step::Sleep(at) => Step::Sleep(at),
                Step::Claim(id) => Step::Claim(id),
                Step::Done(value) => {
                    let Some(finish) = self.finish.take() else {
                        unreachable!("a job finishes once")
                    };
                    Step::Done(finish(value))
                }
            }
        }
    }
}
