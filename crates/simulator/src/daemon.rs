//! Faults and independent resource accounting at the simulated daemon.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use containerd::simulation::{Daemon, Fault, Inventory, Rpc};
use containerd_provider::Simulated;
use provider::{RunTag, Sweep};
use runtime::{Observation, Simulation, SimulationFault, Stopped};
use schema::ir::Name;

use super::{Batch, Case, record};

fn assert_clean(inventory: &Inventory) {
    assert!(inventory.containers.is_empty());
    assert!(inventory.snapshots.is_empty());
    assert!(inventory.tasks.is_empty());
    assert!(inventory.logs.is_empty());
    assert!(inventory.leases.is_empty());
    assert!(inventory.pins.is_empty());
}

fn check_leases(state: &Inventory, runners: usize) {
    for lease in 0..runners {
        let live = state.live_at_lease[&format!("simulation.lease-{lease}")];
        assert!(live > 0, "the judge must still hold its sandbox");
        assert_eq!(live, state.live_at_lease["simulation.lease-0"]);
    }
}

const JUDGE: &str = "simulation.job-0";
const START: [Rpc; 7] = [
    Rpc::CreateLease,
    Rpc::Prepare,
    Rpc::CreateContainer,
    Rpc::DeleteLease,
    Rpc::CreateTask,
    Rpc::UpdateContainer,
    Rpc::StartTask,
];
const DELETE: [Rpc; 11] = [
    Rpc::GetContainer,
    Rpc::GetTask,
    Rpc::KillTask,
    Rpc::WaitTask,
    Rpc::DeleteTask,
    Rpc::ListLeases,
    Rpc::Stat,
    Rpc::RemoveSnapshot,
    Rpc::DeleteContainer,
    Rpc::ListSnapshots,
    Rpc::ListContainers,
];

#[derive(Clone, Copy, Debug)]
pub(super) enum Scenario {
    Clean,
    FailedStart(Fault),
    FinalDelete,
    Stop(Fault, Cleanup),
}

enum Stop {
    Setup,
    BeforeDispatch,
    Work,
    Judge,
}

impl Stop {
    fn at(fault: Option<SimulationFault>) -> Option<Self> {
        use SimulationFault::{
            Append, CrashAfterCheckpoint, CrashAfterReply, InterruptAppend, InterruptModel,
            InterruptTransfer, LoseAppendReply, LoseLinkedVerdict, Payload, Publish, Sync,
        };
        match fault? {
            SimulationFault::InterruptAsset => Some(Self::Setup),
            CrashAfterCheckpoint => Some(Self::BeforeDispatch),
            Payload | Append | LoseAppendReply | InterruptAppend | InterruptModel | Sync
            | CrashAfterReply => Some(Self::Work),
            Publish | LoseLinkedVerdict | InterruptTransfer => Some(Self::Judge),
            _ => None,
        }
    }

    fn check(self, state: &Inventory, started: usize) {
        if matches!(self, Self::Setup) {
            assert!(state.reached.is_empty());
            assert!(state.live_at_lease.is_empty());
            assert!(state.lifecycle.is_empty());
            return;
        }
        if matches!(self, Self::BeforeDispatch) {
            assert!(!state.reached.contains_key(&Rpc::CreateLease));
            assert_eq!(state.reached[&Rpc::ListLeases], 2);
            return;
        }
        let judge = matches!(self, Self::Judge);
        assert_eq!(state.live_at_lease.contains_key(JUDGE), judge);
        let count = started as u64 + u64::from(judge);
        assert_eq!(state.reached[&Rpc::CreateLease], count);
        assert_eq!(state.reached[&Rpc::DeleteContainer], count);
    }
}

impl Scenario {
    pub(super) fn draw(draw: u8) -> Self {
        use Fault::{After, Before};
        use Rpc::{CreateContainer, CreateLease, CreateTask};
        let cut = |rpc| {
            if draw & 4 == 0 {
                Before(rpc)
            } else {
                After(rpc)
            }
        };
        match draw {
            0..=55 => {
                let fault = cut(START[usize::from(draw / 8)]);
                match fault {
                    Before(CreateLease) => Self::Stop(fault, Cleanup::MissingLease),
                    Before(CreateContainer) => Self::Stop(fault, Cleanup::MissingContainer),
                    Before(CreateTask) => Self::Stop(fault, Cleanup::PendingTask),
                    _ => Self::FailedStart(fault),
                }
            }
            56..=143 => Self::Stop(cut(DELETE[usize::from((draw - 56) / 8)]), Cleanup::Teardown),
            144..=147 => Self::FailedStart(Fault::RejectTask),
            148..=151 => Self::Stop(Fault::DelayedContainer, Cleanup::LateContainer),
            152..=159 => {
                let invisible = NonZeroU32::new(u32::from(draw - 144)).unwrap();
                Self::Stop(Fault::DelayedTask { invisible }, Cleanup::PendingTask)
            }
            160..=171 => Self::FinalDelete,
            _ => Self::Clean,
        }
    }

