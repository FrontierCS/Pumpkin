use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::Duration;

use decision::{Core, Outcome};
use placement::{ByProvider, Placed};
use provider::{Reservation, RunTag, Simulated};
use schema::workflow::RoleId;

use super::service::{Reaping, Sweep};
use super::{
    Files, OutputCall, Owner, ReapCrash, Record, Report, Schedule, SimulationScript, Stopped, World,
};
use crate::execution::owner::Turns;
use crate::execution::routing;
use crate::execution::shared::Drain;
use crate::task::Bodies;

pub struct SimulationRun<'w> {
    pub run: RunTag,
    /// Delay from submission to the start of this driver.
    pub start: Duration,
    /// Delay between losing the driver and starting recovery.
    pub reap_after: Duration,
    pub placed: &'w Placed,
    pub bodies: &'w Bodies<'w>,
    pub schedule: Schedule,
    pub outputs: Vec<Vec<OutputCall>>,
    pub script: SimulationScript<'w>,
}

/// Simulate one workflow on a fresh provider.
///
/// Supply a nonempty sequence of output calls per agent, in declaration order.
///
/// Targets can exchange files and run `cat` on staged input without starting
/// a process. The report retains the trace and stored bytes on a stopped run.
pub fn simulate(
    placed: &Placed,
    bodies: &Bodies<'_>,
    provider: &impl Simulated,
    schedule: Schedule,
    outputs: Vec<Vec<OutputCall>>,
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
    drive(provider, vec![run])?.remove(0)
}

/// Run independent workflows on one fresh host. Each trace starts at its own zero.
///
/// Submit all runs together. Reusing a provider could give a new driver
/// authority over sandboxes still owned by an older run.
///
/// Invalid inputs fail before admission. Reservation failures affect only the
/// run that requested the resources. Results are returned in input order.
pub fn simulate_runs(
    provider: &impl Simulated,
    runs: Vec<SimulationRun<'_>>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    drive(provider, runs)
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
    reap: Option<ReapCrash>,
    reap_after: Duration,
}

enum Stage<'w> {
    Start(&'w Bodies<'w>),
    Running(Box<Driver<'w>>),
    Reap(Box<Recovery>),
}

struct Recovery {
    record: Record,
    completed: Result<(), Stopped>,
    outcome: Option<Outcome>,
    state: Reaping,
}

struct Driver<'w> {
    owner: Owner<'w, Files>,
    phase: Phase,
    record: Record,
    reserved: ByProvider<Reservation>,
}

enum Phase {
    Run(Box<Turns>),
    Drain(Drain),
    Sweep {
        completed: Result<(), Stopped>,
        sweep: Sweep,
    },
}

impl Phase {
    fn advance(
        self,
        owner: &mut Owner<'_, Files>,
        record: &mut Record,
        world: &mut World<'_>,
    ) -> ControlFlow<Result<(), Stopped>, Self> {
        let shutdown = match self {
            Self::Run(mut turns) => {
                let completed = match owner.turn(world, record, &mut turns) {
                    Ok(ControlFlow::Continue(())) => {
                        return ControlFlow::Continue(Self::Run(turns));
                    }
                    Ok(ControlFlow::Break(())) => Ok(()),
                    Err(why) => Err(why),
                };
                if world.restarted() {
                    return ControlFlow::Break(completed);
                }
                owner.shutdown(world, completed)
            }
            Self::Drain(drain) => owner.drain(world, drain),
            Self::Sweep { completed, sweep } => {
                return match world.sweep(sweep) {
                    ControlFlow::Continue(sweep) => {
                        ControlFlow::Continue(Self::Sweep { completed, sweep })
                    }
                    ControlFlow::Break(done) => {
                        ControlFlow::Break(crate::failed_also(completed, done))
                    }
                };
            }
        };
        ControlFlow::Continue(match shutdown {
            ControlFlow::Continue(drain) => Self::Drain(drain),
            ControlFlow::Break(completed) => Self::Sweep {
                completed,
                sweep: Sweep::Drain(Ok(())),
            },
        })
    }
}

