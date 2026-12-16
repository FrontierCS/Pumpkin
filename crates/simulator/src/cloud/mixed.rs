use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use Case::{
    AgedOut, BackupTimer, ConcurrentReap, Ec2First, ExpiredLaunch, GuestTimer, LateCommit,
    LostDeletion, LostDriver, MalformedId, ModalFirst, PostVerdict, SlowConfirmation, SlowListing,
    Unprotected, WrongGrant, WrongInstance,
};
use lang::Args;
use provider::{RunTag, Simulated};
use runtime::{
    Observation, Schedule, Simulation, SimulationCall, SimulationFault, SimulationRun,
    SimulationScript,
};
use schema::ir::Name;
use serde_json::json;
use stdx::time::Virtual;

use super::{
    Batch, Change, Cloud, End, Fault, Service, Stats, Visibility, ec2, modal, observed_at,
};
use crate::{Profile, Workload, record, task};

const WEST: Name = Name::from_static("west");
const EAST: Name = Name::from_static("east");
const MODAL: Name = Name::from_static("modal");
const REGION: &str = "us-east-1";
const RUN: &str = "simulation";
const NEIGHBOR: &str = "neighbor";
const LATER: Duration = Duration::from_millis(20);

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
    SlowConfirmation,
    LateCommit,
    GuestTimer,
    BackupTimer,
    AgedOut,
    PostVerdict,
    Unprotected,
    ExpiredLaunch,
    ConcurrentReap,
}

fn draw(seed: u64) -> Case {
    match seed / 16 % 16 {
        0 => ModalFirst,
        1 => Ec2First,
        2 => WrongInstance,
        3 => WrongGrant,
        4 => LostDeletion,
        5 if seed / 256 % 2 == 1 => ConcurrentReap,
        5 => LostDriver,
        6 => SlowListing,
        7 => MalformedId,
        8 => SlowConfirmation,
        9 => LateCommit,
        10 => GuestTimer,
        11 => BackupTimer,
        12 => AgedOut,
        13 => PostVerdict,
        14 => Unprotected,
        _ => ExpiredLaunch,
    }
}

impl Case {
    fn fault(self) -> Option<SimulationFault> {
        match self {
            LostDriver | ConcurrentReap | LateCommit | Unprotected | ExpiredLaunch => {
                Some(SimulationFault::CrashAfterDispatch(2))
            }
            GuestTimer | BackupTimer | AgedOut => Some(SimulationFault::CrashAfterReply),
            PostVerdict => Some(SimulationFault::CrashAfterVerdict),
            _ => None,
        }
    }

    fn reap_after(self) -> Duration {
        match self {
            LostDriver | ConcurrentReap => Duration::from_millis(50),
            LateCommit => Duration::from_millis(25),
            AgedOut => Duration::from_hours(250 * 24),
            PostVerdict => Duration::from_hours(48),
            GuestTimer | BackupTimer | Unprotected | ExpiredLaunch => Duration::from_mins(12),
            _ => Duration::ZERO,
        }
    }

    fn inventories(self, end: Duration, hard_end: Duration) -> VecDeque<(Duration, [usize; 2])> {
        let mid = Duration::from_millis(150);
        let later = end + Duration::from_mins(2);
        match self {
            ModalFirst => [(mid, [1, 0])].into(),
            Ec2First => [(mid, [0, 1])].into(),
            SlowConfirmation => [(mid, [0, 0])].into(),
            LostDriver => [(Duration::from_millis(25), [1, 1])].into(),
            ConcurrentReap => [(Duration::from_millis(25), [1, 1]), (mid, [0, 0])].into(),
            LateCommit => [(mid, [0, 0]), (Duration::from_millis(1750), [1, 1])].into(),
            GuestTimer => [(mid, [1, 1]), (end, [0, 0])].into(),
            AgedOut => [
                (mid, [1, 1]),
                (end, [0, 0]),
                (Duration::from_hours(249 * 24), [0, 0]),
            ]
            .into(),
            BackupTimer => [(end, [1, 0]), (later, [0, 0])].into(),
            Unprotected => [(end, [1, 1]), (later, [1, 0])].into(),
            ExpiredLaunch => [(end, [0, 1]), (later, [0, 0])].into(),
            PostVerdict => [(mid, [0, 1]), (end, [0, 1]), (hard_end, [0, 0])].into(),
            _ => VecDeque::new(),
        }
    }

