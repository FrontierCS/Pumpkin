//! Jobs consume time from the start of their body. A failed sandbox start is
//! refunded. A caller can read a result before teardown, but cannot reuse the
//! function until the previous job and its leases have ended.

use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::time::Duration;

use schema::workflow::{JobOf, TargetId, Workflow};

use super::{CallResult, JobId};

/// Why a job gave no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Its body ran past its timeout. A timed-out call returns no result.
    Timeout,
    /// It failed before giving a result, for the runtime's reason.
    Error(String),
}

/// The run's jobs, each numbered by its index, in the order they were added.
#[derive(Debug, Default)]
pub struct Jobs(Vec<Job>);

#[derive(Debug)]
pub struct Job {
    pub call: JobOf,
    pub timeout: Duration,
    pub state: State,
}

#[derive(Debug)]
pub enum State {
    /// Accepted; it has not started.
    Queued,
    /// Its body started at `started`.
    Running { started: Duration },
    /// It reached its timeout, or the core stopped it, and its end is yet to be reported. `used` is
    /// how long it ran, none if it didn't start.
    Ending { used: Duration, end: End },
    /// Its end is reported. It is `charged` against its function's calls unless it failed before
    /// it started. `model_requests_over_budget` is as its report said. It is `torn_down` once its
    /// sandbox is gone too.
    Ended {
        used: Duration,
        outcome: Result<CallResult, Failure>,
        charged: bool,
        model_requests_over_budget: Option<NonZeroU64>,
        torn_down: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum End {
    /// At its timeout.
    TimedOut,
    /// When the core stopped the job.
    Stopped,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    /// The calls charged: those accepted, less those that failed before their body started.
    pub calls: u64,
    /// The time the bodies that have ended ran.
    pub used: Duration,
    /// Whether one of the function's calls isn't torn down.
    pub busy: bool,
}

impl State {
    pub fn started(&mut self, at: Duration) {
        if let Self::Queued = self {
            *self = Self::Running { started: at };
        }
    }

    /// A job whose start wasn't reported ran for no time the core saw, but ends all the same, so
    /// that a timeout still leaves no result.
    pub fn ended(&mut self, at: Duration, end: End) {
        let used = match *self {
            Self::Queued => Duration::ZERO,
            Self::Running { started } => at.saturating_sub(started),
            Self::Ending { .. } | Self::Ended { .. } => return,
        };
        *self = Self::Ending { used, end };
    }

    /// A report that skips a step, such as a failure before the body started, ends the job all
    /// the same, its body's time running until the report if it had started.
    pub fn report(
        &mut self,
        at: Duration,
        outcome: Result<CallResult, Failure>,
        model_requests_over_budget: Option<NonZeroU64>,
    ) {
        let charged = !matches!((&*self, &outcome), (Self::Queued, Err(_)));
        let (used, outcome) = match *self {
            Self::Queued => (Duration::ZERO, outcome),
            Self::Running { started } => (at.saturating_sub(started), outcome),
            // A stopped job ends as its report says, as after an exit: the core stops jobs only
            // as the caller's work ends, after which no status asks what came of them.
            Self::Ending { used, end } => match end {
                End::TimedOut => (used, Err(Failure::Timeout)),
                End::Stopped => (used, outcome),
            },
            Self::Ended { .. } => return,
        };
        *self = Self::Ended {
            used,
            outcome,
            charged,
            model_requests_over_budget,
            torn_down: false,
        };
    }

    pub fn torn_down(&mut self) {
        let Self::Ended { torn_down, .. } = self else {
            unreachable!(
                "a call's teardown came before its end, though `Event::CallTornDown` comes only \
                 after the call's end, which the runtime reports first"
            )
        };
        *torn_down = true;
    }
}

impl Jobs {
    pub fn add(&mut self, call: JobOf, timeout: Duration) -> JobId {
        let job = JobId(self.0.len() as u64);
        self.0.push(Job {
            call,
            timeout,
            state: State::Queued,
        });
        job
    }

    pub fn of(&self, call: JobOf) -> impl Iterator<Item = JobId> {
        let jobs = self.0.iter().enumerate();
        jobs.filter(move |(_, job)| job.call == call)
            .map(|(index, _)| JobId(index as u64))
    }

    pub fn active_on(&self, workflow: &Workflow, target: TargetId) -> Option<JobId> {
        let index = self.0.iter().position(|job| {
            matches!(job.call, JobOf::Function(id) if workflow.job_function(id).target == target)
                && !matches!(job.state, State::Ended { .. })
        })?;
        Some(JobId(index as u64))
    }

    pub fn get(&self, job: JobId) -> Option<&Job> {
        self.0.get(usize::try_from(job.0).ok()?)
    }

    pub fn state_mut(&mut self, job: JobId) -> Option<&mut State> {
        Some(&mut self.0.get_mut(usize::try_from(job.0).ok()?)?.state)
    }

    /// Stops each job that `owns` selects and that is queued or running at `now`, and returns
    /// them. A job whose body has already ended is left to finish collecting.
    pub fn stop_unfinished(&mut self, now: Duration, owns: impl Fn(JobOf) -> bool) -> Vec<JobId> {
        let mut stopped = Vec::new();
        for (index, job) in self
            .0
            .iter_mut()
            .enumerate()
            .filter(|(_, job)| owns(job.call))
        {
            match job.state {
                State::Queued | State::Running { .. } => {
                    job.state.ended(now, End::Stopped);
                    stopped.push(JobId(index as u64));
                }
                State::Ending { .. } | State::Ended { .. } => {}
            }
        }
        stopped
    }

    pub fn all_torn_down(&self) -> bool {
        self.0.iter().all(|job| {
            matches!(
                job.state,
                State::Ended {
                    torn_down: true,
                    ..
                }
            )
        })
    }

    pub fn usage(&self, call: JobOf) -> Usage {
        let mut usage = Usage::default();
        for job in (self.0.iter()).filter(|job| job.call == call) {
            let charged = !matches!(job.state, State::Ended { charged: false, .. });
            usage.calls += u64::from(charged);
            match job.state {
                State::Queued | State::Running { .. } => usage.busy = true,
                State::Ending { used, .. } => {
                    usage.busy = true;
                    usage.used += used;
                }
                State::Ended {
                    used, torn_down, ..
                } => {
                    usage.busy |= !torn_down;
                    usage.used += used;
                }
            }
        }
        usage
    }
}
