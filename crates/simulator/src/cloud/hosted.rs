//! Simulation-only Runpod and Daytona peers. See docs/dev/testing.md for adapter assumptions.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::time::Duration;

use Case::{
    DaytonaFirst, HostedDriverLoss, LostLaunches, LostTermination, LostTerminationReply,
    PendingDaytona, RejectedPreview, RemappedPort, RunpodFirst,
};
use lang::Args;
use placement::{Classes, Policy};
use provider::command::{Cause, Command, Failure};
use provider::simulation::{Backend, Peer, Reply, TunnelPeer};
use provider::{ImageRef, RunTag, SandboxId, SandboxdRef, Simulated};
use runtime::{
    Observation, Schedule, Simulation, SimulationFault, SimulationRun, SimulationScript,
};
use schema::ir::{Image, Name};
use schema::sandbox::{Endpoint, RegistrationGrant};
use schema::workflow::{Class, Offers};
use serde::{Deserialize, Serialize};
use serde_json::json;
use stdx::time::Virtual;

use self::jobs::{Call, Release, Request};
use super::{Batch, mixed, observed_at};
use crate::{record, task};

mod jobs;

const RUNPOD: Name = Name::from_static("runpod");
const DAYTONA: Name = Name::from_static("daytona");
const TICK: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Platform {
    Runpod,
    Daytona,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    RunpodFirst,
    DaytonaFirst,
    LostLaunches,
    PendingDaytona,
    LostTermination,
    LostTerminationReply,
    HostedDriverLoss,
    RemappedPort,
    RejectedPreview,
}

fn offer(platform: Platform) -> task::Offer {
    let gib = match platform {
        Platform::Runpod => 64,
        Platform::Daytona => 32,
    };
    let class = Class {
        offers: Offers {
            cpu_millis: NonZeroU64::new(8000).unwrap(),
            memory_bytes: NonZeroU64::new(gib << 30).unwrap(),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: false,
            assets: false,
        },
        startup_seconds: NonZeroU64::new(10).unwrap(),
        usd_per_hour: None,
    };
    let policy = Policy {
        classes: Classes::Fixed("the simulation offers one CPU class"),
        resources: match platform {
            Platform::Runpod => None,
            Platform::Daytona => Some(|resources, _| {
                if resources.memory_bytes.mib() < 512 {
                    Err("Daytona memory guarantees start at 512 MiB")
                } else if resources.cpu_millis.get().is_multiple_of(500) {
                    Ok(())
                } else {
                    Err("Daytona CPU limits require half cores")
                }
            }),
        },
        companions: None,
        asset_path: None,
    };
    task::Offer {
        classes: BTreeMap::from([(Name::from_static("cpu"), class)]),
        policy,
        capacity: None,
    }
}

#[derive(Serialize, Deserialize)]
enum Route {
    Tcp(u16),
    Preview(String),
}

impl Route {
    // Stand-ins for authenticated TCP and a private WebSocket preview.
    fn endpoint(&self) -> Endpoint {
        match self {
            Self::Tcp(port) => Endpoint::new("tcp.runpod.test".into(), *port),
            Self::Preview(id) => Endpoint::new(format!("{id}.daytona.test"), 443),
        }
        .unwrap()
    }
}

struct Region<'a> {
    platform: Platform,
    case: Case,
    task: &'a task::Task,
    clock: Virtual,
    state: RefCell<State>,
}

#[derive(Default, Serialize)]
struct State {
    resources: BTreeMap<String, Resource>,
    misses: u32,
    matches: u32,
    unconfirmed: Vec<Unconfirmed>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
enum Unconfirmed {
    Pending,
    Lost(Duration),
    Missing(Duration),
}

#[derive(Serialize)]
struct Resource {
    run: String,
    name: Name,
    hard_end: Duration,
    #[serde(skip)]
    grant: RegistrationGrant,
    status: Status,
}

#[derive(Serialize)]
enum Status {
    Starting,
    Ready(Route),
    Deleting { at: Duration },
}

impl State {
    fn lose_termination(&mut self, now: Duration, delay: Duration) -> Reply {
        self.unconfirmed.push(Unconfirmed::Lost(now + delay));
        lost(delay)
    }