fn drive(
    provider: &impl Simulated,
    runs: Vec<SimulationRun<'_>>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    let clock = provider.clock();
    if !clock.now().is_zero() {
        return Err("simulation needs a fresh provider with its clock at zero"
            .to_owned()
            .into());
    }
    let mut tags = BTreeSet::new();
    let mut routes = Vec::new();
    let mut queue = BTreeMap::new();
    let shared = runs.len() > 1;
    for (index, run) in runs.into_iter().enumerate() {
        if !tags.insert(run.run.as_str().to_owned()) {
            return Err(format!("duplicate run tag {}", run.run.as_str()).into());
        }
        let origin = run.start;
        let mut sockets = std::path::PathBuf::from("/sockets");
        if shared {
            sockets.push(run.run.as_str());
        }
        let mut world = World::new(
            run.schedule,
            origin,
            run.outputs,
            run.placed,
            provider,
            run.run,
            sockets,
        )?;
        if origin.checked_add(world.hard_end).is_none() {
            return Err("the run's hard end overflows the host clock"
                .to_owned()
                .into());
        }
        routes.push(Routes::new(&mut world, run.script)?);
        let task = Task {
            world,
            reap: run.schedule.reap,
            reap_after: run.reap_after,
        };
        queue.insert((origin, index), (Box::new(task), Stage::Start(run.bodies)));
    }
    let mut results = BTreeMap::new();
    while let Some(((at, index), (mut task, stage))) = queue.pop_first() {
        clock.elapse(at.saturating_sub(clock.now()));
        task.world.delay = Duration::ZERO;
        match task.step(stage, &routes[index]) {
            Ok(ControlFlow::Continue(stage)) => {
                let wake = clock.now().saturating_add(task.world.delay);
                queue.insert((wake, index), (task, stage));
            }
            Ok(ControlFlow::Break(done)) => {
                results.insert(
                    index,
                    task.world
                        .report(done.record, done.outcome, done.cleanup_error),
                );
            }
            Err(why) => {
                results.insert(index, Err(why));
            }
        }
    }
    Ok(results.into_values().collect())
}

struct Done {
    record: Option<Record>,
    outcome: Result<Outcome, Stopped>,
    cleanup_error: Option<Stopped>,
}

impl<'w> Task<'w> {
    fn start(
        &mut self,
        bodies: &'w Bodies<'w>,
        routes: &'w Routes,
    ) -> Result<ControlFlow<Done, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let placed = world.placed;
        let reserved = crate::sandbox::reserve(placed, |_, phases| {
            world.provider.reserve(&world.run, phases)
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
        let budgets = routes
            .budgets
            .as_ref()
            .map(crate::Budgets::unspent)
            .unwrap_or_default();
        let routing = routing::Routing::new(&routes.tables, budgets);
        let owner = Owner::new(placed, bodies, core, record.files.clone(), routing);
        let turns = Box::new(Turns::new(actions));
        Ok(ControlFlow::Continue(Stage::Running(Box::new(Driver {
            owner,
            phase: Phase::Run(turns),
            record,
            reserved,
        }))))
    }

    fn step(
        &mut self,
        stage: Stage<'w>,
        routes: &'w Routes,
    ) -> Result<ControlFlow<Done, Stage<'w>>, Stopped> {
        let world = &mut self.world;
        let (record, outcome, result) = match stage {
            Stage::Start(bodies) => return self.start(bodies, routes),
            Stage::Running(mut driver) => {
                let completed =
                    match driver
                        .phase
                        .advance(&mut driver.owner, &mut driver.record, world)
                    {
                        ControlFlow::Continue(phase) => {
                            driver.phase = phase;
                            return Ok(ControlFlow::Continue(Stage::Running(driver)));
                        }
                        ControlFlow::Break(done) => done,
                    };
                let Driver {
                    mut owner,
                    mut record,
                    reserved,
                    ..
                } = *driver;
                if world.restarted() {
                    let outcome = owner.outcome();
                    drop(reserved);
                    world.delay = self.reap_after;
                    return Ok(ControlFlow::Continue(Stage::Reap(Box::new(Recovery {
                        record,
                        completed,
                        outcome,
                        state: Reaping::Start(self.reap),
                    }))));
                }
                let result = crate::failed_also(completed, world.settle(&mut record, &mut owner));
                (record, owner.outcome(), result)
            }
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
                (record, outcome, result)
            }
        };
        let mut error = result.err();
        let outcome = outcome.ok_or_else(|| {
            error
                .take()
                .unwrap_or_else(|| Stopped::Failed("the run ended without a verdict".into()))
        });
        Ok(ControlFlow::Break(Done {
            record: Some(record),
            outcome,
            cleanup_error: error,
        }))
    }
}