    fn pending(self) -> bool {
        matches!(
            self,
            LostDeletion | AgedOut | PostVerdict | Unprotected | ExpiredLaunch
        )
    }
}

pub(crate) fn run(seed: u64, batch: &mut Batch) {
    let case = draw(seed);
    crate::shrink::context(case);
    let [west, other] = services(case);
    let on = if case == SlowListing { EAST } else { MODAL };
    let args = Args::parse(["mixed=true", "leased=true"]).unwrap();
    let mut second = other.offer();
    if case == SlowListing {
        second.classes = ec2::envelope(REGION, 37888).classes();
    }
    let offers = [(WEST, west.offer()), (on.clone(), second)];
    let task = prepare(seed, batch, &args, offers);
    let clock = Virtual::default();
    let aws = ec2::Aws::on(west, &task, clock.clone(), ec2::REGION, &ec2::settings());
    // Cross both a date boundary and a leap day with the real UTC scheduler expression.
    let epoch: jiff::Timestamp = "2028-02-29T23:58:17Z".parse().unwrap();
    let start = Duration::from_secs(epoch.as_second().try_into().unwrap());
    let scenario = Scenario {
        task: &task,
        args: &args,
        case,
        start,
        seed,
        core: decision::Core::start(&task.placed).0,
    };
    let fault = case.fault();
    let before_claim = matches!(fault, Some(SimulationFault::CrashAfterDispatch(_)));
    let mut run = |second: &dyn Simulated, held: &dyn Fn(&str) -> usize| {
        let providers = BTreeMap::from([(WEST, &aws as &dyn Simulated), (on.clone(), second)]);
        scenario.drive(&providers, |run| [aws.running(run), held(run)], batch)
    };
    let (reports, second) = if case == SlowListing {
        let east = ec2::Aws::on(other, &task, clock, REGION, &ec2::envelope(REGION, 37888));
        let reports = run(&east, &|tag| east.running(tag));
        let stats = east.check(0, &reports[0]);
        (reports, stats)
    } else {
        let modal = modal::Modal::new(other, &task, clock);
        let reports = run(&modal, &|tag| modal.running(tag));
        let stats = modal.check(fault, &reports[0]);
        (reports, stats)
    };
    let report = &reports[0];
    let first = aws.check(usize::from(before_claim), report);
    let services = [(&WEST, &first, west), (&on, &second, other)];
    claims(report, RUN, services, case);
    if case == ConcurrentReap {
        let neighbor = &reports[1];
        claims(neighbor, NEIGHBOR, services, case);
        concurrent(report, neighbor);
        batch.trace(start + LATER, neighbor);
    }
    if case == SlowListing {
        assert_eq!(first.launches[0].id, second.launches[0].id);
    }
    check(report, case, &first.launches[0].id);
    timing(
        report,
        case,
        [&first, &second],
        start,
        scenario.core.teardown_due(),
    );
    *batch
        .mixed_providers
        .entry(format!("{case:?}"))
        .or_default() += 1;
    batch.record("mixed", (seed, first, second));
    batch.trace(start, report);
}

fn concurrent(report: &Simulation, neighbor: &Simulation) {
    let reap = observed_at(report, &Observation::Reaped);
    let admitted = [0, 1].map(|id| LATER + observed_at(neighbor, &Observation::Accept(id)));
    assert!(admitted[0] < reap && reap < admitted[1]);
    for id in [0, 1] {
        assert!(LATER + observed_at(neighbor, &Observation::Checkpoint(id)) < reap);
        assert!(LATER + observed_at(neighbor, &Observation::Delete(id)) > reap);
    }
    assert!(neighbor.outcome.as_ref().unwrap().result.is_ok());
    assert_eq!(neighbor.deleted.len(), 5);
}

struct Scenario<'a> {
    task: &'a task::Task,
    args: &'a Args,
    case: Case,
    start: Duration,
    seed: u64,
    core: decision::Core<'a>,
}