    fn listed(&self, run: &str, now: Duration) -> impl Iterator<Item = (&String, &Resource)> {
        self.resources.iter().filter(move |(_, r)| {
            r.run == run && !matches!(r.status, Status::Deleting { at } if now >= at)
        })
    }
}

impl Simulated for Region<'_> {
    fn backend(&self) -> Backend<'_> {
        Backend::Tunnel {
            service: &self.platform,
            peer: self,
        }
    }

    fn clock(&self) -> Virtual {
        self.clock.clone()
    }
}

impl Peer for Region<'_> {
    fn publish_image(&self, image: &Image) -> Result<ImageRef, String> {
        self.task.store.verify(image, None)?;
        Ok(image.as_str().to_owned().into())
    }

    fn sandboxd(&self) -> SandboxdRef {
        "/bin/sandboxd".to_owned().into()
    }

    fn execute(&self, _: Duration, command: &Command) -> Reply {
        let Request { run, call } =
            serde_json::from_slice(command.input.as_deref().unwrap()).unwrap();
        let now = self.clock.now();
        let state = &mut *self.state.borrow_mut();
        match call {
            Call::Create {
                name,
                role,
                image,
                limits,
                grant,
                hard_end,
            } => {
                let expected = super::role(self.task.placed.workflow(), role.as_str());
                assert_eq!(image, expected.image.as_str());
                assert_eq!(
                    schema::ir::Resources::from(limits),
                    expected.needs.resources()
                );
                assert!(hard_end > now);
                assert!(
                    state
                        .resources
                        .values()
                        .all(|r| r.run != run || r.name != name)
                );
                let id = format!("sandbox-{}", state.resources.len());
                let first = state.resources.is_empty();
                state.resources.insert(
                    id.clone(),
                    Resource {
                        run,
                        name,
                        hard_end,
                        grant: RegistrationGrant::try_from(grant).unwrap(),
                        status: Status::Starting,
                    },
                );
                if first && self.case == LostLaunches {
                    return lost(TICK);
                }
                reply(TICK, id)
            }
            Call::Connect(id) => self.connect(state, &run, id),
            Call::Inventory => {
                let mut listed = state.listed(&run, now);
                if self.case == LostLaunches && state.misses == 0 {
                    assert!(listed.next().is_some());
                    reply(TICK, json!([]))
                } else {
                    reply(TICK, listed.map(|(id, _)| id).collect::<Vec<_>>())
                }
            }
            Call::Locate(name) => self.locate(state, &run, &name, now),
            Call::Delete(id) => self.delete(state, &run, &id, now),
            Call::WaitDeleted(id) => self.wait(state, &run, &id, now),
        }
    }
}

fn reply(delay: Duration, answer: impl Serialize) -> Reply {
    Reply {
        delay,
        output: Ok(serde_json::to_vec(&answer).unwrap()),
    }
}

fn lost(delay: Duration) -> Reply {
    Reply {
        delay,
        output: Err(Failure {
            cause: Cause::Unwatched,
            message: "lost provider reply".into(),
        }),
    }
}

