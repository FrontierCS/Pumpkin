//! Build, run and follow multiple workflows against one installation per host.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use containerd::simulation::Daemon;
use containerd_provider::Simulated;
use lang::{Args, Label};
use placement::Placed;
use provider::RunTag;
use runtime::SimulationHost;
use runtime::task::Bodies;
use schema::ir::Sha256Digest;
use serde::Serialize;

use super::{Batch, Draw, Profile, Workload, builder, copy, shrink, task};

mod cancel;
mod clients;
mod driver;
mod scene;

const DAY: Duration = Duration::from_hours(24);
const RETENTION: Duration = Duration::from_hours(24 * retention::KEPT_DAYS);
const DRIFT_PPM: [i16; 5] = [-1000, -15, 0, 30, 1500];

fn latest(local: Duration) -> Duration {
    const NOMINAL: u128 = 1_000_000;
    let slowest = NOMINAL
        .checked_add_signed(i128::from(*DRIFT_PPM.iter().min().unwrap()))
        .unwrap();
    Duration::from_nanos_u128((local.as_nanos() * NOMINAL).div_ceil(slowest))
}

type Files = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    hosts: BTreeMap<usize, u64>,
    waves: BTreeMap<usize, u64>,
    planned: u64,
    rejected: u64,
    cancelled: u64,
    cancelled_builds: u64,
    cancel_copies: u64,
    cancel_cuts: u64,
    stopping: u64,
    completed: u64,
    lost: u64,
    reaped: u64,
    abandoned: u64,
    local: u64,
    watchers: u64,
    paused: u64,
    followed: u64,
    follow_cuts: u64,
    live_prefixes: u64,
    live_messages: u64,
    later_waits: u64,
    local_reuse: u64,
    repeated: u64,
    overlaps: BTreeMap<Overlap, u64>,
    old_cache: u64,
    old_records: u64,
    old_sandboxes: u64,
    virtual_days: u64,
    faults: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Overlap {
    BuildAndRun,
    IndependentHosts,
    CopyAndRun,
    ReapAndRun,
    CopyAndReap,
}

#[derive(Debug, Clone, Copy, Serialize)]
enum Disruption {
    Clean,
    Delay,
    Cancel,
    PauseAndCancel,
    LoseBeforeVerdict,
    LoseAfterVerdict,
    Leave,
    Build(builder::Failure),
}

impl Disruption {
    fn draw(draw: &mut Draw) -> Self {
        use builder::Failure::{Cancel, Prepare, Probe, Start};
        let cases = [
            Self::Clean,
            Self::Delay,
            Self::Cancel,
            Self::PauseAndCancel,
            Self::LoseBeforeVerdict,
            Self::LoseAfterVerdict,
            Self::Leave,
            Self::Build(Prepare),
            Self::Build(Probe),
            Self::Build(Start),
            Self::Build(Cancel),
        ];
        cases[draw.below(cases.len())]
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
enum Access {
    Local,
    Controller(usize),
}

struct Spec {
    run: RunTag,
    host: usize,
    arrival: Duration,
    agents: usize,
    jobs: NonZeroUsize,
    seed: u64,
    fault: Disruption,
    access: Access,
    variant: usize,
    reap_after: Duration,
    pause: Duration,
}

struct Machine {
    width: NonZeroUsize,
    duration: Duration,
    chunk: NonZeroUsize,
    epoch: Duration,
    drift: i16,
}

fn seconds(draw: &mut Draw, count: usize) -> Duration {
    Duration::from_secs((1 + draw.below(count)) as u64)
}

fn width(draw: &mut Draw) -> NonZeroUsize {
    NonZeroUsize::new(1 + draw.below(3)).unwrap()
}

impl Machine {
    fn draw(draw: &mut Draw) -> Self {
        let fragments = [31, 127, 1024, 65536];
        Self {
            width: width(draw),
            duration: Duration::from_millis(10 + draw.below(100) as u64),
            chunk: NonZeroUsize::new(fragments[draw.below(fragments.len())]).unwrap(),
            epoch: Duration::from_hours(24 * draw.below(240) as u64),
            drift: DRIFT_PPM[draw.below(DRIFT_PPM.len())],
        }
    }
}

fn generate(seed: u64, draw: &mut Draw, hosts: usize, batch: &mut Batch) -> Vec<Spec> {
    let mut entries = Vec::new();
    let waves = 1 + draw.below(4);
    *batch.installation.waves.entry(waves).or_default() += 1;
    let mut start = Duration::ZERO;
    let fault_rate = draw.below(101);
    for wave in 0..waves {
        if wave > 0 {
            start += Duration::from_hours(24 * (100 + draw.below(150)) as u64);
        }
        let count = if wave == 0 { hosts } else { 1 } + draw.below(4);
        let mut arrival = start;
        for position in 0..count {
            if position > 0 {
                arrival += Duration::from_millis(draw.below(200) as u64);
            }
            let host = if wave == 0 && position < hosts {
                position
            } else {
                draw.below(hosts)
            };
            let index = entries.len();
            // Keep a healthy run in each wave. It also checks cache reuse after an idle spell.
            let fault = if position == 0 {
                Disruption::Delay
            } else if draw.below(100) < fault_rate {
                Disruption::draw(draw)
            } else {
                Disruption::Clean
            };
            let variant = match (position, fault) {
                (_, Disruption::Build(_)) => index,
                (0, _) => 0,
                _ => draw.below(index + 1),
            };
            let access = match draw.below(5) {
                0 => Access::Local,
                clients => Access::Controller(clients),
            };
            let reap_after = match draw.below(4) {
                0 => Duration::from_millis(20 + draw.below(200) as u64),
                1 => seconds(draw, 3),
                2 => seconds(draw, 120),
                _ => RETENTION + DAY,
            };
            let pause = seconds(draw, 3);
            let run = RunTag::try_from(format!("job-{index}")).unwrap();
            entries.push(Spec {
                run,
                host,
                arrival,
                agents: width(draw).get(),
                jobs: width(draw),
                seed: seed.wrapping_add(index as u64),
                fault,
                access,
                variant,
                reap_after,
                pause,
            });
        }
    }
    entries
}

struct Input {
    spec: Spec,
    sources: runtime::task::Sources,
    args: Args,
}

struct Build {
    workflow: Placed,
    plan: lang::Plan,
}

fn load(entries: Vec<Spec>, batch: &mut Batch) -> (Vec<Input>, Vec<Build>) {
    let entry = Label::parse("//task.star").unwrap();
    entries
        .into_iter()
        .map(|spec| {
            let work = Workload {
                profile: Profile::Hello,
                agents: spec.agents,
                missing_workspace: false,
                limit: 1024,
                deadline: 300,
                grace: 30,
            };
            let args = Args::parse([format!("variant=v{}", spec.variant).as_str()]).unwrap();
            let task = work.place(&entry, &args, task::Offer::local());
            batch.record(
                "queued workflow",
                (
                    spec.run.as_str(),
                    spec.host,
                    spec.arrival,
                    spec.jobs,
                    spec.access,
                    spec.fault,
                    spec.pause,
                    spec.reap_after,
                    spec.variant,
                    task.sources.texts(),
                ),
            );
            batch.installation.planned += 1;
            *batch
                .installation
                .faults
                .entry(format!("{:?}", spec.fault))
                .or_default() += 1;
            let build = Build {
                workflow: task.workflow,
                plan: task.plan,
            };
            let input = Input {
                spec,
                sources: task.sources,
                args,
            };
            (input, build)
        })
        .unzip()
}

enum Phase<'w> {
    Queued(Box<Build>),
    Building(Box<runtime::build::Driver<builder::Client<'w>>>),
    Rejected,
    Started(driver::Started),
}

struct Job<'w> {
    spec: &'w Spec,
    bodies: &'w Bodies<'w>,
    phase: Phase<'w>,
    clients: clients::Audience,
    log: Vec<u8>,
}

struct Scene<'w> {
    jobs: Vec<Job<'w>>,
    order: Vec<usize>,
    builders: &'w [builder::Builder],
    published: Vec<BTreeMap<Sha256Digest, Duration>>,
    overlaps: BTreeSet<Overlap>,
    slots: std::slice::IterMut<'w, Option<Placed>>,
}

