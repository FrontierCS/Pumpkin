use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::time::Duration;

use decision::{Core, Outcome};
use placement::{ByProvider, Placed};
use provider::simulation::Providers;
use provider::{Reservation, RunTag};
use schema::workflow::RoleId;
use stdx::time::Virtual;

use super::service::Reaping;
use super::{
    Memory, Owner, ReapCrash, Record, Report, Schedule, SimulationCall, SimulationFault,
    SimulationScript, Stopped, World,
};
use crate::execution::owner::Phase;
use crate::execution::routing;
use crate::task::Bodies;

mod timeline;

pub use timeline::{
    SimulationEvent, SimulationHost, SimulationSubmission, SimulationTurn, simulate_hosts,
};

#[derive(Clone, Copy)]
pub enum SimulationRecovery {
    Leave,
    ReapAfter(Duration),
}

pub struct SimulationRun<'w> {
    pub run: RunTag,
    /// Start on the scheduler's timeline.
    pub start: Duration,
    /// What an operator does if this driver disappears.
    pub recovery: SimulationRecovery,
    pub placed: &'w Placed,
    pub bodies: &'w Bodies<'w>,
    pub schedule: Schedule,
    pub outputs: Vec<Vec<SimulationCall>>,
    pub script: SimulationScript<'w>,
}

/// Simulate one workflow on a fresh installation.
///
/// Supply one sequence per agent in declaration order. It may be empty.
///
/// Targets can exchange files and run `cat` on staged input without starting
/// a process. The report retains the trace and stored bytes on a stopped run.
pub fn simulate(
    placed: &Placed,
    bodies: &Bodies<'_>,
    providers: &Providers<'_>,
    schedule: Schedule,
    outputs: Vec<Vec<SimulationCall>>,
    script: SimulationScript<'_>,
) -> Result<Report, Stopped> {
    let run = SimulationRun {
        run: RunTag::try_from("simulation".to_owned())?,
        start: Duration::ZERO,
        recovery: SimulationRecovery::ReapAfter(Duration::ZERO),
        placed,
        bodies,
        schedule,
        outputs,
        script,
    };
    drive(providers, vec![run])?.remove(0)
}

/// Run independent workflows on one fresh installation. Each trace starts at its own zero.
///
/// Submit all runs together. Reusing a provider could give a new driver
/// authority over sandboxes still owned by an older run.
///
/// Invalid inputs fail before admission. Reservation failures affect only the
/// run that requested the resources. Results are returned in input order.
pub fn simulate_runs(
    providers: &Providers<'_>,
    runs: Vec<SimulationRun<'_>>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    drive(providers, runs)
}

/// Poll for submissions on a fresh installation starting at time zero.
///
/// Return the earliest time for the next poll, strictly after the current
/// host time, or `None` to close submissions. A driver turn can delay a poll.
/// The callback receives the actual host time when the scheduler calls it.
///
/// Submit at most `capacity` distinct runs in result order. Start each at or
/// after submission. An invalid batch stops polling. Previously accepted
/// batches finish before the scheduler returns the error.
pub fn simulate_schedule<'w>(
    providers: &Providers<'_>,
    capacity: usize,
    poll: impl FnMut(Duration, &mut Vec<SimulationRun<'w>>) -> Option<Duration>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    timeline::single(providers, capacity, poll)
}

struct Slot {
    storage: Memory,
    routes: Routes,
}

#[derive(Default)]
struct Routes {
    tables: BTreeMap<RoleId, routing::Table>,
    budgets: Option<crate::Budgets>,
}

impl Routes {
    fn configure(
        &mut self,
        world: &mut World<'_>,
        script: SimulationScript<'_>,
    ) -> Result<(), Stopped> {
        let workflow = world.placed.workflow();
        if let Some(model) = world.script(script)? {
            let served = crate::model::routes(workflow, model.servings)?;
            self.tables = routing::tables(workflow, &served);
            self.budgets = Some(model.budgets);
        } else if workflow
            .roles()
            .any(|(role, _)| workflow.model(role).is_some())
        {
            return Err("supply the simulated model routes".to_owned().into());
        }
        Ok(())
    }
}

struct Task<'w> {
    world: World<'w>,
    routes: &'w Routes,
    reap: Option<ReapCrash>,
    recovery: SimulationRecovery,
}

enum Stage<'w> {
    Start(&'w Bodies<'w>),
    Running(Box<Driver<'w>>, Phase),
    Settling(Box<Driver<'w>>, Result<(), Stopped>),
    Leave(Box<Done<'w>>),
    Reap(Box<Recovery<'w>>),
}

struct Recovery<'w> {
    record: Record<'w>,
    completed: Result<(), Stopped>,
    outcome: Option<Outcome>,
    state: Reaping,
}

struct Driver<'w> {
    owner: Owner<'w>,
    record: Record<'w>,
    reserved: ByProvider<Reservation>,
}

fn drive(
    providers: &Providers<'_>,
    runs: Vec<SimulationRun<'_>>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    let count = runs.len();
    let mut initial = runs;
    timeline::single(providers, count, |_, submissions| {
        submissions.append(&mut initial);
        None
    })
}

pub(super) struct Installation<'w> {
    providers: &'w Providers<'w>,
    pub clock: Virtual,
    epoch: Duration,
    rate: u32,
}

