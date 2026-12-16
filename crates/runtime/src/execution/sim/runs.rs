use std::collections::{BTreeMap, BTreeSet};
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
    Owner, ReapCrash, Record, Report, Schedule, SimulationCall, SimulationFault, SimulationScript,
    Stopped, World,
};
use crate::execution::owner::Phase;
use crate::execution::routing;
use crate::task::Bodies;

pub struct SimulationRun<'w> {
    pub run: RunTag,
    /// Start of this driver on the host clock.
    pub start: Duration,
    /// Delay between losing the driver and starting recovery.
    pub reap_after: Duration,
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
        reap_after: Duration::ZERO,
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
    schedule(providers, capacity, poll)
}

struct Routes {
    tables: BTreeMap<RoleId, routing::Table>,
    budgets: Option<crate::Budgets>,
}

impl Routes {
    fn new(world: &mut World<'_>, script: SimulationScript<'_>) -> Result<Self, Stopped> {
        let workflow = world.placed.workflow();
        let mut tables = BTreeMap::new();
        let mut budgets = None;
        if let Some(model) = world.script(script)? {
            let served = crate::model::routes(workflow, model.servings)?;
            tables = routing::tables(workflow, &served);
            budgets = Some(model.budgets);
        } else if workflow
            .roles()
            .any(|(role, _)| workflow.model(role).is_some())
        {
            return Err("supply the simulated model routes".to_owned().into());
        }
        Ok(Self { tables, budgets })
    }
}

struct Task<'w> {
    world: World<'w>,
    routes: &'w Routes,
    reap: Option<ReapCrash>,
    reap_after: Duration,
}

enum Stage<'w> {
    Start(&'w Bodies<'w>),
    Running(Box<Driver<'w>>, Phase),
    Settling(Box<Driver<'w>>, Result<(), Stopped>),
    Reap(Box<Recovery>),
}

struct Recovery {
    record: Record,
    completed: Result<(), Stopped>,
    outcome: Option<Outcome>,
    state: Reaping,
}

struct Driver<'w> {
    owner: Owner<'w>,
    record: Record,
    reserved: ByProvider<Reservation>,
}

fn drive(
    providers: &Providers<'_>,
    runs: Vec<SimulationRun<'_>>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    let count = runs.len();
    let mut initial = runs;
    schedule(providers, count, |_, submissions| {
        submissions.append(&mut initial);
        None
    })
}

pub(super) struct Installation<'w> {
    providers: &'w Providers<'w>,
    pub clock: Virtual,
}