impl Region<'_> {
    fn connect(&self, state: &mut State, run: &str, id: String) -> Reply {
        let delay = if self.case == HostedDriverLoss {
            Duration::from_millis(25)
        } else {
            TICK
        };
        let count = state.resources.len();
        let r = state.resources.get_mut(&id).unwrap();
        assert_eq!(r.run, run);
        assert!(matches!(r.status, Status::Starting));
        let route = match self.platform {
            Platform::Runpod => Route::Tcp(12000 + u16::try_from(count).unwrap()),
            Platform::Daytona => Route::Preview(id),
        };
        let response = reply(delay, &route);
        r.status = match route {
            Route::Tcp(port) if self.case == RemappedPort && count == 1 => {
                Status::Ready(Route::Tcp(port + 1))
            }
            _ => Status::Ready(route),
        };
        response
    }

    fn locate(&self, state: &mut State, run: &str, name: &Name, now: Duration) -> Reply {
        if self.case == HostedDriverLoss {
            assert!(
                state
                    .listed("second", now)
                    .any(|(_, r)| r.name == *name && r.run != run)
            );
        }
        let ids = state
            .listed(run, now)
            .filter(|(_, r)| r.name == *name)
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 1);
        if state.misses == 0 {
            state.misses += 1;
            reply(TICK, json!([]))
        } else {
            let response = reply(TICK, ids);
            state.matches += 1;
            response
        }
    }

    fn delete(&self, state: &mut State, run: &str, id: &str, now: Duration) -> Reply {
        let r = state.resources.get_mut(id).unwrap();
        assert_eq!(r.run, run);
        let effect = match (self.platform, self.case) {
            (Platform::Runpod, DaytonaFirst)
            | (Platform::Daytona, RunpodFirst | PendingDaytona) => Duration::from_millis(100),
            _ => 2 * TICK,
        };
        match self.platform {
            Platform::Runpod => {
                if let Status::Deleting { at } = r.status {
                    assert!(now >= at);
                    state.unconfirmed.push(Unconfirmed::Missing(now));
                    return reply(TICK, Release::Missing);
                }
                if self.case == LostTermination && state.unconfirmed.is_empty() {
                    return state.lose_termination(now, TICK);
                }
                r.status = Status::Deleting { at: now + effect };
                if self.case == LostTerminationReply {
                    return state.lose_termination(now, effect + TICK);
                }
                reply(effect + TICK, Release::Deleted)
            }
            Platform::Daytona => {
                // The helper checks the current status by ID before sending a DELETE.
                if matches!(r.status, Status::Deleting { .. }) {
                    return self.wait(state, run, id, now);
                }
                r.status = Status::Deleting { at: now + effect };
                reply(TICK, Release::Accepted)
            }
        }
    }

    fn wait(&self, state: &mut State, run: &str, id: &str, now: Duration) -> Reply {
        let r = &state.resources[id];
        assert_eq!(r.run, run);
        assert!(self.platform == Platform::Daytona);
        let Status::Deleting { at } = r.status else {
            unreachable!("only an accepted deletion can be polled")
        };
        if self.case == PendingDaytona && state.unconfirmed.is_empty() {
            assert!(now < at);
            state.unconfirmed.push(Unconfirmed::Pending);
            reply(TICK, Release::Unconfirmed)
        } else {
            reply(at.saturating_sub(now) + TICK, Release::Deleted)
        }
    }
}

impl TunnelPeer for Region<'_> {
    fn admit(
        &self,
        id: &SandboxId,
        endpoint: &Endpoint,
        grant: &RegistrationGrant,
    ) -> Result<(), String> {
        let state = self.state.borrow();
        let r = &state.resources[id.as_str()];
        let Status::Ready(route) = &r.status else {
            return Err("sandbox not ready".into());
        };
        if &route.endpoint() != endpoint {
            return Err("TCP port changed".into());
        }
        if matches!(route, Route::Preview(_))
            && self.case == RejectedPreview
            && state.resources.len() == 1
        {
            return Err("preview refused".into());
        }
        assert_eq!(&r.grant, grant);
        assert!(self.clock.now() < r.hard_end);
        Ok(())
    }
}

