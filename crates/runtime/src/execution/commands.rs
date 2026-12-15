//! Keep the launch intent until the provider claims an ID or we know the
//! create request was never sent. Dispatched launches must finish
//! installing their safeguards even if admission has been cancelled.

use std::time::Duration;

use provider::command::{Cause, Command, List, Operations, Output, Pending, Step};
use provider::{Checkpoint, Created, RunTag, SandboxId};

use super::Which;
use super::cleanup::{Reply, Request};
use super::provision::{Live, ResultOf, Start};
use crate::record::claim::Claim;

enum Phase {
    Queued,
    Issued,
    Claimed,
    SettingUp,
    Withdrawn,
}

pub(super) enum Next<C> {
    Run(Command, Option<Which>),
    Checkpoint(Checkpoint<'static>),
    Done(ResultOf<C>),
}

enum Wait {
    At(Duration, Option<Output>),
    Running,
}

enum Purpose {
    Launch { start: Start, phase: Phase },
    Inspect,
    Console,
    Delete,
}

type Advance<'p, C> = dyn FnMut(Duration, Option<Output>) -> Step<ResultOf<C>> + 'p;

pub(super) struct Job<'p, C> {
    pub slot: u64,
    pub cancelled: bool,
    purpose: Purpose,
    wait: Wait,
    step: Box<Advance<'p, C>>,
}