impl<'w> Installation<'w> {
    fn new(providers: &'w Providers<'w>) -> Result<Self, Stopped> {
        let mut clocks = providers.values().map(|p| p.clock());
        let clock = clocks
            .next()
            .ok_or_else(|| "simulation needs a provider".to_owned())?;
        if !clocks.all(|other| clock.shares_time_with(&other)) {
            return Err("simulated providers must share a clock".to_owned().into());
        }
        if !clock.now().is_zero() {
            return Err("simulation needs a fresh provider with its clock at zero"
                .to_owned()
                .into());
        }
        Ok(Self { providers, clock })
    }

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

fn schedule<'w>(
    providers: &Providers<'_>,
    capacity: usize,
    mut poll: impl FnMut(Duration, &mut Vec<SimulationRun<'w>>) -> Option<Duration>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    let installation = Installation::new(providers)?;
    let clock = &installation.clock;
    let mut tags = BTreeSet::new();
    // Owners borrow routing tables across turns. Each submission gets its
    // own slot, which stays put as later builds finish.
    let mut routes: Vec<_> = std::iter::repeat_with(|| None).take(capacity).collect();
    let mut slots = routes.iter_mut().enumerate();
    let mut queue = BTreeMap::new();
    let mut results = BTreeMap::new();
    let mut submissions = Vec::new();
    let mut submit = |now, queue: &mut BTreeMap<_, _>| -> Result<_, Stopped> {
        let next = poll(now, &mut submissions);
        if next.is_some_and(|wake| wake <= now) {
            return Err("the next submission poll must advance time"
                .to_owned()
                .into());
        }
        let mut batch = Vec::with_capacity(submissions.len());
        for run in submissions.drain(..) {
            if !tags.insert(run.run.as_str().to_owned()) {
                return Err(format!("duplicate run tag {}", run.run.as_str()).into());
            }
            if run.start < now {
                return Err("the run starts before its submission".to_owned().into());
            }
            let (index, slot) = slots
                .next()
                .ok_or_else(|| "too many simulation runs".to_owned())?;
            let key = (run.start, index);
            let stage = Stage::Start(run.bodies);
            let task = Task::new(&installation, run, capacity > 1, slot)?;
            batch.push((key, (task, stage)));
        }
        queue.extend(batch);
        Ok(next)
    };
    let mut next = Ok(Some(Duration::ZERO));
    loop {
        if let Ok(Some(at)) = next
            && queue
                .first_key_value()
                .is_none_or(|((wake, _), _)| at <= *wake)
        {
            installation.advance_to(at)?;
            next = submit(clock.now(), &mut queue);
            continue;
        }
        let Some(((at, index), (mut task, stage))) = queue.pop_first() else {
            break;
        };
        installation.advance_to(at)?;
        task.world.delay = Duration::ZERO;
        let result = match task.step(stage) {
            Ok(ControlFlow::Continue(stage)) => {
                if let Some(wake) = clock.now().checked_add(task.world.delay) {
                    queue.insert((wake, index), (task, stage));
                    continue;
                }
                task.overflow(stage)
            }
            Ok(ControlFlow::Break(done)) => {
                task.world
                    .report(done.record, done.outcome, done.cleanup_error)
            }
            Err(why) => Err(why),
        };
        results.insert(index, result);
    }
    next.map(|_| results.into_values().collect())
}

struct Done {
    record: Option<Record>,
    outcome: Result<Outcome, Stopped>,
    cleanup_error: Option<Stopped>,
}

impl Done {
    fn recorded(record: Record, outcome: Option<Outcome>, result: Result<(), Stopped>) -> Self {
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
        slot: &'w mut Option<Routes>,
    ) -> Result<Box<Self>, Stopped> {
        let mut sockets = std::path::PathBuf::from("/sockets");
        if shared {
            sockets.push(run.run.as_str());
        }
        let mut world = World::new(
            run.schedule,
            run.start,
            run.outputs,
            run.placed,
            installation,
            run.run,
            sockets,
        )?;
        let hard_end = run
            .start
            .checked_add(world.hard_end)
            .ok_or_else(|| "the run's hard end overflows the host clock".to_owned())?;
        // A crash or a verdict write can start at the hard end. Reserve
        // time for its delay and leave room to observe completion.
        let room = Duration::MAX.saturating_sub(hard_end);
        if !run.reap_after.is_zero() && run.reap_after >= room {
            return Err("the recovery delay overflows the host clock"
                .to_owned()
                .into());
        }
        if let Some(
            SimulationFault::DelayCheckpoint(delay)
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
        let routes = slot.insert(Routes::new(&mut world, run.script)?);
        Ok(Box::new(Self {
            world,
            routes,
            reap: run.schedule.reap,
            reap_after: run.reap_after,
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
            Stage::Reap(recovery) => (recovery.record, recovery.outcome),
        };
        self.world
            .report(Some(record), outcome.ok_or_else(|| why.clone()), Some(why))
    }

    fn start(&mut self, bodies: &'w Bodies<'w>) -> Result<ControlFlow<Done, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let placed = world.placed;
        let reserved = crate::sandbox::reserve(placed, |name, phases| {
            world.providers.get(name).reserve(&world.run, phases)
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

    fn step(&mut self, stage: Stage<'w>) -> Result<ControlFlow<Done, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let (mut driver, completed) = match stage {
            Stage::Start(bodies) => return self.start(bodies),
            Stage::Running(mut driver, phase) => {
                let completed = match phase.advance(&mut driver.owner, &mut driver.record, world) {
                    ControlFlow::Continue(Phase::Shutdown(done)) if world.restarted() => done,
                    ControlFlow::Continue(phase) => {
                        return Ok(ControlFlow::Continue(Stage::Running(driver, phase)));
                    }
                    ControlFlow::Break(done) => done,
                };
                if world.restarted() {
                    let outcome = world.observed(driver.owner);
                    drop(driver.reserved);
                    world.delay = self.reap_after;
                    return Ok(ControlFlow::Continue(Stage::Reap(Box::new(Recovery {
                        record: driver.record,
                        completed,
                        outcome,
                        state: Reaping::Start(self.reap),
                    }))));
                }
                // Linux joins the log writer before the run releases its reservation.
                if let Some(delay) = world.until_written() {
                    world.delay = delay;
                    return Ok(ControlFlow::Continue(Stage::Settling(driver, completed)));
                }
                (driver, completed)
            }
            Stage::Settling(driver, completed) => (driver, completed),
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
        Ok(ControlFlow::Break(Done::recorded(
            driver.record,
            world.observed(driver.owner),
            result,
        )))
    }
}
