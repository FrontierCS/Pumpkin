use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use provider::simulation::Providers;

use super::super::Observation;
use super::{Installation, Reaping, Report, SimulationRun, Slot, Stage, Stopped, Task};

/// One provider installation. A host's providers share a local clock, independent of other hosts.
pub struct SimulationHost<'a> {
    pub providers: &'a Providers<'a>,
    /// Reading of the local monotonic clock at the start of the simulation.
    pub epoch: Duration,
    pub drift_ppm: i16,
}

pub struct SimulationSubmission<'w> {
    pub host: usize,
    pub run: SimulationRun<'w>,
}

/// Runs are numbered in submission order, starting at zero.
pub enum SimulationEvent {
    Lost(usize),
    Reaping(usize),
    Ended {
        run: usize,
        result: Result<Box<Report>, Stopped>,
    },
}

pub struct SimulationTurn<'a, 'w> {
    pub now: Duration,
    pub events: Vec<SimulationEvent>,
    active: &'a mut BTreeMap<usize, Active<'w>>,
}

impl<'w> SimulationTurn<'_, 'w> {
    fn driver(&mut self, run: usize) -> Option<&mut Active<'w>> {
        self.active
            .get_mut(&run)
            .filter(|active| matches!(active.stage, Stage::Running(..)))
    }

    /// Pause just this driver. Its provider and the other drivers continue to run.
    pub fn pause(&mut self, run: usize, until: Duration) -> bool {
        if until <= self.now {
            return false;
        }
        let Some(driver) = self.driver(run) else {
            return false;
        };
        driver.paused = driver.paused.max(until);
        true
    }

    /// Signal a live driver, waking it from a wait unless it is paused.
    pub fn cancel(&mut self, run: usize) -> bool {
        let now = self.now;
        let Some(driver) = self.driver(run) else {
            return false;
        };
        driver.task.world.storage.interrupted.set(true);
        driver.wake = driver.wake.min(now);
        true
    }

    /// The stable log prefix while this driver is running.
    pub fn follow<T>(&self, run: usize, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
        let stored = self.active.get(&run)?.task.world.storage;
        Some(read(&stored.bytes.borrow()[..stored.durable.get()]))
    }

    /// A copy can start after driver loss, before the operator locks the record.
    pub fn lost_record(&self, run: usize) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
        let active = self.active.get(&run).filter(|driver| driver.lost())?;
        let world = &active.task.world;
        let mut files = world.disk.before_reap();
        files.extend(world.trees.files().contents());
        files.extend(world.models.storage.files.clone());
        files.insert("log.jsonl".into(), world.storage.bytes.borrow().clone());
        for (digest, bytes) in world.storage.payloads.borrow().iter() {
            files.insert(Path::new("payloads").join(digest.hex()), bytes.to_vec());
        }
        Some(files)
    }
}

const NORMAL_RATE_PPM: u32 = 1_000_000;
// Bound spins independently for each driver. A deliberate wait for a timer
// can repeat until a service deadline, even when no bytes are flowing.
const MAX_IDLE_POLLS: usize = 4096;

fn duration(nanos: u128) -> Option<Duration> {
    (nanos <= Duration::MAX.as_nanos()).then(|| Duration::from_nanos_u128(nanos))
}

impl<'w> Installation<'w> {
    fn new(settings: &SimulationHost<'w>) -> Result<Self, Stopped> {
        let providers = settings.providers;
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
        Ok(Self {
            providers,
            clock,
            epoch: settings.epoch,
            rate: NORMAL_RATE_PPM.saturating_add_signed(i32::from(settings.drift_ppm)),
        })
    }

    fn local(&self, at: Duration) -> Result<Duration, String> {
        let elapsed = at.as_nanos() * u128::from(self.rate) / u128::from(NORMAL_RATE_PPM);
        duration(elapsed)
            .and_then(|elapsed| self.epoch.checked_add(elapsed))
            .ok_or_else(|| "the simulation overflows the local clock".to_owned())
    }

    // Wake at the first instant at which the local deadline has arrived.
    fn global(&self, at: Duration) -> Option<Duration> {
        let elapsed = at.checked_sub(self.epoch)?;
        if self.rate == NORMAL_RATE_PPM {
            return Some(elapsed);
        }
        let nanos = elapsed.as_nanos() * u128::from(NORMAL_RATE_PPM);
        duration(nanos.div_ceil(u128::from(self.rate)))
    }
}

struct Active<'w> {
    task: Box<Task<'w>>,
    stage: Stage<'w>,
    wake: Duration,
    paused: Duration,
    idle: usize,
}