pub(super) fn run(seed: u64, batch: &mut Batch, choices: Option<&[u8]>) {
    let mut draw = Draw::new(seed, choices);
    let machines: Vec<_> = (0..=draw.below(4))
        .map(|_| Machine::draw(&mut draw))
        .collect();
    let specs = generate(seed, &mut draw, machines.len(), batch);
    shrink::context(
        specs
            .iter()
            .filter_map(|s| (!matches!(s.fault, Disruption::Clean)).then_some(s.fault))
            .collect::<Vec<_>>(),
    );
    let (inputs, builds) = load(specs, batch);
    let mut slots = vec![None; inputs.len()];
    let local: Vec<_> = machines
        .iter()
        .map(|m| Simulated::new(Daemon::new(m.chunk)))
        .collect();
    let builders = builders(&machines, &inputs);
    *batch.installation.hosts.entry(machines.len()).or_default() += 1;
    let providers = local.iter().map(|p| task::single(p)).collect::<Vec<_>>();
    let hosts = providers
        .iter()
        .zip(&machines)
        .map(|(providers, machine)| SimulationHost {
            providers,
            epoch: machine.epoch,
            drift_ppm: machine.drift,
        })
        .collect::<Vec<_>>();
    let bodies: Vec<_> = inputs
        .iter()
        .map(|input| Bodies::new(&input.sources, &input.args).unwrap())
        .collect();
    let jobs = inputs
        .iter()
        .zip(builds)
        .zip(&bodies)
        .map(|((input, build), bodies)| {
            let spec = &input.spec;
            Job {
                spec,
                bodies,
                phase: Phase::Queued(Box::new(build)),
                clients: clients::Audience::new(spec, batch),
                log: Vec::new(),
            }
        })
        .collect();
    let mut scene = Scene {
        jobs,
        builders: &builders,
        published: vec![BTreeMap::new(); machines.len()],
        overlaps: BTreeSet::new(),
        order: Vec::new(),
        slots: slots.iter_mut(),
    };
    runtime::simulate_hosts(&hosts, inputs.len(), |turn, ready| {
        scene.poll(turn, ready, batch)
    })
    .unwrap();
    scene.check(&local, batch);
    drop(scene);
    for builder in builders {
        builder.finish();
    }
}

fn builders(machines: &[Machine], inputs: &[Input]) -> Vec<builder::Builder> {
    machines
        .iter()
        .enumerate()
        .map(|(host, machine)| {
            let failures = inputs
                .iter()
                .enumerate()
                .filter_map(|(index, input)| match input.spec.fault {
                    Disruption::Build(failure) if input.spec.host == host => Some((index, failure)),
                    _ => None,
                })
                .collect();
            builder::Builder::new(machine.width, machine.duration, failures)
        })
        .collect()
}