pub(crate) fn run(seed: u64, batch: &mut Batch) {
    let case = match seed / 16 % 8 {
        0 => RunpodFirst,
        1 => DaytonaFirst,
        2 => LostLaunches,
        3 => PendingDaytona,
        4 if seed / 128 % 2 == 1 => LostTerminationReply,
        4 => LostTermination,
        5 => HostedDriverLoss,
        6 => RemappedPort,
        _ => RejectedPreview,
    };
    let args = Args::parse(["mixed=true", "leased=true"]).unwrap();
    let task = mixed::prepare(
        seed,
        &args,
        [
            (RUNPOD, offer(Platform::Runpod)),
            (DAYTONA, offer(Platform::Daytona)),
        ],
    );
    let clock = Virtual::default();
    let region = |platform| Region {
        platform,
        case,
        task: &task,
        clock: clock.clone(),
        state: RefCell::default(),
    };
    let runpod = region(Platform::Runpod);
    let vm = region(Platform::Daytona);
    let second_start = decision::lasts(&task.placed) + Duration::from_secs(1);
    let reports = drive(seed, &args, second_start, &runpod, &vm);
    let runpod = runpod.state.into_inner();
    let vm = vm.state.into_inner();
    batch.record("hosted", (seed, &runpod, &vm));
    for state in [&runpod, &vm] {
        let lookup = u32::from(matches!(case, LostLaunches | HostedDriverLoss));
        assert_eq!((state.misses, state.matches), (lookup, lookup));
    }
    if case == PendingDaytona {
        assert_eq!(vm.unconfirmed, [Unconfirmed::Pending]);
    } else {
        assert_eq!(vm.unconfirmed, []);
    }
    let first = reports[0].as_ref().unwrap();
    check(first, &runpod, &vm, "first", Duration::ZERO, case);
    batch.additional_run(Duration::ZERO, first);
    if case == HostedDriverLoss {
        let second = reports[1].as_ref().unwrap();
        check(second, &runpod, &vm, "second", second_start, case);
        let reaped = observed_at(first, &Observation::Reaped);
        assert!(second_start + observed_at(second, &Observation::Checkpoint(0)) < reaped);
        assert!(reaped < second_start + observed_at(second, &Observation::Published));
        batch.additional_run(second_start, second);
    }
    *batch
        .mixed_providers
        .entry(format!("{case:?}"))
        .or_default() += 1;
}

fn drive(
    seed: u64,
    args: &Args,
    second_start: Duration,
    runpod: &Region<'_>,
    vm: &Region<'_>,
) -> Vec<Result<Simulation, runtime::Stopped>> {
    let task = runpod.task;
    let case = runpod.case;
    let providers = BTreeMap::from([(RUNPOD, runpod as &dyn Simulated), (DAYTONA, vm)]);
    let bodies = runtime::task::Bodies::new(&task.sources, args).unwrap();
    let workflow = |tag: &str, start, fault| SimulationRun {
        run: RunTag::try_from(tag.to_owned()).unwrap(),
        start,
        reap_after: second_start + TICK,
        placed: &task.placed,
        bodies: &bodies,
        schedule: Schedule {
            seed,
            fault,
            reap: None,
        },
        outputs: mixed::outputs(),
        script: SimulationScript::Paced(Duration::from_millis(20)),
    };
    let crash = case == HostedDriverLoss;
    let fault = crash.then_some(SimulationFault::CrashAfterDispatch(2));
    let mut runs = vec![workflow("first", Duration::ZERO, fault)];
    if crash {
        runs.push(workflow("second", second_start, None));
    }
    runtime::simulate_schedule(&providers, runs.len(), |now, ready| {
        if now.is_zero() {
            ready.append(&mut runs);
            return matches!(case, RunpodFirst | DaytonaFirst).then_some(Duration::from_millis(50));
        }
        let (early, late) = if case == RunpodFirst {
            (runpod, vm)
        } else {
            (vm, runpod)
        };
        assert_eq!(early.state.borrow().listed("first", now).count(), 0);
        let state = late.state.borrow();
        let mut held = state.listed("first", now);
        let (_, resource) = held.next().unwrap();
        assert!(matches!(resource.status, Status::Deleting { at } if at > now));
        assert!(held.next().is_none());
        None
    })
    .unwrap()
}

fn check_termination(
    case: Case,
    runpod: &State,
    report: &Simulation,
    inventory: &ownership::Snapshot,
) {
    if !matches!(case, LostTermination | LostTerminationReply) {
        assert_eq!(runpod.unconfirmed, []);
        return;
    }
    let solver = &inventory.slots["agents/solver"];
    let (_, id) = record::assigned(solver);
    let Status::Deleting { at } = runpod.resources[id].status else {
        unreachable!("both histories end with the sandbox gone")
    };
    match (case, runpod.unconfirmed.as_slice()) {
        (LostTermination, [Unconfirmed::Lost(lost)]) => {
            assert!(*lost < at && at < observed_at(report, &Observation::Deleted(0)));
        }
        (LostTerminationReply, [Unconfirmed::Lost(lost), Unconfirmed::Missing(retry)]) => {
            assert!(at < *lost && lost <= retry);
            assert_eq!(report.live, BTreeSet::from([0]));
            assert_eq!(report.deleted, [1]);
            assert!(matches!(
                solver,
                ownership::Receipt::Created {
                    delete: Some(ownership::Deletion::Failed),
                    ..
                }
            ));
            assert_eq!(inventory.slots["agents/alternate"].deleted(), Some(true));
        }
        _ => unreachable!(
            "unexpected termination history for {case:?}: {:?}",
            runpod.unconfirmed
        ),
    }
}