impl Active<'_> {
    fn lost(&self) -> bool {
        matches!(self.stage, Stage::Leave(_)) || self.awaiting_reap()
    }

    fn awaiting_reap(&self) -> bool {
        matches!(&self.stage, Stage::Reap(recovery) if matches!(recovery.state, Reaping::Start(_)))
    }
}

pub(super) fn single<'w>(
    providers: &Providers<'_>,
    capacity: usize,
    mut poll: impl FnMut(Duration, &mut Vec<SimulationRun<'w>>) -> Option<Duration>,
) -> Result<Vec<Result<Report, Stopped>>, Stopped> {
    let host = SimulationHost {
        providers,
        epoch: Duration::ZERO,
        drift_ppm: 0,
    };
    let mut results = BTreeMap::new();
    let mut pending = Vec::new();
    let mut next = Some(Duration::ZERO);
    simulate_hosts(&[host], capacity, |turn, batch| {
        for event in turn.events {
            if let SimulationEvent::Ended { run, result } = event {
                results.insert(run, result.map(|report| *report));
            }
        }
        if next.is_some_and(|at| at <= turn.now) {
            next = poll(turn.now, &mut pending);
            batch.extend(
                pending
                    .drain(..)
                    .map(|run| SimulationSubmission { host: 0, run }),
            );
        }
        next
    })?;
    Ok(results.into_values().collect())
}

/// Drive clients, services and runs on one virtual timeline.
///
/// The callback receives each change in ownership and each result. Return an
/// extra wake strictly after the current time or `None` to wait only for events.
pub fn simulate_hosts<'w>(
    settings: &[SimulationHost<'_>],
    capacity: usize,
    mut poll: impl FnMut(SimulationTurn<'_, '_>, &mut Vec<SimulationSubmission<'w>>) -> Option<Duration>,
) -> Result<(), Stopped> {
    let hosts = installations(settings)?;
    // Drivers, log writers and guests borrow their run's storage and route tables.
    // Keep each slot in place as later builds finish and new runs arrive.
    let mut slots: Vec<_> = std::iter::repeat_with(|| None).take(capacity).collect();
    let mut admissions = Admissions {
        slots: slots.iter_mut().enumerate(),
        tags: BTreeSet::new(),
        shared: capacity > 1,
    };
    let mut active = BTreeMap::new();
    let mut now = Duration::ZERO;
    let mut next = Ok(Some(now));
    let mut events = Vec::new();
    let mut batch = Vec::new();
    loop {
        let driver = earliest(&active);
        let client = match next {
            Ok(_) if !events.is_empty() => Some(now),
            Ok(Some(at)) if driver.is_none_or(|(wake, _)| at <= wake) => Some(at),
            _ => None,
        };
        let Some(at) = client.or_else(|| driver.map(|(at, _)| at)) else {
            return next.map(|_| ());
        };
        now = now.max(at);
        for host in &hosts {
            host.advance_to(host.local(now)?)?;
        }
        if client.is_some() {
            let turn = SimulationTurn {
                now,
                events: std::mem::take(&mut events),
                active: &mut active,
            };
            let wake = poll(turn, &mut batch);
            next = admissions.submit(&hosts, &mut active, now, wake, batch.drain(..));
        } else if let Some((_, index)) = driver {
            advance(&mut active, index, &mut now, &mut events)?;
        }
    }
}

fn earliest(active: &BTreeMap<usize, Active<'_>>) -> Option<(Duration, usize)> {
    active
        .iter()
        .map(|(&index, task)| (task.wake.max(task.paused), index))
        .min()
}

fn installations<'p>(settings: &[SimulationHost<'p>]) -> Result<Vec<Installation<'p>>, Stopped> {
    if settings.is_empty() {
        return Err("simulation needs at least one host".to_owned().into());
    }
    let mut hosts: Vec<Installation<'p>> = Vec::with_capacity(settings.len());
    for setting in settings {
        let installation = Installation::new(setting)?;
        if hosts
            .iter()
            .any(|host| !host.clock.independent_of(&installation.clock))
        {
            return Err("simulated hosts need distinct clocks".to_owned().into());
        }
        hosts.push(installation);
    }
    Ok(hosts)
}

struct Admissions<'w> {
    slots: std::iter::Enumerate<std::slice::IterMut<'w, Option<Slot>>>,
    tags: BTreeSet<String>,
    shared: bool,
}