impl<'p, C: 'p> Job<'p, C> {
    fn new<T: 'p>(
        slot: u64,
        purpose: Purpose,
        mut job: Pending<'p, T>,
        finish: impl FnOnce(T) -> ResultOf<C> + 'p,
    ) -> Self {
        let mut finish = Some(finish);
        Self {
            slot,
            cancelled: false,
            purpose,
            wait: Wait::At(Duration::ZERO, None),
            step: Box::new(move |now, output| match job.step(now, output) {
                Step::Run(command) => Step::Run(command),
                Step::Setup(command) => Step::Setup(command),
                Step::Sleep(at) => Step::Sleep(at),
                Step::Claim(id) => Step::Claim(id),
                Step::Unsent => Step::Unsent,
                Step::Done(value) => {
                    let Some(finish) = finish.take() else {
                        unreachable!("a job finishes once")
                    };
                    Step::Done(finish(value))
                }
            }),
        }
    }

    pub(super) fn launch<T: 'p>(
        slot: u64,
        start: Start,
        job: Pending<'p, Result<T, String>>,
        connect: impl FnOnce(T) -> Result<(Created, C), String> + 'p,
    ) -> Self {
        let purpose = Purpose::Launch {
            start,
            phase: Phase::Queued,
        };
        Self::new(slot, purpose, job, move |result| {
            ResultOf::Created(result.and_then(connect))
        })
    }

    pub(super) fn inspect(
        slot: u64,
        service: &'p dyn Operations,
        run: &RunTag,
        slots: Vec<(u64, SandboxId)>,
    ) -> Self {
        let (slots, ids): (Vec<_>, Vec<_>) = slots.into_iter().unzip();
        let job = service.list(run, List::Ended(&ids));
        Self::new(slot, Purpose::Inspect, job, move |result| {
            ResultOf::Inspected(
                slots
                    .into_iter()
                    .zip(ids)
                    .map(|(slot, id)| {
                        let ended = result
                            .as_ref()
                            .map(|ended| ended.contains(&id))
                            .map_err(Clone::clone);
                        (slot, ended)
                    })
                    .collect(),
            )
        })
    }

    pub(super) fn console(
        slot: u64,
        service: &'p dyn Operations,
        run: &RunTag,
        sandbox: &SandboxId,
        reason: String,
    ) -> Self {
        Self::new(
            slot,
            Purpose::Console,
            service.console(run, sandbox),
            move |console| ResultOf::Console(crate::sandbox::startup_error(reason, console)),
        )
    }

    pub(super) fn delete(slot: u64, service: &'p dyn Operations, run: &RunTag, live: Live) -> Self {
        let job = service.delete(run, std::slice::from_ref(&live.sandbox));
        Self::new(slot, Purpose::Delete, job, move |result| {
            ResultOf::Deleted(live, result)
        })
    }

    pub(super) fn cleanup(
        slot: u64,
        service: &'p dyn Operations,
        run: &RunTag,
        request: Request<'_>,
    ) -> Result<Self, String> {
        Ok(match request {
            Request::List => Self::new(
                slot,
                Purpose::Delete,
                service.list(run, List::Inventory),
                |ids| ResultOf::Cleanup(Reply::Listed(ids)),
            ),
            Request::Locate(name) => {
                Self::new(slot, Purpose::Delete, service.locate(run, name), |r| {
                    ResultOf::Cleanup(Reply::Located(r))
                })
            }
            Request::Confirm(claim) => {
                let token = claim.operation().ok_or("missing claim evidence")?;
                Self::new(
                    slot,
                    Purpose::Delete,
                    service.confirm(run, &claim.id, token)?,
                    |r| ResultOf::Cleanup(Reply::Checked(r)),
                )
            }
            Request::Delete(id) => Self::new(
                slot,
                Purpose::Delete,
                service.delete(run, std::slice::from_ref(id)),
                |r| ResultOf::Cleanup(Reply::Deleted(r.map_err(|error| error.to_string()))),
            ),
        })
    }

    pub(super) fn start(&self) -> Option<&Start> {
        match &self.purpose {
            Purpose::Launch { start, .. } => Some(start),
            _ => None,
        }
    }

    pub(super) fn into_start(self) -> Option<Start> {
        match self.purpose {
            Purpose::Launch { start, .. } => Some(start),
            _ => None,
        }
    }

    pub(super) fn inspecting(&self) -> bool {
        matches!(self.purpose, Purpose::Inspect)
    }

    // No caller remains for startup diagnostics. Dispatched launches can
    // still owe a claim or a shutdown timer before the sweep can begin.
    pub(super) fn drain(&mut self, stop: impl FnOnce()) -> bool {
        match self.purpose {
            Purpose::Launch {
                phase: Phase::Queued,
                ..
            } => false,
            Purpose::Launch { .. } => {
                self.cancel(stop);
                true
            }
            Purpose::Inspect | Purpose::Console => {
                if matches!(self.wait, Wait::Running) {
                    stop();
                }
                false
            }
            Purpose::Delete => true,
        }
    }

    pub(super) fn checkpoint(
        &mut self,
        at: Checkpoint<'_>,
        write: impl FnOnce(Which, &mut Option<Claim>, Checkpoint<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Purpose::Launch { start, .. } = &mut self.purpose else {
            return Err("missing provider start".into());
        };
        start.checkpoint(at, write)
    }

    pub(super) fn unsent(&self) -> bool {
        matches!(
            self.purpose,
            Purpose::Launch {
                phase: Phase::Queued,
                ..
            }
        )
    }

    fn setting_up(&self) -> bool {
        matches!(
            self.purpose,
            Purpose::Launch {
                phase: Phase::SettingUp,
                ..
            }
        )
    }

    pub(super) fn due(&self) -> Option<Duration> {
        match self.wait {
            Wait::At(_, None) if self.cancelled && self.setting_up() => Some(Duration::ZERO),
            Wait::At(at, _) => Some(at),
            Wait::Running => None,
        }
    }

    pub(super) fn cancel(&mut self, stop: impl FnOnce()) {
        self.cancelled = true;
        if self.setting_up() && matches!(self.wait, Wait::Running) {
            stop();
        }
    }

    pub(super) fn completed(&mut self, now: Duration, output: Output) {
        assert!(matches!(self.wait, Wait::Running));
        self.wait = Wait::At(now, Some(output));
    }

    fn setup(&mut self, command: Command) -> Next<C> {
        let Purpose::Launch { start, phase } = &mut self.purpose else {
            unreachable!("only a launch needs setup")
        };
        assert!(matches!(phase, Phase::Claimed | Phase::SettingUp));
        if self.cancelled || !start.recorded() {
            return Self::stopped();
        }
        *phase = Phase::SettingUp;
        self.wait = Wait::Running;
        Next::Run(command, None)
    }

    fn stopped() -> Next<C> {
        Next::Done(ResultOf::Created(Err(
            "the sandbox was stopped during setup".into(),
        )))
    }

    pub(super) fn advance(
        &mut self,
        now: Duration,
        issue: impl FnOnce(Which) -> Result<(), String>,
    ) -> Option<Next<C>> {
        if self.cancelled && self.setting_up() && matches!(self.wait, Wait::At(_, None)) {
            return Some(Self::stopped());
        }
        let Wait::At(at, output) = &mut self.wait else {
            return None;
        };
        if *at > now {
            return None;
        }
        if let Purpose::Launch {
            phase: Phase::Issued,
            ..
        } = self.purpose
            && let Some(Err(failure)) = output
            && matches!(failure.cause, Cause::Unstarted | Cause::Expired)
        {
            return Some(self.withdraw());
        }
        let output = output.take();
        let replied = matches!(output, Some(Ok(_)));
        Some(match (self.step)(now, output) {
            Step::Sleep(at) => {
                self.wait = Wait::At(at, None);
                return None;
            }
            Step::Claim(id) => {
                *self.issued() = Phase::Claimed;
                Next::Checkpoint(Checkpoint::Allocated(id))
            }
            Step::Unsent => {
                assert!(replied, "only a reply can prove the launch was not sent");
                self.withdraw()
            }
            Step::Setup(command) => self.setup(command),
            Step::Run(command) => {
                let launch = match &mut self.purpose {
                    Purpose::Launch { start, phase } => match phase {
                        Phase::Queued => {
                            if let Err(why) = issue(start.which) {
                                return Some(Next::Done(ResultOf::Created(Err(why))));
                            }
                            *phase = Phase::Issued;
                            Some(start.which)
                        }
                        Phase::Claimed => None,
                        Phase::SettingUp => unreachable!("setup can only issue setup commands"),
                        Phase::Issued | Phase::Withdrawn => {
                            unreachable!("a launch must claim its ID before another command")
                        }
                    },
                    _ => None,
                };
                self.wait = Wait::Running;
                Next::Run(command, launch)
            }
            Step::Done(result) => Next::Done(result),
        })
    }

    fn issued(&mut self) -> &mut Phase {
        let Purpose::Launch { phase, .. } = &mut self.purpose else {
            unreachable!("only a launch has an intent")
        };
        assert!(
            matches!(phase, Phase::Issued),
            "only an issued launch can be resolved"
        );
        phase
    }

    fn withdraw(&mut self) -> Next<C> {
        *self.issued() = Phase::Withdrawn;
        Next::Checkpoint(Checkpoint::Withdrawn)
    }
}