impl<'w> Installation<'w> {
    // Service effects precede observers at the same instant. With no more
    // observers or drivers, future timers need not keep the scheduler alive.
    pub(super) fn advance_to(&self, at: Duration) -> Result<(), String> {
        loop {
            let now = self.clock.now();
            let wake = self.providers.values().filter_map(|p| p.advance(now)).min();
            if wake.is_some_and(|wake| wake <= now) {
                return Err("the next provider wake must advance time".to_owned());
            }
            if now >= at {
                return Ok(());
            }
            let until = wake.map_or(at, |next| next.min(at));
            self.clock.elapse(until.saturating_sub(now));
            if self.clock.now() != until {
                return Err("provider clock cannot reach the next wake".to_owned());
            }
        }
    }

    pub(super) fn select(
        &self,
        placed: &Placed,
    ) -> Result<ByProvider<&'w dyn provider::Simulated>, String> {
        placed.by_provider(|on| {
            self.providers
                .get(on)
                .copied()
                .ok_or_else(|| format!("missing simulated provider `{on}`"))
        })
    }
}

struct Done<'w> {
    record: Option<Record<'w>>,
    outcome: Result<Outcome, Stopped>,
    cleanup_error: Option<Stopped>,
}

impl<'w> Done<'w> {
    fn recorded(record: Record<'w>, outcome: Option<Outcome>, result: Result<(), Stopped>) -> Self {
        let mut error = result.err();
        let outcome = outcome.ok_or_else(|| {
            error
                .take()
                .unwrap_or_else(|| Stopped::Failed("the run ended without a verdict".into()))
        });
        Self {
            record: Some(record),
            outcome,
            cleanup_error: error,
        }
    }
}

impl<'w> Task<'w> {
    fn new(
        installation: &'w Installation<'w>,
        run: SimulationRun<'w>,
        shared: bool,
        slot: &'w mut Option<Slot>,
    ) -> Result<Box<Self>, Stopped> {
        let Slot { storage, routes } = slot.insert(Slot {
            storage: Memory::new(installation.clock.since(run.start), run.schedule.fault),
            routes: Routes::default(),
        });
        let mut world = World::new(
            run.schedule.seed,
            run.start,
            run.outputs,
            run.placed,
            installation,
            run.run,
            storage,
        )?;
        if shared {
            world.sockets.push(world.provision.run.as_str());
        }
        let hard_end = run
            .start
            .checked_add(world.hard_end)
            .ok_or_else(|| "the run's hard end overflows the host clock".to_owned())?;
        // A crash or a verdict write can start at the hard end. Reserve
        // time for its delay and leave room to observe completion.
        let room = Duration::MAX.saturating_sub(hard_end);
        if let SimulationRecovery::ReapAfter(delay) = run.recovery
            && !delay.is_zero()
            && delay >= room
        {
            return Err("the recovery delay overflows the host clock"
                .to_owned()
                .into());
        }
        if let Some(
            SimulationFault::DelayProviderConnect(delay)
            | SimulationFault::FailInspectionConnect(delay)
            | SimulationFault::DelayProviderRead(delay)
            | SimulationFault::DelayProviderUnlink(delay)
            | SimulationFault::DelayCheckpoint(delay)
            | SimulationFault::DelayListenerReply(_, delay)
            | SimulationFault::DelayModel(_, delay)
            | SimulationFault::DelayModelReply(_, delay)
            | SimulationFault::DelayTree(_, delay)
            | SimulationFault::DelayTreeReply(_, delay)
            | SimulationFault::DelayPayload(delay)
            | SimulationFault::DelayAppendReply(delay)
            | SimulationFault::DelayLoad(delay)
            | SimulationFault::DelayVerdictFile(delay)
            | SimulationFault::DelayVerdictDirectory(delay),
        ) = run.schedule.fault
            && !delay.is_zero()
            && delay >= room
        {
            return Err("the record delay overflows the host clock"
                .to_owned()
                .into());
        }
        routes.configure(&mut world, run.script)?;
        Ok(Box::new(Self {
            world,
            routes,
            reap: run.schedule.reap,
            recovery: run.recovery,
        }))
    }

    // Provider operations can outlast the hard end. If no further turn fits,
    // leave the record and outstanding claims as they stood at driver loss.
    fn overflow(mut self, stage: Stage<'_>) -> Result<Report, Stopped> {
        let why = self
            .world
            .crash("the driver's next wakeup overflows the host clock");
        let (record, outcome) = match stage {
            Stage::Start(_) => return Err(why),
            Stage::Running(driver, _) | Stage::Settling(driver, _) => {
                (driver.record, self.world.observed(driver.owner))
            }
            Stage::Leave(done) => {
                return self
                    .world
                    .report(done.record, done.outcome, done.cleanup_error);
            }
            Stage::Reap(recovery) => (recovery.record, recovery.outcome),
        };
        self.world
            .report(Some(record), outcome.ok_or_else(|| why.clone()), Some(why))
    }