fn check(report: &Simulation, runpod: &State, vm: &State, run: &str, start: Duration, case: Case) {
    let inventory = record::inventory(&report.files, run);
    check_termination(case, runpod, report, &inventory);
    let confirmed = case != LostTerminationReply;
    let released = record::released(report, &inventory);
    assert_eq!(released, confirmed, "{:?}", report.outcome);
    let judge = report.trace.iter().find_map(|(at, event)| {
        matches!(event, Observation::Create { id: 2, .. }).then_some(start + *at)
    });
    let mut launches = 0;
    for (provider, state) in [(RUNPOD, runpod), (DAYTONA, vm)] {
        for (id, r) in &state.resources {
            if r.run != run {
                continue;
            }
            launches += 1;
            assert_eq!(
                record::assigned(&inventory.slots[mixed::slot(&r.name)]),
                (&provider, id.as_str())
            );
            let Status::Deleting { at } = r.status else {
                unreachable!("resource {id} leaked")
            };
            assert!(at <= start + report.trace.last().unwrap().0);
            if case == HostedDriverLoss && start.is_zero() {
                assert!(at > r.hard_end);
            }
            if let Some(judge) = judge
                && matches!(r.name.as_str(), "agent-0" | "agent-1")
            {
                let event = if case == LostLaunches {
                    Observation::Reclaimed {
                        provider: provider.clone(),
                        id: id.clone(),
                    }
                } else {
                    Observation::Deleted(u64::from(provider == DAYTONA))
                };
                let receipt = start + observed_at(report, &event);
                assert!(
                    at < receipt && receipt <= judge,
                    "judge needs confirmed release"
                );
            }
        }
    }
    assert_eq!(launches, inventory.slots.len());
    assert_eq!(record::settled(&report.files, run, || inventory), confirmed);
    if matches!(
        case,
        PendingDaytona | LostTermination | LostTerminationReply
    ) || case == HostedDriverLoss && start.is_zero()
    {
        assert_eq!(launches, 2);
        assert!(
            report.outcome.is_err() && judge.is_none(),
            "{:?}",
            report.outcome
        );
        assert!(
            !report
                .events
                .iter()
                .any(|(_, event, _)| matches!(event, decision::Event::CallStarted { .. }))
        );
        return;
    }
    assert!(judge.is_some());
    judged(report, case, launches);
}

fn judged(report: &Simulation, case: Case, launches: usize) {
    let outcome = report.outcome.as_ref().unwrap();
    let scores = outcome.result.as_ref().unwrap().values();
    let mut expected = 3;
    for (i, agent) in outcome.agents.iter().enumerate() {
        let failure = match (case, i) {
            (LostLaunches, _) => Some("lost provider reply"),
            (RejectedPreview, 1) => Some("preview refused"),
            (RemappedPort, 0) => Some("TCP port changed"),
            _ => None,
        };
        if let Some(reason) = failure {
            assert!(
                matches!(&agent.work_end, decision::WorkEnd::AgentFailed(why) if why.contains(reason)),
                "{agent:?}"
            );
            assert_eq!(scores[i].1, json!(null));
        } else {
            expected += 1;
            assert!(agent.output.as_ref().unwrap().finalized);
            assert_eq!(scores[i].1, json!(2 - i));
        }
    }
    assert_eq!(launches, expected);
    if matches!(case, RunpodFirst | DaytonaFirst) {
        let deleted = |i| observed_at(report, &Observation::Deleted(i));
        let (early, late) = if case == RunpodFirst { (0, 1) } else { (1, 0) };
        assert!(deleted(early) < deleted(late));
    }
}