impl Scenario<'_> {
    fn drive(
        &self,
        providers: &provider::simulation::Providers<'_>,
        held: impl Fn(&str) -> [usize; 2],
        batch: &mut Batch,
    ) -> Vec<Simulation> {
        let Self {
            task,
            args,
            case,
            start,
            seed,
            ref core,
        } = *self;
        let fault = case.fault();
        let bodies = runtime::task::Bodies::new(&task.sources, args).unwrap();
        let mut inventories = case.inventories(core.teardown_due(), core.hard_end());
        let workflow = |tag: &str, start, fault, pause| SimulationRun {
            run: RunTag::try_from(tag.to_owned()).unwrap(),
            start,
            recovery: runtime::SimulationRecovery::ReapAfter(case.reap_after()),
            placed: &task.placed,
            bodies: &bodies,
            schedule: Schedule {
                seed,
                fault,
                reap: None,
            },
            outputs: outputs(),
            script: SimulationScript::Paced(pause),
        };
        let mut runs = vec![workflow(RUN, start, fault, Duration::from_millis(20))];
        if case == ConcurrentReap {
            runs.push(workflow(
                NEIGHBOR,
                start + LATER,
                Some(SimulationFault::DelayAdmission(Duration::from_millis(200))),
                Duration::from_millis(200),
            ));
        }
        let reports = runtime::simulate_schedule(providers, runs.len(), |now, submissions| {
            if now.is_zero() {
                submissions.append(&mut runs);
            } else {
                let (at, expected) = inventories.pop_front().unwrap();
                assert!(now >= start + at);
                let found = held(RUN);
                assert_eq!(found, expected, "{case:?} at {at:?}");
                batch.record("inventory", (seed, RUN, now, found));
                if case == ConcurrentReap {
                    let other = held(NEIGHBOR);
                    assert_eq!(other, [1, 1], "neighbor inventory at {at:?}");
                    batch.record("inventory", (seed, NEIGHBOR, now, other));
                }
            }
            inventories.front().map(|(at, _)| start + *at)
        })
        .unwrap();
        assert_eq!(inventories, VecDeque::new());
        reports.into_iter().collect::<Result<Vec<_>, _>>().unwrap()
    }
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
        SlowConfirmation => other.visibility = Visibility::SlowReply,
        LateCommit => {
            west.visibility = Visibility::SlowCommit;
            other.visibility = Visibility::SlowCommit;
        }
        ExpiredLaunch | Unprotected => {
            if case == Unprotected {
                west.visibility = Visibility::StalledBoot;
            }
            other.visibility = Visibility::SlowCommit;
        }
        LostDriver | ConcurrentReap | GuestTimer => {}
        BackupTimer => west.visibility = Visibility::MissedPoweroff,
        AgedOut => {
            west.visibility = Visibility::Forgotten;
            other.visibility = Visibility::Forgotten;
        }
        PostVerdict => other.visibility = Visibility::Forgotten,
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

pub(super) fn outputs() -> Vec<Vec<SimulationCall>> {
    ["1010\n", "1000\n"]
        .map(|answer| {
            vec![
                SimulationCall::submit(Name::from_static("final"), b"draft".to_vec(), false),
                SimulationCall::submit(Name::from_static("final"), answer.into(), true),
            ]
        })
        .into()
}

