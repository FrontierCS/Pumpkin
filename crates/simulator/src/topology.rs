//! Generate the grant graph before writing task source. The graph also
//! gives the expected caller, target, bytes and limits of each invocation.

use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use containerd::simulation::Daemon;
use containerd_provider::Simulated;
use lang::Args;
use runtime::{Schedule, Simulation, SimulationScript};
use schema::ir::Name;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::{Batch, cloud, task};

mod check;
mod source;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    runs: u64,
    agents: BTreeMap<usize, u64>,
    targets: BTreeMap<usize, u64>,
    platforms: BTreeMap<Platform, u64>,
    outputs: BTreeMap<Output, u64>,
    images: u64,
    merges: u64,
    parallel_builds: u64,
    callers: BTreeMap<usize, u64>,
    per_call: u64,
    shared: u64,
    revisited: u64,
    busy: u64,
    agent_leases: u64,
    body_leases: u64,
    companions: u64,
    copies: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Containerd,
    Modal,
    Mixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Output {
    Absent,
    Empty,
    Save,
    Finish,
    SaveFinish,
    Submit,
}

struct Graph {
    platform: Platform,
    agents: Vec<Agent>,
    targets: Vec<Target>,
    runners: Vec<Runner>,
}

struct Agent {
    output: Output,
    grants: Vec<Grant>,
    lease: Option<usize>,
}

struct Grant {
    target: usize,
    calls: usize,
}

struct Target {
    shared: bool,
    lease: Option<usize>,
}

struct Runner {
    companions: usize,
    select: usize,
}

impl Runner {
    fn member(&self) -> String {
        match self.select {
            0 => "main".into(),
            n => format!("peer-{n}"),
        }
    }
}

struct Draw(u64);

impl Draw {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::from(self.0.to_be_bytes()[0]) % bound
    }

    fn runner(&mut self, platform: Platform) -> Runner {
        let companions = match platform {
            Platform::Containerd => 0,
            _ => self.below(4),
        };
        Runner {
            companions,
            select: self.below(companions + 1),
        }
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in 1..items.len() {
            items.swap(i, self.below(i + 1));
        }
    }
}

impl Graph {
    fn draw(draw: &mut Draw) -> Self {
        use Output::{Absent, Empty, Finish, Save, SaveFinish, Submit};
        let platform = [Platform::Containerd, Platform::Modal, Platform::Mixed][draw.below(3)];
        let mut agents: Vec<_> = (0..=draw.below(5))
            .map(|_| Agent {
                output: [Absent, Empty, Save, Finish, SaveFinish, Submit][draw.below(6)],
                grants: Vec::new(),
                lease: None,
            })
            .collect();
        let mut runners = Vec::new();
        for agent in &mut agents {
            if draw.below(3) == 0 {
                let lease = draw.below(runners.len() + 1);
                if lease == runners.len() {
                    runners.push(draw.runner(platform));
                }
                agent.lease = Some(lease);
            }
        }
        let targets: Vec<_> = (0..draw.below(5))
            .map(|_| Target {
                shared: draw.below(2) == 0,
                lease: (draw.below(3) == 0).then(|| {
                    runners.push(draw.runner(platform));
                    runners.len() - 1
                }),
            })
            .collect();
        // At most ten agent and session slots, plus two per grant (a
        // target and its runner), fit the local 24-core peer in any order.
        let mut grants = 7;
        let mut callers: Vec<_> = (0..agents.len()).collect();
        for (target, model) in targets.iter().enumerate() {
            draw.shuffle(&mut callers);
            let available = grants - (targets.len() - target - 1);
            let count = 1 + draw.below(available.min(agents.len() + usize::from(model.shared)));
            grants -= count;
            for &index in callers.iter().cycle().take(count) {
                agents[index].grants.push(Grant {
                    target,
                    calls: 1 + draw.below(2),
                });
            }
        }
        for agent in &mut agents {
            draw.shuffle(&mut agent.grants);
        }
        Self {
            platform,
            agents,
            targets,
            runners,
        }
    }

    fn offers(&self) -> BTreeMap<Name, task::Offer> {
        let mut offers = task::Offer::local();
        match self.platform {
            Platform::Containerd => {}
            Platform::Modal => return cloud::MODAL.offer().alone(),
            Platform::Mixed => {
                for local in offers.values_mut() {
                    for class in local.classes.values_mut() {
                        class.offers.memory_bytes = NonZeroU64::new(1 << 30).unwrap();
                    }
                }
                offers.insert(Name::from_static("modal"), cloud::MODAL.offer());
            }
        }
        offers
    }

    fn simulate(&self, seed: u64, task: &task::Task, args: &Args, batch: &mut Batch) -> Simulation {
        let bodies = runtime::task::Bodies::new(&task.sources, args).unwrap();
        let source::Inputs { outputs, agents } = self.script(task);
        let execute = |providers: &provider::simulation::Providers<'_>| {
            runtime::simulate(
                &task.placed,
                &bodies,
                providers,
                Schedule {
                    seed,
                    fault: None,
                    reap: None,
                },
                outputs,
                SimulationScript::Work {
                    agents,
                    wait: Duration::from_mins(2),
                },
            )
            .unwrap()
        };
        let local = Simulated::new(Daemon::new(NonZeroUsize::new(37).unwrap()));
        let report = match self.platform {
            Platform::Containerd => execute(&task::single(&local)),
            Platform::Modal => cloud::on_modal(task, local.daemon.clock.clone(), batch, |modal| {
                execute(&task::single(modal))
            }),
            Platform::Mixed => cloud::on_modal(task, local.daemon.clock.clone(), batch, |modal| {
                let mut providers = task::single(&local);
                providers.insert(Name::from_static("modal"), modal);
                execute(&providers)
            }),
        };
        let inventory = local.daemon.inventory();
        assert!(inventory.tasks.is_empty() && inventory.containers.is_empty());
        assert!(inventory.leases.is_empty() && inventory.snapshots.is_empty());
        report
    }
}

pub(super) fn run(seed: u64, batch: &mut Batch) {
    let bits = Sha256::digest(seed.to_be_bytes());
    let mut draw = Draw(u64::from_be_bytes(bits[..8].try_into().unwrap()));
    let graph = Graph::draw(&mut draw);
    let args = Args::parse([]).unwrap();
    let task = graph.build(&mut draw, &args, batch);
    let report = graph.simulate(seed, &task, &args, batch);
    graph.check(&task, &report, &mut batch.topology);
    batch.additional_run(Duration::ZERO, &report);
}