impl<'w> Admissions<'w> {
    fn submit(
        &mut self,
        hosts: &'w [Installation<'w>],
        active: &mut BTreeMap<usize, Active<'w>>,
        now: Duration,
        next: Option<Duration>,
        submissions: impl ExactSizeIterator<Item = SimulationSubmission<'w>>,
    ) -> Result<Option<Duration>, Stopped> {
        if next.is_some_and(|wake| wake <= now) {
            return Err("the next submission poll must advance time"
                .to_owned()
                .into());
        }
        let mut batch = Vec::with_capacity(submissions.len());
        for SimulationSubmission { host, mut run } in submissions {
            if !self.tags.insert(run.run.as_str().to_owned()) {
                return Err(format!("duplicate run tag {}", run.run.as_str()).into());
            }
            let installation = hosts
                .get(host)
                .ok_or_else(|| format!("unknown host {host}"))?;
            if run.start < now {
                return Err("the run starts before its submission".to_owned().into());
            }
            let (index, slot) = self
                .slots
                .next()
                .ok_or_else(|| "too many simulation runs".to_owned())?;
            let wake = run.start;
            run.start = installation.local(wake)?;
            let stage = Stage::Start(run.bodies);
            let task = Task::new(installation, run, self.shared, slot)?;
            batch.push((
                index,
                Active {
                    task,
                    stage,
                    wake,
                    paused: Duration::ZERO,
                    idle: 0,
                },
            ));
        }
        active.extend(batch);
        Ok(next)
    }
}

fn advance(
    active: &mut BTreeMap<usize, Active<'_>>,
    run: usize,
    now: &mut Duration,
    events: &mut Vec<SimulationEvent>,
) -> Result<(), Stopped> {
    let Some(mut current) = active.remove(&run) else {
        unreachable!("the timeline selects a live driver")
    };
    let host = current.task.world.installation;
    if current.awaiting_reap() {
        events.push(SimulationEvent::Reaping(run));
    }
    let fuel = current.fuel();
    let task = &mut current.task;
    task.world.delay = Duration::ZERO;
    let before = task.world.storage.trace.borrow().len();
    let transferred = task.world.socket_bytes;
    let step = task.step(current.stage);
    let at = host.clock.now();
    let elapsed = host
        .global(at)
        .ok_or_else(|| "the driver overflows the simulation clock".to_owned())?;
    *now = (*now).max(elapsed);
    let result = match step {
        Ok(ControlFlow::Continue(stage)) => {
            if let Some(wake) = at
                .checked_add(task.world.delay)
                .and_then(|at| host.global(at))
            {
                current.stage = stage;
                current.wake = wake.max(*now);
                current.observe_progress(before, transferred, fuel);
                if current.lost() {
                    events.push(SimulationEvent::Lost(run));
                }
                active.insert(run, current);
                return Ok(());
            }
            current.task.overflow(stage)
        }
        Ok(ControlFlow::Break(done)) => {
            current
                .task
                .world
                .report(done.record, done.outcome, done.cleanup_error)
        }
        Err(why) => Err(why),
    };
    events.push(SimulationEvent::Ended {
        run,
        result: result.map(Box::new),
    });
    Ok(())
}

impl Active<'_> {
    fn fuel(&self) -> u64 {
        let Stage::Running(driver, _) = &self.stage else {
            return 0;
        };
        if driver.owner.compute.is_empty() {
            return 0;
        }
        driver
            .owner
            .slots
            .values()
            .filter_map(|slot| match &slot.stage {
                crate::execution::Stage::Running(call) => call.target.computing_fuel(),
                _ => None,
            })
            .sum()
    }

    fn observe_progress(&mut self, before: usize, transferred: u64, fuel: u64) {
        let world = &self.task.world;
        let trace = world.storage.trace.borrow();
        let progressed = trace[before..].iter().any(|(_, event)| match event {
            Observation::Blocked(..)
            | Observation::SandboxTurn(_)
            | Observation::Inspect(_)
            | Observation::Console(_)
            | Observation::UpstreamRead(_, 0) => false,
            Observation::Read(_, bytes) | Observation::Write(_, bytes) => !bytes.is_empty(),
            _ => true,
        });
        if !world.delay.is_zero()
            || progressed
            || world.socket_bytes != transferred
            || self.fuel() != fuel
        {
            self.idle = 0;
            return;
        }
        self.idle += 1;
        assert!(
            self.idle <= MAX_IDLE_POLLS,
            "run {} issued {} immediate polls without progress at {:?} after {:?}",
            world.provision.run.as_str(),
            self.idle,
            world.storage.clock.now(),
            trace.last()
        );
    }
}