    pub(super) fn assigned(self) -> bool {
        matches!(self, Self::FailedStart(Fault::ExitAfterStart))
    }

    pub(super) fn delayed(&mut self, draw: u8) -> Option<SimulationFault> {
        if !matches!(self, Self::Clean) {
            return None;
        }
        let delay = match draw {
            128..=143 => std::time::Duration::from_secs(2),
            144..=159 => {
                *self = Self::FailedStart(Fault::ExitAfterStart);
                return None;
            }
            160..=175 => {
                *self = Self::FailedStart(Fault::Before(Rpc::ListContainers));
                std::time::Duration::MAX
            }
            _ => return None,
        };
        Some(SimulationFault::DelayAdmission(delay))
    }

    pub(super) fn model(self, before_judge_delete: usize, chunk: NonZeroUsize) -> Simulated {
        let daemon = Daemon::new(chunk);
        if let Some(fault) = self.fault() {
            let skip = if matches!(self, Self::FinalDelete) {
                before_judge_delete
            } else {
                0
            };
            daemon.arm(fault, skip);
        }
        Simulated::new(daemon)
    }

    pub(super) fn check(
        self,
        model: &Simulated,
        case: &Case,
        report: &Simulation,
        batch: &mut Batch,
    ) -> Option<usize> {
        let agents = case.workload.agents;
        let runners = case.runners;
        let injected = case.fault;
        let state = model.daemon.inventory();
        crate::shrink::context(&state.faulted_id);
        assert_eq!(state.pending_fault(), None, "fault never reached");
        check_leases(&state, runners);
        let failed = self.hit(&state, agents);
        if let Some(index) = failed {
            if self.assigned() {
                let slot = index as u64;
                let reached = |expected| report.trace.iter().any(|(_, event)| *event == expected);
                assert!(reached(Observation::Inspect(slot)));
                assert!(reached(Observation::Console(slot)));
                assert!(!reached(Observation::Accept(slot)));
            }
            *batch.faulted_agents.entry(index).or_default() += 1;
        }
        if let Self::Stop(fault, expected) = self {
            assert!(!state.live_at_lease.contains_key(JUDGE));
            assert_eq!(state.reached[&Rpc::CreateLease], agents as u64);
            drop(state);
            assert!(matches!(report.outcome, Err(Stopped::Failed(_))));
            expected.check(model, fault, case, report, batch);
        } else if let Some(phase) = Stop::at(injected) {
            assert_clean(&state);
            assert!(report.outcome.is_err());
            phase.check(&state, agents + runners);
        } else {
            let judge = case.judge();
            self.resources(
                &state,
                agents + runners + usize::from(case.shared()) + 1,
                judge.job,
            );
            assert!(report.outcome.is_ok());
            if matches!(self, Self::FinalDelete) {
                assert!(matches!(report.cleanup_error, Some(Stopped::Failed(_))));
                batch.final_delete_failed += 1;
            } else {
                assert_eq!(report.cleanup_error, None);
            }
        }
        self.record(&model.daemon.inventory(), batch);
        failed
    }

    fn record(self, state: &Inventory, batch: &mut Batch) {
        let label = match self {
            Self::FinalDelete => "FinalDelete".to_owned(),
            Self::Clean => "none".to_owned(),
            Self::FailedStart(fault) | Self::Stop(fault, _) => format!("{fault:?}"),
        };
        *batch.faults.entry(label).or_default() += 1;
        batch.record(
            "containerd",
            (
                self.fault(),
                &state.reached,
                &state.faulted_id,
                &state.lost_replies,
                &state.live_at_lease,
                &state.published_late,
            ),
        );
        for (rpc, count) in &state.reached {
            *batch.reached.entry(format!("{rpc:?}")).or_default() += count;
        }
    }