pub(super) fn prepare(
    seed: u64,
    batch: &mut Batch,
    args: &Args,
    offers: [(Name, task::Offer); 2],
) -> task::Task {
    let [first, second] = offers.each_ref().map(|(name, _)| name.clone());
    let task = Workload {
        profile: Profile::Boundary,
        agents: 2,
        missing_workspace: false,
        limit: 1024,
        deadline: 300,
        grace: 60,
    }
    .prepare(
        crate::competition(seed),
        args,
        BTreeMap::from(offers),
        |_, _, _| {},
    );
    batch.built(seed, &task);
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

fn claims(report: &Simulation, run: &str, services: [(&Name, &Stats, Cloud); 2], case: Case) {
    let inventory = record::inventory(&report.files, run);
    if case.pending() {
        let mut removals = record::removals(report);
        if matches!(case, ExpiredLaunch | Unprotected) {
            let west = &services[0].1.launches[0];
            let record::Removal::Removed {
                provider,
                id,
                slots,
                ..
            } = removals.next().unwrap();
            assert_eq!(provider, WEST);
            assert_eq!(id, west.id);
            assert_eq!(slots, [slot(&west.name)]);
        }
        assert!(removals.next().is_none());
    }
    assert_eq!(
        record::released(report, &inventory),
        !case.pending(),
        "{case:?} {:?}",
        report.outcome
    );
    let mut launches = 0;
    for (provider, stats, cloud) in services {
        assert_eq!(stats.injected, cloud.fault != Fault::Clean);
        assert_eq!(stats.live, 0);
        assert_eq!(stats.deleted, stats.launches.len() as u64);
        let unresolved = *provider == MODAL && matches!(case, ExpiredLaunch | Unprotected);
        if unresolved {
            assert!(stats.lookup.attempts > 1);
            assert_eq!(stats.lookup.missed, stats.lookup.attempts);
        } else if *provider == MODAL && case == LateCommit {
            assert_eq!(stats.lookup.attempts, 2);
            assert_eq!(stats.lookup.missed, 1);
        } else {
            let lost = matches!(case.fault(), Some(SimulationFault::CrashAfterDispatch(_)));
            assert_eq!(
                stats.lookup.attempts,
                u64::from(lost || cloud.lost_launch())
            );
        }
        for launch in stats.launches.iter().filter(|launch| launch.run == run) {
            launches += 1;
            let slot = slot(&launch.name);
            if unresolved {
                assert!(
                    matches!(&inventory.slots[slot], ownership::Receipt::Launch { provider: on, launch: pending } if on == provider && pending == &launch.name)
                );
                continue;
            }
            assert_eq!(
                record::assigned(&inventory.slots[slot]),
                (provider, launch.id.as_str())
            );
        }
    }

    assert_eq!(launches, inventory.slots.len());
    assert_eq!(
        record::settled(&report.files, run, || inventory),
        !case.pending()
    );
}

fn check(report: &Simulation, case: Case, first: &str) {
    use Observation::Deleted;
    let judge = report
        .trace
        .iter()
        .position(|(_, e)| matches!(e, Observation::Create { id: 2, .. }));
    if case == PostVerdict {
        assert!(report.outcome.as_ref().unwrap().result.is_ok());
        let before = report.before_reap.as_ref().unwrap();
        let path = Path::new("outcome.json");
        assert_eq!(report.files[path], before[path]);
        assert!(report.cleanup_error.is_some());
    } else if case == LostDeletion || case.fault().is_some() {
        assert!(report.outcome.is_err() && judge.is_none());
        assert!(
            !report
                .events
                .iter()
                .any(|(_, event, _)| matches!(event, decision::Event::CallStarted { .. }))
        );
        if case.fault().is_some() && !case.pending() {
            observed_at(report, &Observation::Reaped);
        }
        return;
    }
    let outcome = report.outcome.as_ref().unwrap();
    let failed = failed_agent(report, case);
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
    let observed =
        5 - usize::from(failed.is_some()) - usize::from(case == MalformedId || case == PostVerdict);
    assert_eq!(report.deleted.len(), observed);
}

fn failed_agent(report: &Simulation, case: Case) -> Option<(usize, &'static str)> {
    use Observation::{Accept, Console, Inspect};
    let at = |event| observed_at(report, &event);
    match case {
        WrongInstance => Some((0, "identity document")),
        MalformedId => Some((0, "invalid reply")),
        WrongGrant => Some((1, "registration grant")),
        SlowListing => {
            assert!(at(Inspect(0)) < at(Inspect(1)));
            assert!(at(Console(1)) < at(Accept(0)));
            Some((1, "ended before it met the gateway"))
        }
        _ => None,
    }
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
    let [early, late] = if matches!(case, Ec2First | SlowConfirmation) {
        [0, 1]
    } else {
        [1, 0]
    };
    assert!(at(Deleted(early)) < at(Deleted(late)));
    assert!(at(Deleted(3)) < at(Accept(4)));
}

fn timing(report: &Simulation, case: Case, peers: [&Stats; 2], start: Duration, end: Duration) {
    let at = |event| start + observed_at(report, &event);
    let work = |peer: usize, change| effect(peers[peer], change);
    if matches!(case, Ec2First | ModalFirst | SlowConfirmation) {
        released(
            report,
            case,
            start,
            peers.map(|peer| effect(peer, Change::Ended(End::Deleted))),
        );
    }
    let Some(fault) = case.fault() else {
        return;
    };
    let lost = at(Observation::Injected(fault));
    let recovered = start
        + report
            .trace
            .iter()
            .find(|(_, event)| matches!(event, Observation::Recovered { .. }))
            .unwrap()
            .0;
    assert!(recovered >= lost + case.reap_after());
    if matches!(fault, SimulationFault::CrashAfterDispatch(_)) {
        for i in [0, 1] {
            let created = work(i, Change::Created);
            assert!(lost < created);
            assert_eq!(recovered < created, case == LateCommit);
        }
    }
    match case {
        GuestTimer | AgedOut | ExpiredLaunch => {
            assert_eq!(work(0, Change::Ended(End::Poweroff)), start + end);
        }
        BackupTimer => {
            let minute = peers[0]
                .effects
                .iter()
                .find_map(|event| match event.change {
                    Change::Armed(at) => Some(at),
                    _ => None,
                })
                .unwrap();
            let stopped = work(0, Change::Ended(End::Scheduler));
            assert!(
                minute >= start + end
                    && stopped > minute
                    && stopped < minute + Duration::from_mins(1)
            );
        }
        Unprotected => assert!(work(0, Change::Ended(End::Deleted)) > recovered),
        _ => {}
    }
    if matches!(
        case,
        GuestTimer | BackupTimer | AgedOut | ExpiredLaunch | Unprotected
    ) {
        let stopped = work(1, Change::Ended(End::Timeout));
        assert!(lost < stopped && stopped < recovered);
        assert_eq!(
            stopped > start + end,
            matches!(case, ExpiredLaunch | Unprotected)
        );
    }
    if matches!(case, AgedOut | PostVerdict) {
        forgotten(report, case, peers, recovered);
    }
}

fn effect(stats: &Stats, change: Change) -> Duration {
    stats
        .effects
        .iter()
        .find(|event| event.id == stats.launches[0].id && event.change == change)
        .unwrap()
        .at
}

fn released(report: &Simulation, case: Case, start: Duration, ended: [Duration; 2]) {
    let at = |event| start + observed_at(report, &event);
    let [early, late] = if case == Ec2First { [0, 1] } else { [1, 0] };
    assert!(ended[early] < ended[late]);
    let judge = Observation::Dispatch(Name::from_static("job-0"));
    let index = |event| report.trace.iter().position(|(_, e)| *e == event).unwrap();
    for (slot, ended) in [(0, ended[0]), (1, ended[1])] {
        assert!(at(Observation::Delete(slot)) <= ended && ended <= at(Observation::Deleted(slot)));
        let receipt = index(Observation::ReleaseRecorded(slot));
        assert!(index(Observation::Deleted(slot)) < receipt);
        assert!(receipt < index(Observation::FinishWork));
    }
    assert!(index(Observation::FinishWork) < index(judge));
    if case == SlowConfirmation {
        assert!(at(Observation::Deleted(1)) > start + Duration::from_millis(150));
    }
}

fn forgotten(report: &Simulation, case: Case, peers: [&Stats; 2], recovered: Duration) {
    let pending = if case == AgedOut {
        BTreeSet::from([0, 1])
    } else {
        BTreeSet::from([2])
    };
    assert_eq!(report.live, pending);
    for (index, peer) in peers.iter().enumerate() {
        for launch in &peer.launches {
            // The Modal agent's row can age out after its receipt is durable.
            let forgotten = peer.effects.iter().any(|event| {
                event.id == launch.id && event.change == Change::Forgotten && event.at < recovered
            });
            assert_eq!(forgotten, case == AgedOut || index == 1);
        }
    }
}
