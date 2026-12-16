//! Keep the launch intent until the provider claims an ID or we know the
//! create request was never sent. Dispatched launches must finish
//! installing their safeguards even if admission has been cancelled.

use std::time::Duration;

use provider::command::{Cause, Command, Failure, List, Operations, Output, Pending, Step};
use provider::{Checkpoint, Created, RunTag, SandboxId};
use schema::workflow::RoleId;

use super::cleanup::{Reply, Request};
use super::provision::{Live, ResultOf};
use super::{Which, ledger};
#[cfg(all(target_os = "linux", feature = "live"))]
use crate::record::claim::Claim;
use crate::record::claim::Launch;
use crate::sandbox::Start;

enum Phase {
    Queued,
    Issued,
    Claimed,
    SettingUp,
    Withdrawn,
}

enum Next<T, K> {
    Run(Command, Option<K>),
    Checkpoint(Checkpoint<'static>),
    Done(T),
}

enum Dispatch {
    Launch(Which, Launch),
    Setup,
    Run,
}

pub(super) struct Spawn {
    command: Command,
    dispatch: Dispatch,
}

impl Spawn {
    pub(super) fn interruptible(&self) -> bool {
        !matches!(self.dispatch, Dispatch::Run)
    }

    pub(super) fn by(&self) -> Duration {
        self.command.by
    }

    pub(super) fn launch(&self) -> Option<Which> {
        match self.dispatch {
            Dispatch::Launch(which, _) => Some(which),
            Dispatch::Setup | Dispatch::Run => None,
        }
    }

    // An ID can be released and reused while the launch waits for the spawner.
    pub(super) fn dispatch(self, inventory: &mut crate::sandbox::Inventory) -> Command {
        if let Dispatch::Launch(which, launch) = self.dispatch {
            inventory.dispatched(which, launch);
        }
        self.command
    }
}

pub(super) enum Action<C> {
    Run(Spawn),
    Write(ledger::Request),
    Done(ResultOf<C>),
}

enum Gate<C> {
    Open,
    Intent(Command, Which),
    Withdrawal,
    Claim,
    Held(Action<C>),
    Ready(Action<C>),
}

enum Wait {
    At(Duration, Option<Output>),
    Running,
}

enum Purpose<S = Start> {
    Launch { start: S, phase: Phase },
    Inspect,
    Console,
    Delete,
}

type Advance<'p, C> = dyn FnMut(Duration, Option<Output>) -> Step<ResultOf<C>> + 'p;

pub(super) struct Job<'p, C> {
    pub slot: u64,
    pub role: RoleId,
    pub cancelled: bool,
    purpose: Purpose,
    wait: Wait,
    gate: Gate<C>,
    step: Box<Advance<'p, C>>,
}