    fn resources(self, inventory: &Inventory, sandboxes: usize, job: u64) {
        use Fault::{After, Before};
        if matches!(self, Self::FinalDelete) {
            assert!(inventory.containers.keys().map(String::as_str).eq([JUDGE]));
            assert!(inventory.snapshots.is_empty() && inventory.tasks.is_empty());
            assert!(
                inventory.logs.is_empty()
                    && inventory.leases.is_empty()
                    && inventory.pins.is_empty()
            );
        } else {
            assert_clean(inventory);
        }
        assert_eq!(inventory.live_at_lease[&format!("simulation.job-{job}")], 0);
        let fault = self.fault();
        let mut remaining = sandboxes as u64;
        for rpc in START {
            // The same release and label RPCs also run during reconciliation.
            if !matches!(rpc, Rpc::DeleteLease | Rpc::UpdateContainer) {
                assert_eq!(inventory.reached[&rpc], remaining, "{rpc:?}");
            }
            remaining -= u64::from(
                fault == Some(Before(rpc))
                    || (rpc == Rpc::CreateTask && fault == Some(Fault::RejectTask)),
            );
            match rpc {
                Rpc::CreateContainer => {
                    assert_eq!(inventory.reached[&Rpc::DeleteContainer], remaining);
                    assert_eq!(inventory.reached[&Rpc::DeleteTask], remaining);
                }
                Rpc::StartTask => {
                    remaining -= u64::from(fault == Some(Fault::ExitAfterStart));
                    assert_eq!(inventory.reached[&Rpc::KillTask], remaining);
                    assert_eq!(inventory.reached[&Rpc::WaitTask], remaining);
                }
                _ => {}
            }
            remaining -= u64::from(fault == Some(After(rpc)));
        }
    }

    fn fault(self) -> Option<Fault> {
        match self {
            Self::Clean => None,
            Self::FinalDelete => Some(Fault::Before(Rpc::DeleteContainer)),
            Self::FailedStart(fault) | Self::Stop(fault, _) => Some(fault),
        }
    }

