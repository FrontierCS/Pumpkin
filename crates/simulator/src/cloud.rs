use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use runtime::{Observation, SimulationFault, Stopped};
use schema::ir::{Name, Role};
use schema::workflow::Workflow;
use serde::Serialize;

use super::{Batch, Case, Checked, WorkEnd, Workload, registry, task};

mod ec2;
pub(super) mod hosted;
pub(super) mod mixed;
mod modal;

const COMMIT: Duration = Duration::from_micros(250);
const REPLY: Duration = Duration::from_millis(1);

// The service owns these effects. Dropping a command loses its reply but
// cannot withdraw an operation that the service has already accepted.
struct Effects<E>(VecDeque<Effect<E>>);

impl<E> Default for Effects<E> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<E> Effects<E> {
    fn schedule(&mut self, at: Duration, id: &str, change: E) {
        let index = self.0.partition_point(|event| event.at <= at);
        self.0.insert(
            index,
            Effect {
                at,
                id: id.to_owned(),
                change,
            },
        );
    }

    fn due(&mut self, now: Duration) -> Option<Effect<E>> {
        self.0.pop_front_if(|event| event.at <= now)
    }

    fn wake(&self) -> Option<Duration> {
        self.0.front().map(|event| event.at)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum End {
    Deleted,
    BootFailed,
    Poweroff,
    Scheduler,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum Change {
    Created,
    Armed(Duration),
    Ended(End),
    Forgotten,
}

#[derive(Debug, Serialize)]
struct Effect<E = Change> {
    at: Duration,
    id: String,
    change: E,
}

pub(super) const MODAL: Cloud = Cloud {
    service: Service::Modal,
    fault: Fault::Clean,
    visibility: Visibility::Immediate,
};

pub(super) fn on_modal(
    task: &task::Task,
    clock: stdx::time::Virtual,
    batch: &mut Batch,
    run: impl FnOnce(&dyn provider::Simulated) -> runtime::Simulation,
) -> runtime::Simulation {
    let peer = modal::Modal::new(MODAL, task, clock);
    let report = run(&peer);
    let stats = peer.check(None, &report);
    assert_eq!(stats.live, 0);
    assert!(!stats.launches.is_empty());
    assert_eq!(stats.deleted, stats.launches.len() as u64);
    batch.record("topology-modal", stats);
    report
}

fn role<'w>(workflow: &'w Workflow, name: &str) -> &'w Role {
    workflow
        .ir()
        .roles
        .iter()
        .find(|role| role.name.as_str() == name)
        .unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum Fault {
    Clean,
    Registry(registry::Fault),
    Pull,
    CorruptAsset,
    Unsent,
    LostLaunch,
    MalformedId,
    LateLaunch,
    LostDelete,
    RejectIdentity,
    MissingTunnel,
    RejectCompanion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum Visibility {
    Immediate,
    DelayedLaunch,
    DelayedDelete,
    SlowList,
    Staggered,
    LaterStart(Duration),
    HiddenList,
    MissOnce,
    HiddenLaunch,
    ListedOnly,
    SlowCommit,
    SlowReply,
    MissedPoweroff,
    StalledBoot,
    Forgotten,
}

impl Visibility {
    fn commit(self) -> Duration {
        if self == Self::SlowCommit {
            Duration::from_millis(1500)
        } else {
            COMMIT
        }
    }
}

#[derive(Default, Clone, Copy, Serialize)]
struct Lookup {
    lists: u64,
    attempts: u64,
    missed: u64,
    last: Duration,
}

impl Lookup {
    fn hide_list(&mut self, visibility: Visibility) -> bool {
        self.lists += 1;
        self.lists == 1
            && matches!(
                visibility,
                Visibility::HiddenList | Visibility::MissOnce | Visibility::HiddenLaunch
            )
    }

    fn hide_name(&mut self, visibility: Visibility, now: Duration) -> bool {
        assert!(self.lists > 0, "locate must follow the run listing");
        assert!(now > self.last);
        self.last = now;
        self.attempts += 1;
        match visibility {
            Visibility::MissOnce => self.attempts == 1,
            Visibility::HiddenLaunch | Visibility::ListedOnly => self.lists == 1,
            _ => false,
        }
    }

    fn check(self, case: Cloud) {
        if !case.lost_launch() {
            return;
        }
        assert_eq!(self.attempts - self.missed, u64::from(!case.unresolved()));
        match case.visibility {
            Visibility::HiddenLaunch | Visibility::ListedOnly => {
                assert_eq!(self.lists, 1);
                assert!(self.missed > 1);
            }
            Visibility::MissOnce => assert_eq!(self.missed, 1),
            _ => assert_eq!(self.missed, 0),
        }
    }
}

#[derive(Serialize)]
struct Allocation {
    run: String,
    name: Name,
    role: Name,
    id: String,
}

#[derive(Default, Serialize)]
struct Stats {
    launches: Vec<Allocation>,
    effects: Vec<Effect>,
    deleted: u64,
    live: u64,
    commands: u64,
    injected: bool,
    lookup: Lookup,
    first_lookup: BTreeMap<Name, Duration>,
}

impl Stats {
    // Locating an earlier intent can outlast a live sandbox. A finished
    // sandbox is absent from Modal's list even with the right tags.
    fn expired_before_lookup(&self, allocation: &Allocation) -> bool {
        self.first_lookup.get(&allocation.name).is_some_and(|at| {
            self.effects.iter().any(|effect| {
                effect.id == allocation.id
                    && effect.at <= *at
                    && effect.change == Change::Ended(End::Timeout)
            })
        })
    }

    fn check_claims(&self, report: &runtime::Simulation, work: usize, case: Cloud) {
        assert!(
            self.launches
                .iter()
                .all(|launch| launch.run == "simulation")
        );
        let mut dispatched = report.trace.iter().filter_map(|(_, event)| match event {
            Observation::Dispatch(name) => Some(name),
            _ => None,
        });
        if case.fault == Fault::Unsent {
            assert_eq!(dispatched.next(), Some(&Name::from_static("agent-0")));
        }
        assert!(dispatched.eq(self.launches.iter().map(|launch| &launch.name)));
        // The peers assign IDs in dispatch order, which can differ from slot order.
        let inventory = super::record::inventory(&report.files, "simulation");
        for launch in &self.launches[..work] {
            let slot = if launch.role == Name::from_static("board") {
                assert_eq!(launch.name.as_str(), "shared-2");
                "shared/board".to_owned()
            } else {
                let index = task::ROLES
                    .iter()
                    .position(|role| *role == launch.role.as_str())
                    .unwrap();
                assert_eq!(launch.name.as_str(), format!("agent-{index}"));
                format!("agents/{}", launch.role)
            };
            let receipt = &inventory.slots[&slot];
            if case.unresolved() || self.expired_before_lookup(launch) {
                assert!(
                    matches!(receipt, ownership::Receipt::Launch { provider, launch: name }
                    if provider.as_str() == "sim" && name == &launch.name)
                );
                continue;
            }
            let (provider, id) = super::record::assigned(receipt);
            assert_eq!(provider.as_str(), "sim");
            assert_eq!(id, launch.id);
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
enum Service {
    Ec2,
    Modal,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Cloud {
    service: Service,
    fault: Fault,
    visibility: Visibility,
}

impl Cloud {
    pub(super) fn staggered() -> Self {
        Self {
            service: Service::Ec2,
            fault: Fault::Clean,
            visibility: Visibility::Staggered,
        }
    }

    pub(super) fn recovery(draw: u8) -> Option<Self> {
        let service = match draw % 3 {
            0 => return None,
            1 => Service::Ec2,
            _ => Service::Modal,
        };
        Some(Self {
            service,
            fault: Fault::Clean,
            visibility: Visibility::Immediate,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self.service {
            Service::Ec2 => "Ec2",
            Service::Modal => "Modal",
        }
    }

    pub(super) fn draw(
        draw: u8,
        network: u8,
        work: Workload,
        routed: bool,
        runners: usize,
        assets: bool,
    ) -> Option<Self> {
        use Fault::{Clean, LateLaunch, LostDelete, LostLaunch, MissingTunnel, RejectIdentity};
        use Service::{Ec2, Modal};
        use Visibility::{
            DelayedDelete, DelayedLaunch, HiddenLaunch, HiddenList, Immediate, MissOnce,
        };

        let simple = !routed && runners == 0;
        let first = simple && work.agents == 1;
        let service = if draw & 1 == 0 { Ec2 } else { Modal };
        let (service, fault, visibility) = match draw {
            0..=7 if first => {
                let fault = match network % 3 {
                    0 => registry::Fault::Manifest,
                    1 => registry::Fault::Config,
                    _ => registry::Fault::Missing,
                };
                (service, Fault::Registry(fault), Immediate)
            }
            8..=11 if first && work.deadline > 10 => {
                let fault = if assets {
                    Fault::CorruptAsset
                } else {
                    Fault::Pull
                };
                (Ec2, fault, Immediate)
            }
            12..=18
                if matches!(service, Ec2) && simple && work.agents > 1 && work.deadline > 10 =>
            {
                (Ec2, Clean, Visibility::SlowList)
            }
            19..=23 if first => (Modal, Fault::Unsent, Immediate),
            0..=47 => (service, Clean, Immediate),
            48..=79 if work.deadline > 10 => (Ec2, Clean, DelayedLaunch),
            80..=127 if first && work.deadline > 60 => {
                let lost = if network & 4 == 0 {
                    LateLaunch
                } else {
                    LostLaunch
                };
                let visibility = match network & 3 {
                    0 => Immediate,
                    1 => MissOnce,
                    2 => HiddenList,
                    _ if network & 64 != 0 => Visibility::ListedOnly,
                    _ => HiddenLaunch,
                };
                (service, lost, visibility)
            }
            128..=175 if simple => {
                let visibility = match service {
                    Modal if work.agents == 2 && work.missing_workspace && network < 64 => {
                        DelayedLaunch
                    }
                    Ec2 if work.deadline > 10 && network < 64 => DelayedLaunch,
                    Ec2 if work.deadline > 10 && network < 128 => DelayedDelete,
                    _ => Immediate,
                };
                (service, LostDelete, visibility)
            }
            176..=223 if first => (service, RejectIdentity, Immediate),
            224..=255 if first => (Modal, MissingTunnel, Immediate),
            224..=255 if !routed && runners == 1 => (Modal, Fault::RejectCompanion, Immediate),
            _ => return None,
        };
        Some(Self {
            service,
            fault,
            visibility,
        })
    }

    pub(super) fn offer(self) -> task::Offer {
        let (classes, policy) = match self.service {
            Service::Ec2 => (ec2::settings().classes(), ::ec2::POLICY),
            Service::Modal => (modal::settings().classes(), ::modal::POLICY),
        };
        task::Offer {
            classes,
            policy,
            capacity: None,
        }
    }

    pub(super) fn registry_failure(self) -> bool {
        matches!(self.fault, Fault::Registry(_))
    }

    pub(super) fn assigned(self) -> bool {
        self.fault != Fault::Unsent && !self.lost_launch()
    }

    fn lost_launch(self) -> bool {
        matches!(
            self.fault,
            Fault::LostLaunch | Fault::LateLaunch | Fault::MalformedId
        )
    }

    fn unresolved(self) -> bool {
        matches!(
            self.visibility,
            Visibility::HiddenLaunch | Visibility::ListedOnly
        )
    }

    pub(super) fn simulates_assets(self) -> bool {
        matches!(self.service, Service::Ec2)
    }

    pub(super) fn companions(self) -> bool {
        matches!(self.service, Service::Modal)
    }

    pub(super) fn rejects_companion(self) -> bool {
        self.fault == Fault::RejectCompanion
    }

    pub(super) fn run(
        self,
        case: &Case,
        task: &task::Task,
        bodies: &runtime::task::Bodies<'_>,
        batch: &mut Batch,
    ) -> Checked {
        let interrupted = match case.fault {
            Some(SimulationFault::CrashAfterDispatch(count)) => count,
            Some(
                SimulationFault::CrashAfterCheckpoint | SimulationFault::CrashAfterTornAllocation,
            ) => 1,
            _ => 0,
        };
        let (report, stats) = match self.service {
            Service::Ec2 => ec2::run(self, case, task, bodies, batch, interrupted),
            Service::Modal => {
                let modal = modal::Modal::new(self, task, stdx::time::Virtual::default());
                let report = case.simulate(task, bodies, &task::single(&modal));
                let stats = modal.check(case.fault, &report);
                (report, stats)
            }
        };
        let label = format!("{:?}({:?},{:?})", self.service, self.fault, self.visibility);
        batch.record("cloud", (self.service, self.fault, self.visibility, &stats));
        *batch.faults.entry(label).or_default() += 1;
        *batch
            .reached
            .entry(format!("{:?}", self.service))
            .or_default() += stats.commands;
        if let Fault::Registry(fault) = self.fault {
            assert!(stats.injected);
            assert_eq!(stats.commands, 0);
            assert!(stats.launches.is_empty());
            assert!(
                matches!(&report.outcome, Err(Stopped::Failed(why)) if why.contains(fault.expected())),
                "{:?}",
                report.outcome
            );
            assert!(report.trace.is_empty() && report.events.is_empty());
            assert!(report.sandboxes.is_empty() && report.live.is_empty());
            assert!(!report.files.contains_key(Path::new("log.jsonl")));
            return Checked {
                report,
                failed: None,
                injected: true,
            };
        }
        self.check(&report, &stats, interrupted, case);
        let failed = self.failed(&report, case, batch);
        crate::shrink::context(failed);
        Checked {
            report,
            failed,
            injected: stats.injected || self.visibility != Visibility::Immediate,
        }
    }

    fn check_lookup(self, report: &runtime::Simulation, stats: &Stats, case: &Case) {
        if let Some(SimulationFault::CrashAfterDispatch(count)) = case.fault {
            let queued = report
                .trace
                .iter()
                .filter(|(_, event)| matches!(event, Observation::Create { .. }))
                .count();
            assert_eq!(queued, case.workload.agents);
            let intents =
                super::record::inventory(report.before_reap.as_ref().unwrap(), "simulation");
            let issued = intents.slots.len();
            assert!((count..=queued).contains(&issued));
            if matches!(self.service, Service::Modal) {
                assert_eq!(stats.first_lookup.len(), issued);
                for receipt in intents.slots.values() {
                    let ownership::Receipt::Launch { launch, .. } = receipt else {
                        unreachable!("the driver stopped before any ID arrived");
                    };
                    assert!(
                        stats.first_lookup.contains_key(launch),
                        "missing lookup of {launch}"
                    );
                }
            }
            let lookup = stats.lookup;
            let expired = stats
                .launches
                .iter()
                .filter(|a| stats.expired_before_lookup(a))
                .count();
            assert_eq!(lookup.attempts - lookup.missed, (count - expired) as u64);
            if issued == count {
                assert_eq!(expired, 0);
                assert_eq!(lookup.missed, 0);
            } else {
                assert_eq!(issued, count + 1);
                assert!(lookup.missed > 1);
            }
            assert!(!report.trace.iter().any(|(_, event)| matches!(
                event,
                Observation::Checkpoint(_) | Observation::Accept(_)
            )));
        } else if case.fault == Some(SimulationFault::CrashAfterFailedRepair) {
            assert_eq!(stats.lookup.attempts, 1);
            let id = &stats.launches[0].id;
            let pending = format!("sandbox {id} is still pending on sim");
            assert!(matches!(&report.outcome, Err(Stopped::Failed(why)) if why.contains(&pending)));
            assert_eq!(report.deleted, [0]);
        } else if !self.lost_launch() {
            assert_eq!(stats.lookup.attempts, 0, "unexpected launch lookup");
        }
        stats.lookup.check(self);
        if self.visibility == Visibility::SlowList {
            // The judge needs its own listing even if the work listing never replied.
            // Each phase also lists once during cleanup.
            assert_eq!(stats.lookup.lists, 4);
            let inspected = report.trace.iter().filter_map(|(_, event)| match event {
                Observation::Inspect(slot) => Some(*slot),
                _ => None,
            });
            assert!(inspected.eq(0..=case.workload.agents as u64));
        }
    }

    fn check(self, report: &runtime::Simulation, stats: &Stats, interrupted: usize, case: &Case) {
        self.check_lookup(report, stats, case);
        if !case.assigned() {
            assert!(!report.trace.iter().any(|(_, event)| matches!(
                event,
                Observation::Accept(0)
                    | Observation::Read(0, _)
                    | Observation::Write(0, _)
                    | Observation::Deleted(0)
            )));
        }
        assert_eq!(stats.injected, self.fault != Fault::Clean);
        assert_eq!(report.cleanup_error, None);
        if self.fault == Fault::LostDelete {
            let inventory = super::record::inventory(&report.files, "simulation");
            let id = super::record::unconfirmed(report, &inventory);
            assert!(stats.launches.iter().any(|launch| launch.id == id));
        } else {
            assert!(report.live.is_empty());
        }
        assert_eq!(stats.live, u64::from(self.unresolved()));
        assert_eq!(stats.launches.len() as u64, stats.deleted + stats.live);
        let draining = matches!(
            case.fault,
            Some(SimulationFault::InterruptAfter(_) | SimulationFault::InterruptStalled(_))
        );
        if draining {
            check_interrupted_launches(report, case.work_target());
        }
        let judge = !draining
            && case.fault != Some(SimulationFault::FailWithdrawalSync)
            && self.fault != Fault::LostDelete
            && !self.unresolved()
            && interrupted == 0
            && !matches!(
                case.fault,
                Some(SimulationFault::CrashAfterReply | SimulationFault::CrashAfterFailedRepair)
            );
        let work = match (self.fault, case.fault) {
            (Fault::Unsent, _)
            | (_, Some(SimulationFault::FailSpawn | SimulationFault::FailWithdrawalSync)) => {
                assert!(
                    !super::record::inventory(&report.files, "simulation")
                        .slots
                        .contains_key("agents/solver")
                );
                if judge {
                    assert_eq!(stats.launches[0].role.as_str(), "final_judge");
                }
                0
            }
            _ if interrupted != 0 => interrupted,
            _ => case.workload.agents + usize::from(case.work_target()),
        };
        assert_eq!(
            stats.launches.len(),
            work + case.runners + usize::from(judge)
        );
        stats.check_claims(report, work, self);
        assert_eq!(
            report
                .events
                .iter()
                .filter(|(_, event, _)| matches!(event, decision::Event::CallStarted { .. }))
                .count(),
            usize::from(judge)
        );
        let published = judge && case.fault != Some(SimulationFault::LoseLinkedVerdict);
        assert_eq!(report.outcome.is_ok(), published, "{:?}", report.outcome);
    }

    fn failed(self, report: &runtime::Simulation, case: &Case, batch: &mut Batch) -> Option<usize> {
        if self.unresolved() {
            assert!(matches!(report.outcome, Err(Stopped::Failed(_))));
            assert!(!report.trace.iter().any(|(_, event)| matches!(
                event,
                Observation::Create { id: 1, .. } | Observation::Published
            )));
            return None;
        }
        if case.fault == Some(SimulationFault::FailWithdrawalSync) {
            assert!(
                matches!(&report.outcome, Err(Stopped::Failed(why)) if why.contains("failed to sync the withdrawal"))
            );
            return None;
        }
        let failure = match self.fault {
            Fault::Registry(_) => unreachable!("a rejected image stops setup before any launch"),
            Fault::Pull | Fault::CorruptAsset => {
                observed_at(report, &Observation::Inspect(0));
                let log = &report.files[Path::new("log.jsonl")];
                let expected = if self.fault == Fault::Pull {
                    "image pull failed"
                } else {
                    "does not match its pinned SHA-256"
                };
                assert!(std::str::from_utf8(log).unwrap().contains(expected));
                Some("ended before it met the gateway")
            }
            Fault::Unsent => Some("sandboxd file has changed"),
            Fault::LateLaunch => Some("deadline"),
            Fault::LostLaunch => Some("lost"),
            Fault::MalformedId => Some("invalid reply"),
            Fault::MissingTunnel => Some("tunnels"),
            Fault::RejectIdentity => Some(match self.service {
                Service::Ec2 => "identity document",
                Service::Modal => "registration grant",
            }),
            Fault::Clean if case.fault == Some(SimulationFault::FailSpawn) => Some("spawn"),
            Fault::Clean if case.fault == Some(SimulationFault::FailAllocationWrite) => {
                Some("recording the allocated sandbox failed")
            }
            Fault::LostDelete => {
                assert!(
                    matches!(&report.outcome, Err(Stopped::Failed(why)) if why.contains("lost"))
                );
                batch.cleanup_failed += 1;
                None
            }
            Fault::RejectCompanion => {
                Self::check_disposal(report, case.runner_ids().next().unwrap(), true);
                None
            }
            Fault::Clean => None,
        };
        failure.map(|expected| {
            let agent = &report.outcome.as_ref().unwrap().agents[0];
            assert!(
                matches!(&agent.work_end, WorkEnd::AgentFailed(why) if why.contains(expected)),
                "{agent:?}"
            );
            Self::check_disposal(report, 0, case.assigned());
            *batch.faulted_agents.entry(0).or_default() += 1;
            0
        })
    }

    fn check_disposal(report: &runtime::Simulation, slot: u64, assigned: bool) {
        use Observation::{Accept, Console, Delete, Deleted};
        let mut actions = report.trace.iter().filter_map(|(_, event)| match event {
            Accept(id) | Console(id) | Delete(id) | Deleted(id) if *id == slot => Some(event),
            _ => None,
        });
        if assigned {
            assert_eq!(actions.next(), Some(&Console(slot)));
            assert_eq!(actions.next(), Some(&Delete(slot)));
            assert_eq!(actions.next(), Some(&Deleted(slot)));
        }
        assert_eq!(actions.next(), None);
    }
}

fn observed_at(report: &runtime::Simulation, event: &Observation) -> Duration {
    report
        .trace
        .iter()
        .find(|(_, item)| item == event)
        .unwrap()
        .0
}

fn cancelled_setup(report: &runtime::Simulation, name: &Name, until: Duration) {
    let slot = report
        .trace
        .iter()
        .find_map(|(_, event)| match event {
            Observation::Create { id, sandbox, .. } if sandbox == name => Some(*id),
            _ => None,
        })
        .unwrap();
    let cancelled = observed_at(report, &Observation::CancelCreate(slot));
    let deleted = observed_at(report, &Observation::Deleted(slot));
    assert!(observed_at(report, &Observation::Checkpoint(slot)) < cancelled);
    assert!(cancelled < deleted && deleted < until);
    assert!(deleted.saturating_sub(cancelled) < Duration::from_millis(100));
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::Accept(slot))
    );
}

fn check_interrupted_launches(report: &runtime::Simulation, stalled: bool) {
    assert!(matches!(report.outcome, Err(Stopped::Interrupted(_))));
    let launches = 2 + usize::from(stalled);
    if stalled {
        let close = observed_at(report, &Observation::Close(2));
        let started = observed_at(report, &Observation::CancelCreate(0));
        assert_eq!(close, started + Duration::from_secs(10));
        for id in [0, 1] {
            assert!(observed_at(report, &Observation::Checkpoint(id)) < close);
        }
    }
    let mut events = report.trace.iter().map(|(_, event)| event);
    assert_eq!(
        events
            .by_ref()
            .take_while(|event| !matches!(event, Observation::Injected(_)))
            .filter(|event| matches!(event, Observation::Dispatch(_)))
            .count(),
        launches
    );
    for id in [0, 1] {
        assert!(
            events
                .clone()
                .any(|event| *event == Observation::Checkpoint(id))
        );
    }
    assert!(!events.any(|event| matches!(
        event,
        Observation::Console(_) | Observation::Delete(_) | Observation::Accept(_)
    )));
    assert_eq!(report.deleted.len(), launches);
    let inventory = super::record::inventory(&report.files, "simulation");
    assert!(
        inventory
            .slots
            .values()
            .all(|receipt| receipt.deleted() == Some(true))
    );
}