impl<'p, C: 'p> Job<'p, C> {
    fn new<T: 'p>(
        slot: u64,
        role: RoleId,
        purpose: Purpose,
        mut job: Pending<'p, T>,
        finish: impl FnOnce(T) -> ResultOf<C> + 'p,
    ) -> Self {
        let mut finish = Some(finish);
        Self {
            slot,
            role,
            cancelled: false,
            purpose,
            wait: Wait::At(Duration::ZERO, None),
            gate: Gate::Open,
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
        let role = start.which.role();
        let purpose = Purpose::Launch {
            start,
            phase: Phase::Queued,
        };
        Self::new(slot, role, purpose, job, move |result| {
            ResultOf::Created(result.and_then(connect))
        })
    }

    pub(super) fn inspect(
        slot: u64,
        role: RoleId,
        service: &'p dyn Operations,
        run: &RunTag,
        slots: Vec<(u64, SandboxId)>,
    ) -> Self {
        let (slots, ids): (Vec<_>, Vec<_>) = slots.into_iter().unzip();
        let job = service.list(run, List::Ended(&ids));
        Self::new(slot, role, Purpose::Inspect, job, move |result| {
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
        role: RoleId,
        service: &'p dyn Operations,
        run: &RunTag,
        sandbox: &SandboxId,
        reason: String,
    ) -> Self {
        Self::new(
            slot,
            role,
            Purpose::Console,
            service.console(run, sandbox),
            move |console| ResultOf::Console(crate::sandbox::startup_error(reason, console)),
        )
    }

    pub(super) fn delete(slot: u64, service: &'p dyn Operations, run: &RunTag, live: Live) -> Self {
        let job = service.delete(run, std::slice::from_ref(&live.sandbox));
        Self::new(
            slot,
            live.which.role(),
            Purpose::Delete,
            job,
            move |result| ResultOf::Deleted(live, result),
        )
    }

    pub(super) fn cleanup(
        slot: u64,
        role: RoleId,
        service: &'p dyn Operations,
        run: &RunTag,
        request: Request<'_>,
    ) -> Result<Self, String> {
        Ok(match request {
            Request::List => Self::new(
                slot,
                role,
                Purpose::Delete,
                service.list(run, List::Inventory),
                |ids| ResultOf::Cleanup(Reply::Listed(ids)),
            ),
            Request::Locate(name) => Self::new(
                slot,
                role,
                Purpose::Delete,
                service.locate(run, name),
                |r| ResultOf::Cleanup(Reply::Located(r)),
            ),
            Request::Confirm(claim) => {
                let token = claim.operation().ok_or("missing claim evidence")?;
                Self::new(
                    slot,
                    role,
                    Purpose::Delete,
                    service.confirm(run, &claim.id, token)?,
                    |r| ResultOf::Cleanup(Reply::Checked(r)),
                )
            }
            Request::Delete(id) => Self::new(
                slot,
                role,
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

    pub(super) fn issued(&mut self, result: Result<Launch, String>) {
        let Gate::Intent(command, which) = std::mem::replace(&mut self.gate, Gate::Open) else {
            unreachable!("intent reply without launch command")
        };
        self.gate = match result {
            Ok(launch) => Gate::Ready(Action::Run(Spawn {
                command,
                dispatch: Dispatch::Launch(which, launch),
            })),
            Err(why) => Gate::Ready(Action::Done(ResultOf::Created(Err(why)))),
        };
    }

    pub(super) fn saved(&mut self, saved: crate::sandbox::Saved) -> Result<(), String> {
        let Purpose::Launch { start, .. } = &mut self.purpose else {
            unreachable!("only launches save checkpoints")
        };
        let gate = std::mem::replace(&mut self.gate, Gate::Open);
        start.saved(saved)?;
        match gate {
            Gate::Held(action) => self.gate = Gate::Ready(action),
            Gate::Claim | Gate::Withdrawal => {}
            _ => unreachable!("checkpoint reply without request"),
        }
        Ok(())
    }

    fn unsent(&self) -> bool {
        matches!(
            self.purpose,
            Purpose::Launch {
                phase: Phase::Queued,
                ..
            }
        )
    }

    pub(super) fn due(&self) -> Option<Duration> {
        if self.cancelled && self.unsent() {
            return Some(Duration::ZERO);
        }
        match self.gate {
            Gate::Open | Gate::Claim => {}
            Gate::Intent(..) | Gate::Held(_) | Gate::Withdrawal => return None,
            Gate::Ready(_) => return Some(Duration::ZERO),
        }
        match self.wait {
            Wait::At(_, None) if self.cancelled && self.purpose.setting_up() => {
                Some(Duration::ZERO)
            }
            Wait::At(at, _) => Some(at),
            Wait::Running => None,
        }
    }

    pub(super) fn cancel(&mut self, stop: impl FnOnce()) {
        self.cancelled = true;
        if self.purpose.setting_up() && matches!(self.wait, Wait::Running) {
            stop();
        }
    }

    pub(super) fn completed(&mut self, now: Duration, output: Output) {
        assert!(matches!(self.wait, Wait::Running));
        self.wait = Wait::At(now, Some(output));
    }

    /// Whether the job's queued command may still start. Otherwise the job
    /// receives why not.
    pub(super) fn startable(&mut self, spawn: &Spawn, now: Duration) -> bool {
        let failure = if self.cancelled && spawn.interruptible() {
            Failure {
                cause: Cause::Unstarted,
                message: "the run was interrupted before dispatch".into(),
            }
        } else if now >= spawn.by() {
            Failure {
                cause: Cause::Expired,
                message: "the command expired before dispatch".into(),
            }
        } else {
            return true;
        };
        self.completed(now, Err(failure));
        false
    }

    pub(super) fn advance(
        &mut self,
        now: Duration,
        placed: &placement::Placed,
        inventory: &mut crate::sandbox::Inventory,
    ) -> Option<Action<C>> {
        if self.cancelled && self.unsent() {
            return Some(Action::Done(ResultOf::Created(Err(
                "the sandbox was stopped before creation".into(),
            ))));
        }
        let gate = std::mem::replace(&mut self.gate, Gate::Open);
        let allow_setup = !self.cancelled && self.start().is_some_and(Start::recorded);
        match gate {
            Gate::Ready(Action::Run(_)) if self.purpose.setting_up() && !allow_setup => {
                return Some(Action::Done(ResultOf::Created(Err(
                    "the sandbox was stopped during setup".into(),
                ))));
            }
            Gate::Ready(action) => return Some(action),
            Gate::Open => {}
            Gate::Claim => self.gate = Gate::Claim,
            other => {
                self.gate = other;
                return None;
            }
        }
        let next = self.purpose.advance(
            now,
            &mut self.wait,
            &mut self.step,
            |start| {
                inventory
                    .intent(start.which, placed)
                    .map(|launch| (start.which, launch))
            },
            allow_setup,
        );
        let next = next.unwrap_or_else(|why| Some(Next::Done(ResultOf::Created(Err(why)))))?;
        self.action(next, placed, inventory)
    }

    fn action(
        &mut self,
        next: Next<ResultOf<C>, (Which, Launch)>,
        placed: &placement::Placed,
        inventory: &mut crate::sandbox::Inventory,
    ) -> Option<Action<C>> {
        let action = match next {
            Next::Run(command, Some((which, launch))) => {
                self.gate = Gate::Intent(command, which);
                return Some(Action::Write(ledger::Request::Issue(self.slot, launch)));
            }
            Next::Run(command, None) => Action::Run(Spawn {
                command,
                dispatch: if self.purpose.setting_up() {
                    Dispatch::Setup
                } else {
                    Dispatch::Run
                },
            }),
            Next::Checkpoint(at) => {
                let Purpose::Launch { start, .. } = &mut self.purpose else {
                    unreachable!("only launches save checkpoints")
                };
                self.gate = match at {
                    Checkpoint::Allocated(_) => Gate::Claim,
                    Checkpoint::Withdrawn => Gate::Withdrawal,
                    Checkpoint::Pending(..) => unreachable!("commands cannot have partial sends"),
                };
                return Some(Action::Write(ledger::Request::Command(
                    self.slot,
                    start.checkpoint(placed, inventory, at),
                )));
            }
            Next::Done(result) => Action::Done(result),
        };
        // A shutdown safeguard is independent of the ID sync. Ordinary
        // setup and admission depend on its acknowledgement.
        if matches!(self.gate, Gate::Claim)
            && (self.purpose.setting_up() || matches!(action, Action::Done(_)))
        {
            self.gate = Gate::Held(action);
            return None;
        }
        Some(action)
    }
}

impl<S> Purpose<S> {
    fn setting_up(&self) -> bool {
        matches!(
            self,
            Self::Launch {
                phase: Phase::SettingUp,
                ..
            }
        )
    }

    fn awaiting_id(&self) -> bool {
        matches!(
            self,
            Self::Launch {
                phase: Phase::Issued,
                ..
            }
        )
    }

    fn advance<T, K>(
        &mut self,
        now: Duration,
        wait: &mut Wait,
        mut step: impl FnMut(Duration, Option<Output>) -> Step<T>,
        issue: impl FnOnce(&S) -> Result<K, String>,
        allow_setup: bool,
    ) -> Result<Option<Next<T, K>>, String> {
        let Wait::At(at, output) = wait else {
            return Ok(None);
        };
        if !allow_setup && self.setting_up() && output.is_none() {
            return Err("the sandbox was stopped during setup".into());
        }
        if *at > now {
            return Ok(None);
        }
        if self.awaiting_id()
            && let Some(Err(failure)) = output
            && matches!(failure.cause, Cause::Unstarted | Cause::Expired)
        {
            return Ok(Some(self.withdraw()));
        }
        let output = output.take();
        let replied = matches!(output, Some(Ok(_)));
        Ok(Some(match step(now, output) {
            Step::Sleep(at) => {
                *wait = Wait::At(at, None);
                return Ok(None);
            }
            Step::Claim(id) => {
                *self.issued() = Phase::Claimed;
                Next::Checkpoint(Checkpoint::Allocated(id))
            }
            Step::Unsent => {
                assert!(replied, "only a reply can prove the launch was not sent");
                self.withdraw()
            }
            Step::Setup(command) => {
                let Self::Launch { phase, .. } = self else {
                    unreachable!("only a launch needs setup")
                };
                assert!(matches!(phase, Phase::Claimed | Phase::SettingUp));
                if !allow_setup {
                    return Err("the sandbox was stopped during setup".into());
                }
                *phase = Phase::SettingUp;
                *wait = Wait::Running;
                Next::Run(command, None)
            }
            Step::Run(command) => {
                let launch = match self {
                    Self::Launch { start, phase } => match phase {
                        Phase::Queued => {
                            let issued = issue(start)?;
                            *phase = Phase::Issued;
                            Some(issued)
                        }
                        Phase::Claimed => None,
                        Phase::SettingUp => unreachable!("setup can only issue setup commands"),
                        Phase::Issued | Phase::Withdrawn => {
                            unreachable!("a launch must claim its ID before another command")
                        }
                    },
                    Self::Inspect | Self::Console | Self::Delete => None,
                };
                *wait = Wait::Running;
                Next::Run(command, launch)
            }
            Step::Done(result) => Next::Done(result),
        }))
    }

    fn issued(&mut self) -> &mut Phase {
        let Self::Launch { phase, .. } = self else {
            unreachable!("only a launch has an intent")
        };
        assert!(
            matches!(phase, Phase::Issued),
            "only an issued launch can be resolved"
        );
        phase
    }

    fn withdraw<T, K>(&mut self) -> Next<T, K> {
        *self.issued() = Phase::Withdrawn;
        Next::Checkpoint(Checkpoint::Withdrawn)
    }
}

#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) fn fill(
    run: &RunTag,
    launch: Launch,
    fill: &dyn provider::Fill,
    journal: &mut crate::record::claim::Journal<impl crate::record::claim::Storage>,
    inventory: &mut crate::sandbox::Inventory,
) -> Result<provider::AssetRef, crate::Stopped> {
    use stdx::time::{Clock as _, Machine};

    use crate::{failed_also, interruption};

    let interrupted = || interruption::signal().is_some();
    let mut job = fill.start(run, &launch.name, Machine.now());
    let mut purpose = Purpose::Launch {
        start: &launch,
        phase: Phase::Queued,
    };
    let mut wait = Wait::At(Duration::ZERO, None);
    let mut claim = None;
    let mut recorded = Ok(());
    let result = loop {
        let next = purpose.advance(
            Machine.now(),
            &mut wait,
            |now, output| job.step(now, output),
            |intent| {
                interruption::check().map_err(|why| why.to_string())?;
                journal.issue(intent)
            },
            recorded.is_ok() && !interrupted(),
        );
        match next {
            Err(why) => break Err(why),
            Ok(Some(Next::Done(result))) => break result,
            Ok(Some(Next::Checkpoint(at))) => {
                let next = Claim::next(&launch.provider, &launch.slot, at);
                recorded = journal.checkpoint(&launch.slot, next, &mut claim);
            }
            Ok(Some(Next::Run(command, _))) => {
                let output = run_fill_command(&command, &purpose);
                wait = Wait::At(Machine.now(), Some(output));
            }
            Ok(None) => {
                let Wait::At(at, _) = wait else {
                    unreachable!("a synchronous command already has its output")
                };
                std::thread::sleep(at.saturating_sub(Machine.now()).min(crate::LOOK));
            }
        }
    };
    let result = interruption::check().and_then(|()| result.map_err(crate::Stopped::Failed));
    let persist = claim.is_none() || recorded.is_err();
    let mut result = failed_also(result, recorded);
    let id = if let Some(claim) = claim {
        claim.id
    } else {
        result = result.and_then(|_| Err("the fill did not claim its sandbox".to_owned().into()));
        if !purpose.awaiting_id() {
            return result;
        }
        match provider::command::finish(fill.operations().locate(run, &launch.name)) {
            Ok(id) => id,
            Err(why) => return failed_also(result, Err(why)),
        }
    };
    let release = release_fill(run, &launch, fill.operations(), &id, persist, journal);
    if release.is_ok() {
        inventory.track(launch.provider, &id);
    }
    failed_also(result, release)
}

#[cfg(all(target_os = "linux", feature = "live"))]
fn release_fill(
    run: &RunTag,
    launch: &Launch,
    operations: &dyn Operations,
    id: &SandboxId,
    persist: bool,
    journal: &mut crate::record::claim::Journal<impl crate::record::claim::Storage>,
) -> Result<(), String> {
    use provider::command::finish;
    use stdx::Context as _;

    let crate::record::claim::Launch { slot, provider, .. } = launch;
    if persist {
        journal
            .known(slot, provider, id, None)
            .context(format_args!("recording fill sandbox {}", id.as_str()))?;
    }
    let deleted = finish(operations.delete(run, std::slice::from_ref(id)));
    let receipt = journal.known(slot, provider, id, Some(deleted.is_ok()));
    crate::failed_also(
        deleted.context(format_args!(
            "deleting asset fill sandbox `{}` on provider `{provider}` failed",
            id.as_str()
        )),
        receipt,
    )
}

#[cfg(all(target_os = "linux", feature = "live"))]
fn run_fill_command(command: &Command, purpose: &Purpose<&Launch>) -> Output {
    use stdx::time::{Clock as _, Machine};
    let interrupted = || crate::interruption::signal().is_some();
    if purpose.awaiting_id() && interrupted() {
        return Err(provider::command::Failure {
            cause: Cause::Unstarted,
            message: "the asset fill was stopped before creation".into(),
        });
    }
    // As with a role, drain dispatched launches and shutdown safeguards to completion.
    provider::command::execute_interruptible(command, Machine.now(), &|| {
        purpose.setting_up() && interrupted()
    })
    .unwrap_or_else(|| {
        Err(provider::command::Failure {
            cause: Cause::Unwatched,
            message: "the asset fill was stopped during setup".into(),
        })
    })
}