    fn hit(self, state: &Inventory, agents: usize) -> Option<usize> {
        let lost = match self.fault() {
            Some(Fault::After(rpc)) => Some(rpc),
            Some(Fault::DelayedContainer) => Some(Rpc::CreateContainer),
            Some(Fault::DelayedTask { .. }) => Some(Rpc::CreateTask),
            Some(Fault::RejectTask | Fault::ExitAfterStart | Fault::Before(_)) | None => None,
        };
        assert_eq!(state.lost_replies, lost.as_slice());
        if matches!(self, Self::FinalDelete) {
            assert_eq!(state.faulted_id.as_deref(), Some(JUDGE));
            return None;
        }
        let id = state.faulted_id.as_ref();
        match self.fault() {
            None
            | Some(
                Fault::Before(Rpc::ListLeases | Rpc::ListContainers | Rpc::ListSnapshots)
                | Fault::After(Rpc::ListLeases | Rpc::ListContainers | Rpc::ListSnapshots),
            ) => {
                assert!(id.is_none());
                None
            }
            _ => Some(
                (0..agents)
                    .position(|i| *id.unwrap() == format!("simulation.agent-{i}"))
                    .unwrap(),
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cleanup {
    Teardown,
    MissingLease,
    MissingContainer,
    LateContainer,
    PendingTask,
}

impl Cleanup {
    fn check(
        self,
        model: &Simulated,
        fault: Fault,
        case: &Case,
        report: &Simulation,
        batch: &mut Batch,
    ) {
        let agents = case.workload.agents as u64;
        let state = model.daemon.inventory();
        let count = |rpc| state.reached.get(&rpc).copied().unwrap_or(0);
        let created = agents - u64::from(self != Self::Teardown);
        let started = created - cancelled_before_start(&state, fault, case, report);
        assert_eq!(count(Rpc::StartTask), started);
        if self != Self::Teardown {
            assert_eq!(count(Rpc::KillTask), started);
            assert_eq!(count(Rpc::DeleteTask), created);
        }
        match self {
            Self::Teardown => {
                failed_release(&state, report, fault, agents, started);
                batch.cleanup_failed += 1;
            }
            Self::MissingLease => {
                assert_clean(&state);
                assert_eq!(count(Rpc::Prepare), started);
            }
            Self::MissingContainer => {
                let id = state.faulted_id.as_ref().unwrap();
                assert!(
                    state.tasks.is_empty() && state.containers.is_empty() && state.logs.is_empty()
                );
                assert_eq!(state.snapshots.len(), 1);
                assert!(state.snapshots.contains_key(id));
                assert_eq!(state.leases.len(), 1);
                assert!(state.leases.contains_key(id));
                assert_eq!(state.pins.len(), 1);
                assert_eq!(state.pins[id], BTreeSet::from([id.clone()]));
                batch.retained += 1;
            }
            Self::LateContainer => {
                let id = state.faulted_id.as_ref().unwrap();
                assert_eq!(state.published_late, state.faulted_id.as_slice());
                assert_eq!(count(Rpc::DeleteContainer), created);
                assert!(state.containers.keys().eq([id]));
                assert!(state.snapshots.keys().eq([id]));
                assert!(state.leases.keys().eq([id]));
                assert!(state.pins.keys().eq([id]));
                assert!(state.tasks.is_empty() && state.logs.is_empty());
                let snapshot = record::inventory(&report.files, "simulation");
                assert!(snapshot.slots.values().any(|receipt| matches!(receipt,
                    ownership::Receipt::Pending { id: held, .. } if held == id
                )));
                batch.delayed_container += 1;
            }
            Self::PendingTask => {
                drop(state);
                if let Fault::DelayedTask { invisible } = fault {
                    retained(model, Some(invisible));
                    batch.retried_deletions += 1;
                } else {
                    retained(model, None);
                    batch.retained += 1;
                }
            }
        }
    }
}

fn failed_release(state: &Inventory, report: &Simulation, fault: Fault, agents: u64, started: u64) {
    use Rpc::{
        DeleteContainer, DeleteTask, KillTask, ListContainers, ListSnapshots, RemoveSnapshot, Stat,
        WaitTask,
    };

    let (cut, lost) = match fault {
        Fault::Before(rpc) => (rpc, false),
        Fault::After(rpc) => (rpc, true),
        _ => unreachable!("only a failed cleanup RPC can interrupt a release"),
    };
    let through = DELETE.iter().position(|rpc| *rpc == cut).unwrap();
    let attempted = |rpc| DELETE[..=through].contains(&rpc);
    let applied = |rpc| attempted(rpc) && (cut != rpc || lost);
    for rpc in [
        KillTask,
        WaitTask,
        DeleteTask,
        Stat,
        RemoveSnapshot,
        DeleteContainer,
    ] {
        let expected = if matches!(rpc, KillTask | WaitTask) {
            started
        } else {
            agents
        };
        let observed = state.reached.get(&rpc).copied().unwrap_or(0);
        assert_eq!(
            observed,
            expected - u64::from(!attempted(rpc)),
            "{rpc:?} at {fault:?}"
        );
    }
    let snapshot = record::inventory(&report.files, "simulation");
    if matches!(cut, ListSnapshots | ListContainers) {
        assert_clean(state);
        assert!(record::released(report, &snapshot));
        return;
    }
    let id = record::unconfirmed(report, &snapshot);
    if let Some(failed) = &state.faulted_id {
        assert_eq!(failed, id);
    }
    let held = |gone: bool| (!gone).then_some(id);
    assert!(
        state
            .tasks
            .keys()
            .map(String::as_str)
            .eq(held(applied(DeleteTask)))
    );
    assert!(
        state
            .snapshots
            .keys()
            .map(String::as_str)
            .eq(held(applied(RemoveSnapshot)))
    );
    assert!(
        state
            .containers
            .keys()
            .map(String::as_str)
            .eq(held(applied(DeleteContainer)))
    );
    assert_eq!(state.logs.len(), usize::from(!attempted(DeleteContainer)));
    assert!(state.leases.is_empty() && state.pins.is_empty());
}

// A failed setup can trigger deletion while the other creates are still in flight.
// Even a cancelled create needs a kill if its Start reached the daemon.
fn cancelled_before_start(
    state: &Inventory,
    fault: Fault,
    case: &Case,
    report: &Simulation,
) -> u64 {
    use Rpc::{
        CreateTask, DeleteContainer, DeleteTask, GetContainer, KillTask, RemoveSnapshot, StartTask,
        WaitTask,
    };
    if !matches!(
        fault,
        Fault::Before(GetContainer) | Fault::After(GetContainer)
    ) {
        return 0;
    }
    let last = case.workload.agents as u64 - 1;
    let observed = |wanted| {
        report
            .trace
            .iter()
            .find_map(|(at, event)| (*event == wanted).then_some(*at))
    };
    let mut unstarted = 0;
    for id in 0..=last {
        let cancelled = observed(Observation::CancelCreate(id));
        if let Some(at) = cancelled {
            assert!(case.workload.missing_workspace);
            assert_eq!(state.faulted_id, Some(format!("simulation.agent-{last}")));
            assert!(observed(Observation::Delete(last)).is_some_and(|when| when < at));
            assert_eq!(observed(Observation::Accept(id)), None);
        }
        let operations = &state.lifecycle[&format!("simulation.agent-{id}")];
        let actual: Vec<_> = operations.iter().map(|(_, call)| *call).collect();
        if state.faulted_id == Some(format!("simulation.agent-{id}")) {
            assert_eq!(actual, [CreateTask, StartTask]);
            assert_eq!(cancelled, None);
        } else if actual == [CreateTask, DeleteTask, RemoveSnapshot, DeleteContainer] {
            let at = cancelled.unwrap();
            assert!(operations[0].0 <= at && at < operations[1].0);
            unstarted += 1;
        } else {
            assert_eq!(
                actual,
                [
                    CreateTask,
                    StartTask,
                    KillTask,
                    WaitTask,
                    DeleteTask,
                    RemoveSnapshot,
                    DeleteContainer
                ],
                "agent {id}"
            );
            if let Some(at) = cancelled {
                assert!(operations[1].0 <= at && at < operations[2].0);
            }
        }
    }
    unstarted
}

fn retained(model: &Simulated, invisible: Option<NonZeroU32>) {
    let run = RunTag::try_from("simulation".to_owned()).unwrap();
    let listed = model.list(&run).unwrap();
    assert_eq!(listed.len(), 1);
    let id = &listed[0];
    let check_held = || {
        let state = model.daemon.inventory();
        assert_eq!(state.faulted_id.as_deref(), Some(id.as_str()));
        assert_eq!(state.containers.len(), 1);
        assert!(state.containers.contains_key(id.as_str()));
        assert_eq!(state.snapshots.len(), 1);
        assert!(state.snapshots.contains_key(id.as_str()));
        assert!(state.leases.is_empty() && state.pins.is_empty());
        assert_eq!(state.tasks.contains_key(id.as_str()), invisible.is_some());
        assert_eq!(state.tasks.len(), usize::from(invisible.is_some()));
        assert_eq!(state.logs.len(), state.tasks.len());
    };
    check_held();
    for _ in 0..=invisible.map_or(0, NonZeroU32::get) {
        if model.delete(&run, std::slice::from_ref(id)).is_ok() {
            let state = model.daemon.inventory();
            // Every removed task needed a positive lookup, in addition to the hidden ones.
            assert_eq!(
                state.reached[&Rpc::GetTask],
                u64::from(invisible.unwrap().get()) + state.reached[&Rpc::DeleteTask]
            );
            assert_clean(&state);
            return;
        }
        check_held();
    }
    assert!(invisible.is_none(), "cleanup never found the hidden task");
}

pub(super) fn overlap(
    case: &Case,
    builds: &mut super::builder::Builds<'_>,
    sources: &runtime::task::Sources,
    args: [&lang::Args; 2],
    batch: &mut Batch,
) {
    use runtime::{Schedule, SimulationRun, SimulationScript};

    if !matches!(case.platform, super::Platform::Containerd(..))
        || case.workload.agents != 1
        || case.workload.missing_workspace
        || case.model.is_some()
        || case.runners != 0
    {
        return;
    }
    let seed = case.driver_seed;
    let bodies = args.map(|args| runtime::task::Bodies::new(sources, args).unwrap());
    let host = Simulated::new(Daemon::new(NonZeroUsize::new(127).unwrap()));
    let crash = seed.is_multiple_of(2);
    crate::shrink::context(crash.then_some(SimulationFault::CrashAfterVerdict));
    let mut starts = Vec::new();
    let mut build_turns = Vec::new();
    let reports = runtime::simulate_schedule(&super::task::single(&host), 2, |now, ready| {
        if now.is_zero() {
            return Some(builds.start());
        }
        if !starts.is_empty() {
            assert!(builds.running());
            let state = host.daemon.inventory();
            assert!(state.tasks.contains_key("second.agent-0"));
            assert_eq!(
                state.lifecycle["second.agent-0"].last().unwrap().1,
                Rpc::StartTask
            );
            build_turns.push(now);
        }
        builds.advance(now, |driver, placed, building| {
            let (tag, seed, output) = if driver == 0 {
                batch.record("peer", placed.workflow().ir());
                ("second", !seed, b"1010")
            } else {
                ("first", seed, b"1000")
            };
            let fault = (driver == 1 && crash).then_some(SimulationFault::CrashAfterVerdict);
            starts.push((driver, now, fault));
            ready.push(SimulationRun {
                run: RunTag::try_from(tag.to_owned()).unwrap(),
                start: now,
                recovery: runtime::SimulationRecovery::ReapAfter(Duration::from_secs(1)),
                placed,
                bodies: &bodies[driver],
                schedule: Schedule {
                    seed,
                    fault,
                    reap: None,
                },
                outputs: vec![submissions(output, seed, building)],
                script: SimulationScript::Paced(Duration::from_micros(1000 + seed % 500)),
            });
        })
    })
    .unwrap();
    assert_eq!(reports.len(), 2);
    let state = host.daemon.inventory();
    assert_overlap(&state);
    batch.record("overlap", (&build_turns, &state.lifecycle));
    for ((driver, start, fault), report) in starts.into_iter().zip(reports) {
        check_pair_run(&report.unwrap(), driver, start, fault, &build_turns, batch);
    }
    batch.built_during_execution += u64::from(!build_turns.is_empty());
    batch.overlapping_pairs += 1;
}

fn submissions(output: &[u8], seed: u64, building: bool) -> Vec<runtime::SimulationCall> {
    let mut outputs = Vec::new();
    if building {
        // At least 13 ms between the first and last draft, spanning a
        // 7 ms build interrupted halfway and restarted from scratch.
        for draft in 0..14 + seed % 5 {
            outputs.push(runtime::SimulationCall::submit(
                Name::from_static("final"),
                format!("{draft:04}").into_bytes(),
                false,
            ));
        }
    }
    outputs.push(runtime::SimulationCall::submit(
        Name::from_static("final"),
        output.to_vec(),
        true,
    ));
    outputs
}

fn check_pair_run(
    report: &Simulation,
    driver: usize,
    start: Duration,
    fault: Option<SimulationFault>,
    build_turns: &[Duration],
    batch: &mut Batch,
) {
    if driver == 0 && !build_turns.is_empty() {
        check_progress(report, start, build_turns);
    }
    let scores = report.outcome.as_ref().unwrap().result.as_ref().unwrap();
    assert_eq!(
        scores.values(),
        [(Name::from_static("solver"), serde_json::json!(2 - driver))]
    );
    assert_eq!(report.cleanup_error, None);
    assert!(report.live.is_empty());
    assert_eq!(report.before_reap.is_some(), fault.is_some());
    let reached = report.trace.iter().filter_map(|(_, event)| match event {
        Observation::Injected(fault) => Some(*fault),
        _ => None,
    });
    assert!(reached.eq(fault));
    batch.trace(start, report);
}

fn check_progress(report: &Simulation, start: Duration, build_turns: &[Duration]) {
    use schema::sandbox::op::Receipt;
    let mut saved = report.trace.iter().filter_map(|(at, event)| {
        matches!(
            event,
            Observation::OutputRead {
                slot: 0,
                receipt: Some(Receipt::Stored),
                ..
            }
        )
        .then_some(start + *at)
    });
    let mut previous = report
        .events
        .iter()
        .find_map(|(at, event, _)| {
            matches!(event, decision::Event::WorkStarted).then_some(start + *at)
        })
        .unwrap();
    for &turn in build_turns {
        assert!(saved.any(|at| previous < at && at < turn));
        previous = turn;
    }
    assert!(saved.any(|at| at > previous));

    let ended = report
        .events
        .iter()
        .find_map(|(at, event, _)| {
            matches!(
                event,
                decision::Event::AgentExited { .. } | decision::Event::AgentTornDown { .. }
            )
            .then_some(start + *at)
        })
        .unwrap();
    assert!(ended > previous);
}

fn assert_overlap(state: &Inventory) {
    assert_clean(state);
    let at = |id: &str, rpc| {
        state.lifecycle[id]
            .iter()
            .find(|(_, op)| *op == rpc)
            .unwrap()
            .0
    };
    assert!(at("first.agent-0", Rpc::StartTask) < at("second.agent-0", Rpc::KillTask));
    assert!(at("second.agent-0", Rpc::StartTask) < at("first.agent-0", Rpc::KillTask));
}
