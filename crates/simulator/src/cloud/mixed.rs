use std::collections::BTreeMap;
use std::time::Duration;

use Case::{
    Ec2First, LostDeletion, LostDriver, MalformedId, ModalFirst, SlowListing, WrongGrant,
    WrongInstance,
};
use lang::Args;
use provider::Simulated;
use runtime::{Observation, OutputCall, Schedule, Simulation, SimulationFault, SimulationScript};
use schema::ir::Name;
use serde_json::json;
use stdx::time::Virtual;

use super::{Batch, Cloud, Fault, Service, Visibility, ec2, modal, observed_at};
use crate::{Profile, Workload, record, task};

const WEST: Name = Name::from_static("west");
const EAST: Name = Name::from_static("east");
const MODAL: Name = Name::from_static("modal");
const REGION: &str = "us-east-1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    ModalFirst,
    Ec2First,
    WrongInstance,
    WrongGrant,
    LostDeletion,
    LostDriver,
    SlowListing,
    MalformedId,
}

fn draw(seed: u64) -> Case {
    match seed / 16 % 8 {
        0 => ModalFirst,
        1 => Ec2First,
        2 => WrongInstance,
        3 => WrongGrant,
        4 => LostDeletion,
        5 => LostDriver,
        6 => SlowListing,
        _ => MalformedId,
    }
}

pub(crate) fn run(seed: u64, batch: &mut Batch) {
    let case = draw(seed);
    let [west, other] = services(case);
    let on = if case == SlowListing { EAST } else { MODAL };
    let args = Args::parse(["mixed=true", "leased=true"]).unwrap();
    let mut second = other.offer();
    if case == SlowListing {
        second.classes = ec2::envelope(REGION, 37888).classes();
    }
    let task = prepare(seed, &args, [(WEST, west.offer()), (on.clone(), second)]);
    let clock = Virtual::default();
    let aws = ec2::Aws::on(west, &task, clock.clone(), ec2::REGION, &ec2::settings());
    let crash = case == LostDriver;
    let fault = crash.then_some(SimulationFault::CrashAfterDispatch(2));
    let run = |second: &dyn Simulated| {
        let providers = BTreeMap::from([(WEST, &aws as &dyn Simulated), (on.clone(), second)]);
        runtime::simulate(
            &task.placed,
            &runtime::task::Bodies::new(&task.sources, &args).unwrap(),
            &providers,
            Schedule {
                seed,
                fault,
                reap: None,
            },
            outputs(),
            SimulationScript::Paced(Duration::from_millis(20)),
        )
        .unwrap()
    };
    let (report, second) = if case == SlowListing {
        let east = ec2::Aws::on(other, &task, clock, REGION, &ec2::envelope(REGION, 37888));
        let report = run(&east);
        let stats = east.check(0, &report);
        (report, stats)
    } else {
        let modal = modal::Modal::new(other, &task, clock);
        let report = run(&modal);
        let stats = modal.check(fault, &report);
        (report, stats)
    };
    let first = aws.check(usize::from(crash), &report);
    claims(
        &report,
        [(&WEST, &first, west), (&on, &second, other)],
        crash,
    );
    if case == SlowListing {
        assert_eq!(first.launches[0].id, second.launches[0].id);
    }
    check(&report, case, &first.launches[0].id);
    *batch
        .mixed_providers
        .entry(format!("{case:?}"))
        .or_default() += 1;
    batch.record("mixed", (seed, first, second));
    batch.additional_run(Duration::ZERO, &report);
}

fn services(case: Case) -> [Cloud; 2] {
    let mut west = Cloud {
        service: Service::Ec2,
        fault: Fault::Clean,
        visibility: Visibility::Immediate,
    };
    let mut other = Cloud {
        service: Service::Modal,
        ..west
    };
    match case {
        ModalFirst => west.visibility = Visibility::DelayedDelete,
        Ec2First => other.visibility = Visibility::DelayedDelete,
        LostDriver => {}
        WrongInstance => west.fault = Fault::RejectIdentity,
        WrongGrant => other.fault = Fault::RejectIdentity,
        LostDeletion => west.fault = Fault::LostDelete,
        MalformedId => west.fault = Fault::MalformedId,
        SlowListing => {
            west.visibility = Visibility::SlowList;
            other.service = Service::Ec2;
            other.fault = Fault::Pull;
            other.visibility = Visibility::LaterStart(Duration::from_millis(50));
        }
    }
    [west, other]
}

pub(super) fn outputs() -> Vec<Vec<OutputCall>> {
    ["1010\n", "1000\n"]
        .map(|answer| {
            vec![
                OutputCall::submit(Name::from_static("final"), b"draft".to_vec(), false),
                OutputCall::submit(Name::from_static("final"), answer.into(), true),
            ]
        })
        .into()
}