    fn start(
        &mut self,
        bodies: &'w Bodies<'w>,
    ) -> Result<ControlFlow<Done<'w>, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let placed = world.placed;
        let reserved = crate::sandbox::reserve(placed, |name, phases| {
            world
                .providers
                .get(name)
                .reserve(&world.provision.run, phases)
        })?;
        let assets = match world.publish() {
            Ok(assets) => assets,
            Err(why) => {
                return Ok(ControlFlow::Break(Done {
                    record: None,
                    outcome: Err(why),
                    cleanup_error: None,
                }));
            }
        };
        let (core, actions) = Core::start(placed);
        let record = world.start(&actions, assets)?;
        let budgets = self
            .routes
            .budgets
            .as_ref()
            .map(crate::Budgets::unspent)
            .unwrap_or_default();
        let routing = routing::Routing::new(placed.workflow(), &self.routes.tables, budgets);
        let owner = Owner::new(placed, bodies, core, routing);
        let driver = Box::new(Driver {
            owner,
            record,
            reserved,
        });
        Ok(ControlFlow::Continue(Stage::Running(
            driver,
            Phase::new(actions),
        )))
    }

    fn lost(&mut self, driver: Driver<'w>, completed: Result<(), Stopped>) -> Stage<'w> {
        let world = &mut self.world;
        let outcome = world.observed(driver.owner);
        drop(driver.reserved);
        world.lost();
        let SimulationRecovery::ReapAfter(delay) = self.recovery else {
            world.delay = Duration::ZERO;
            return Stage::Leave(Box::new(Done {
                record: Some(driver.record),
                outcome: outcome.ok_or_else(|| {
                    completed.err().unwrap_or_else(|| {
                        Stopped::Failed("the driver stopped before recording a verdict".into())
                    })
                }),
                cleanup_error: Some(Stopped::Failed(
                    "the driver stopped without confirming cleanup".into(),
                )),
            }));
        };
        world.delay = delay;
        Stage::Reap(Box::new(Recovery {
            record: driver.record,
            completed,
            outcome,
            state: Reaping::Start(self.reap),
        }))
    }

    fn step(&mut self, stage: Stage<'w>) -> Result<ControlFlow<Done<'w>, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let (mut driver, completed) = match stage {
            Stage::Start(bodies) => return self.start(bodies),
            Stage::Running(mut driver, phase) => {
                let completed = match phase.advance(&mut driver.owner, &mut driver.record, world) {
                    ControlFlow::Continue(phase) if !world.disk.crashed => {
                        return Ok(ControlFlow::Continue(Stage::Running(driver, phase)));
                    }
                    ControlFlow::Continue(Phase::Run(_)) => {
                        Err("the driver stopped before recording a verdict"
                            .to_owned()
                            .into())
                    }
                    ControlFlow::Continue(Phase::Drain(drain)) => drain.result,
                    ControlFlow::Continue(
                        Phase::Shutdown(done)
                        | Phase::FinishCaptures(done)
                        | Phase::Sweep {
                            completed: done, ..
                        },
                    )
                    | ControlFlow::Break(done) => done,
                };
                if world.disk.crashed {
                    return Ok(ControlFlow::Continue(self.lost(*driver, completed)));
                }
                // Linux joins the log writer before the run releases its reservation.
                if let Some(delay) = world.until_written() {
                    world.delay = delay;
                    return Ok(ControlFlow::Continue(Stage::Settling(driver, completed)));
                }
                (driver, completed)
            }
            Stage::Settling(driver, completed) => (driver, completed),
            Stage::Leave(done) => return Ok(ControlFlow::Break(*done)),
            Stage::Reap(mut recovery) => {
                let released = match world.recover(recovery.state) {
                    Ok(ControlFlow::Continue(next)) => {
                        recovery.state = next;
                        return Ok(ControlFlow::Continue(Stage::Reap(recovery)));
                    }
                    Ok(ControlFlow::Break(())) => Ok(()),
                    Err(why) => Err(why),
                };
                let Recovery {
                    record,
                    completed,
                    outcome,
                    ..
                } = *recovery;
                let result = if outcome.is_some() {
                    released.map_err(Stopped::Failed)
                } else {
                    crate::failed_also(completed, released)
                };
                return Ok(ControlFlow::Break(Done::recorded(record, outcome, result)));
            }
        };
        let settled = world.settle(&mut driver.record, &mut driver.owner);
        let result = crate::failed_also(completed, settled);
        let outcome = world.observed(driver.owner);
        let result = world.flush(&mut driver.record, result);
        Ok(ControlFlow::Break(Done::recorded(
            driver.record,
            outcome,
            result,
        )))
    }
}