pub(super) fn prepare(seed: u64, args: &Args, offers: [(Name, task::Offer); 2]) -> task::Task {
    let [first, second] = offers.each_ref().map(|(name, _)| name.clone());
    let task = Workload {
        profile: Profile::Boundary,
        agents: 2,
        missing_workspace: false,
        limit: 1024,
        deadline: 300,
        grace: 60,
    }
    .prepare(seed, args, BTreeMap::from(offers), |_, _, _| {});
    for (role, sandbox) in task.placed.workflow().roles() {
        let expected = match sandbox.name.as_str() {
            "solver" | "worker" => &first,
            "alternate" | "final_judge" => &second,
            _ => unreachable!("unexpected role"),
        };
        assert_eq!(&task.placed.placement(role).provider, expected);
    }
    task
}

pub(super) fn slot(name: &Name) -> &'static str {
    match name.as_str() {
        "agent-0" => "agents/solver",
        "agent-1" => "agents/alternate",
        "job-0" => "jobs/0",
        "lease-0" => "leases/0",
        "lease-1" => "leases/1",
        _ => unreachable!("unexpected launch {name}"),
    }
}

fn claims(report: &Simulation, services: [(&Name, &super::Stats, Cloud); 2], crash: bool) {
    let inventory = record::inventory(&report.files, "simulation");
    assert!(record::released(report, &inventory), "{:?}", report.outcome);
    for (provider, stats, cloud) in services {
        assert_eq!(stats.injected, cloud.fault != Fault::Clean);
        assert_eq!(stats.live, 0);
        assert_eq!(stats.deleted, stats.launches.len() as u64);
        assert_eq!(
            stats.lookup.attempts,
            u64::from(crash || cloud.lost_launch())
        );
        for launch in &stats.launches {
            let slot = slot(&launch.name);
            assert_eq!(
                record::assigned(&inventory.slots[slot]),
                (provider, launch.id.as_str())
            );
        }
    }

    let launches = services
        .iter()
        .map(|(_, stats, _)| stats.launches.len())
        .sum::<usize>();
    assert_eq!(launches, inventory.slots.len());
}

fn check(report: &Simulation, case: Case, first: &str) {
    use Observation::{Accept, Console, Deleted, Inspect};
    let at = |event| observed_at(report, &event);
    let judge = report
        .trace
        .iter()
        .position(|(_, e)| matches!(e, Observation::Create { id: 2, .. }));
    if matches!(case, LostDeletion | LostDriver) {
        assert!(report.outcome.is_err() && judge.is_none());
        assert!(
            !report
                .events
                .iter()
                .any(|(_, event, _)| matches!(event, decision::Event::CallStarted { .. }))
        );
        if case == LostDriver {
            at(Observation::Reaped);
        }
        return;
    }
    let outcome = report.outcome.as_ref().unwrap();
    let failed = match case {
        WrongInstance => Some((0, "identity document")),
        MalformedId => Some((0, "invalid reply")),
        WrongGrant => Some((1, "registration grant")),
        SlowListing => {
            assert!(at(Inspect(0)) < at(Inspect(1)));
            assert!(at(Console(1)) < at(Accept(0)));
            Some((1, "ended before it met the gateway"))
        }
        _ => None,
    };
    let scores = outcome.result.as_ref().unwrap().values();
    for (i, agent) in outcome.agents.iter().enumerate() {
        if let Some((_, why)) = failed.filter(|(id, _)| *id == i) {
            assert!(
                matches!(&agent.work_end, decision::WorkEnd::AgentFailed(message) if message.contains(why))
            );
            assert!(agent.output.is_none());
            assert_eq!(scores[i].1, json!(null));
            Cloud::check_disposal(report, i as u64, case != MalformedId);
        } else {
            assert!(agent.output.as_ref().unwrap().finalized);
            assert_eq!(scores[i].1, json!(2 - i));
        }
        let release = if case == MalformedId && i == 0 {
            assert!(
                !report
                    .trace
                    .iter()
                    .any(|(_, e)| *e == Observation::Checkpoint(0))
            );
            Observation::Reclaimed {
                provider: WEST,
                id: first.to_owned(),
            }
        } else {
            Deleted(i as u64)
        };
        assert!(
            report.trace[..judge.unwrap()]
                .iter()
                .any(|(_, e)| *e == release)
        );
    }
    if failed.is_none() {
        overlap(report, case);
    }
    let observed = 5 - usize::from(failed.is_some()) - usize::from(case == MalformedId);
    assert_eq!(report.deleted.len(), observed);
}

fn overlap(report: &Simulation, case: Case) {
    use Observation::{Accept, Delete, Deleted, OutputSent};
    let at = |event| observed_at(report, &event);
    let sent = |slot, index| at(OutputSent { slot, index });
    for (agent, peer) in [(0, 1), (1, 0)] {
        assert!(at(Accept(peer)) < sent(agent, 0));
        assert!(sent(agent, 0) < at(Delete(peer)));
    }
    assert!(sent(1, 1) < sent(0, 1));
    let [early, late] = if case == Ec2First { [0, 1] } else { [1, 0] };
    assert!(at(Deleted(early)) < at(Deleted(late)));
    assert!(at(Deleted(3)) < at(Accept(4)));
}
