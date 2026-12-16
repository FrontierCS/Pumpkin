use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use decision::{Action, Event, JobId, LeaseId, PayloadRef, WorkEnd};
use runtime::{Observation, Simulation, SimulationFault as Fault, Stopped};
use schema::frame;
use schema::ir::Name;
use schema::sandbox::op::{CallReply, CommandEnd, JobState, OpReply, OutputReply, Receipt};
use schema::sandbox::{ExitStatus, FromSandbox, Hello};
use serde::Deserialize;
use serde_json::{Value, json};

use super::task::ROLES;

pub(super) fn timed_out(report: &Simulation, lease: LeaseId, runner: u64) -> Event {
    let mut times = report
        .events
        .iter()
        .filter_map(|(at, event, _)| match event {
            Event::LeaseReady { lease: id } | Event::CommandEnded { lease: id, .. }
                if *id == lease =>
            {
                Some(*at)
            }
            _ => None,
        });
    let ready = times.next().unwrap();
    assert_eq!(
        times.next().unwrap().checked_sub(ready).unwrap().as_secs(),
        1
    );
    for output in ["stdout", "stderr"] {
        let path = format!("leases/{}/log/0/command.{output}", lease.0);
        assert_eq!(report.files[Path::new(&path)], b"");
    }
    let mut wire = Vec::new();
    for (_, event) in &report.trace {
        if let Observation::Read(id, bytes) = event
            && *id == runner
        {
            wire.extend_from_slice(bytes);
        }
    }
    let mut input = wire.as_slice();
    frame::read::<Hello>(&mut input).unwrap().unwrap();
    let exits = std::iter::from_fn(|| frame::read::<FromSandbox>(&mut input).unwrap()).filter_map(
        |(message, _)| match message {
            FromSandbox::Exited { status, .. } => Some(status),
            _ => None,
        },
    );
    assert!(exits.eq([ExitStatus::Signal(9)]));
    Event::CommandEnded {
        lease,
        command: 0,
        end: CommandEnd::TimedOut,
        stdout: String::new(),
        stderr: String::new(),
    }
}

pub(super) fn asset(report: &Simulation, fetched: bool) {
    let log = &report.files[Path::new("log.jsonl")];
    let line = log.split(|&b| b == b'\n').nth(1).unwrap();
    let receipt: Value = serde_json::from_slice(line).unwrap();
    assert_eq!(
        receipt["event"],
        json!({
            "kind": "asset_published",
            "provider": "sim",
            "digest": "sha256:f2fcc3eadaeb58d104d41c3da9fa072d6bb68ff503db72a67d474ecb3fbf4814",
            "fetched": fetched,
            "took_ns": "0",
        })
    );
}

pub(super) fn log(report: &Simulation, fault: Option<Fault>) -> &[u8] {
    let path = Path::new("log.jsonl");
    if fault == Some(Fault::InterruptAsset) {
        assert_eq!(
            report.outcome,
            Err(Stopped::Interrupted(runtime::Signal::Term))
        );
        assert!(matches!(
            report.trace.as_slice(),
            [(_, Observation::Injected(Fault::InterruptAsset))]
        ));
        assert_eq!(report.events, []);
        assert!(report.sandboxes.is_empty());
        assert!(report.live.is_empty());
        assert_eq!(report.deleted, Vec::<u64>::new());
        assert!(!report.files.contains_key(path));
        return &[];
    }
    let log = &report.files[path];
    assert!(log.ends_with(b"\n"));
    if report.outcome.is_ok() {
        assert_eq!(log.len(), report.durable);
    }
    log
}

// A zero-grace freeze can kill the caller between sandboxd receiving a
// durable acknowledgement and the caller reading its local socket.
pub(super) fn final_replies(
    report: &Simulation,
    work: super::Workload,
    finalized: Vec<u64>,
) -> usize {
    let agents = &report.outcome.as_ref().unwrap().agents;
    let pending = unread(report, work, finalized);
    for &slot in &pending {
        assert_eq!(
            agents[usize::try_from(slot).unwrap()].work_end,
            WorkEnd::Finalized
        );
    }
    pending.len()
}

// On a stopped run the outcome has no agent table. Verify the receipt
// against the durable log and the actual selection delivered to the judge.
pub(super) fn stopped_final(report: &Simulation, work: super::Workload) -> usize {
    #[derive(Deserialize)]
    struct Line {
        #[serde(default)]
        actions: Vec<Value>,
    }

    assert_eq!(work.agents, 1);
    assert_eq!(work.grace, 0);
    let (digest, body) = report.payloads.first_key_value().unwrap();
    let payload = PayloadRef {
        digest: digest.clone(),
        size: body.len() as u64,
    };
    let selections = report
        .events
        .iter()
        .flat_map(|(_, _, actions)| actions)
        .filter_map(|action| match action {
            Action::StartFinalCall { selections, .. } => Some(selections),
            _ => None,
        })
        .flatten()
        .map(|(_, selected)| selected.as_ref().unwrap());
    assert!(selections.eq([&payload]));

    let receipt = OpReply::<JobId>::Call(CallReply::Output(OutputReply {
        returned: Receipt::Accepted,
        remaining_seconds: 0,
    }));
    let expected = json!({"kind":"reply","reply":receipt});
    let log = &report.files[Path::new("log.jsonl")][..report.durable];
    let submitted = serde_json::Deserializer::from_slice(log)
        .into_iter::<Line>()
        .flat_map(|line| line.unwrap().actions)
        .filter(|action| *action == expected);
    assert_eq!(submitted.count(), 1);
    unread(report, work, [0]).len()
}

fn unread(
    report: &Simulation,
    work: super::Workload,
    finalized: impl IntoIterator<Item = u64>,
) -> BTreeSet<u64> {
    let mut sent = BTreeSet::new();
    let mut pending = BTreeSet::new();
    let mut closed = BTreeSet::new();
    for (_, event) in &report.trace {
        match *event {
            Observation::FinalAck { slot, remaining } => {
                assert_eq!(remaining, work.grace.min(work.deadline - 1));
                assert!(!closed.contains(&slot));
                assert!(sent.insert(slot) && pending.insert(slot));
            }
            Observation::OutputRead {
                slot,
                receipt: Some(Receipt::Accepted),
                ..
            } => {
                assert!(!closed.contains(&slot) && pending.remove(&slot));
            }
            Observation::Close(slot) => {
                closed.insert(slot);
            }
            _ => {}
        }
    }
    assert!(sent.into_iter().eq(finalized));
    for &slot in &pending {
        assert_eq!(work.grace, 0);
        assert!(closed.contains(&slot));
    }
    pending
}

pub(super) fn shared(
    report: &Simulation,
    judge: super::Judge,
    bytes: &[u8],
    batch: &mut super::Batch,
) {
    let completed = check_job_replies(report, bytes, batch);
    let board = judge.slot - 1;
    let files = &report.sandboxes[&board];
    assert_eq!(files[Path::new("/workspace/message")], bytes);
    assert!(!files.contains_key(Path::new("/pumpkin/.stdin/input")));
    assert_eq!(
        report.files[Path::new("jobs/0/log/0/command.stdout")],
        bytes
    );
    assert_eq!(report.files[Path::new("jobs/1/got/1/message")], bytes);
    let mut events = report
        .events
        .iter()
        .map(|(_, event, _)| event)
        .filter(|event| {
            matches!(
                event,
                Event::CallStarted { .. }
                    | Event::CallReturned { .. }
                    | Event::CallTornDown { .. }
                    | Event::SharedTornDown { .. }
            )
        });
    for number in 0..completed {
        let job = JobId(number);
        assert_eq!(events.next(), Some(&Event::CallStarted { job }));
        assert!(matches!(events.next(), Some(Event::CallReturned {job: id, ..}) if *id == job));
        assert_eq!(events.next(), Some(&Event::CallTornDown { job }));
    }
    assert!(matches!(events.next(), Some(Event::SharedTornDown { .. })));
    assert_eq!(
        events.next(),
        Some(&Event::CallStarted {
            job: JobId(judge.job)
        })
    );
    let mut trace = report.trace.iter().map(|(_, event)| event);
    assert!(trace.any(|event| *event == Observation::Deleted(board)));
    assert!(trace.any(|event| *event == Observation::FinishWork));
    assert!(trace.any(|event| matches!(event, Observation::Create {id, ..} if *id == judge.slot)));
    batch.shared_jobs += completed;
}

fn check_job_replies(report: &Simulation, bytes: &[u8], batch: &mut super::Batch) -> u64 {
    let mut read = BTreeSet::new();
    let mut ended = BTreeSet::new();
    let mut waits = Vec::new();
    for (_, event) in &report.trace {
        match event {
            Observation::JobRead(job) => assert!(read.insert(*job)),
            Observation::JobEnded(job) => assert!(ended.insert(*job)),
            Observation::JobWait { job, pending } => {
                assert!(read.contains(job));
                assert_eq!(*pending, !ended.contains(job));
                if *job == 1 {
                    assert!(!pending);
                }
                waits.push(*job);
            }
            _ => {}
        }
    }
    assert_eq!(waits, [0, 1]);
    assert_eq!(ended, BTreeSet::from([0, 1]));
    assert_eq!(read, ended);
    let text = std::str::from_utf8(bytes).unwrap();
    let expected = [json!({"author":"solver","echo":text}), json!({"read":text})];
    let mut admitted = 0;
    let mut busy = 0;
    let mut inspectors = 0;
    let mut completed = BTreeSet::new();
    for reply in &report.replies {
        match reply {
            OpReply::Ops(ops) => {
                assert_eq!(ops.role.as_str(), "solver");
                inspectors += 1;
            }
            OpReply::Call(CallReply::Job(job)) => {
                assert_eq!(job.job, admitted);
                assert_eq!(job.remaining.calls, Some(0));
                admitted += 1;
            }
            OpReply::Status(status) => {
                assert!(status.job < admitted && completed.insert(status.job));
                let JobState::Completed { returned, .. } = &status.state else {
                    unreachable!("expected a completed job, got {:?}", status.state);
                };
                assert_eq!(
                    json!(returned),
                    expected[usize::try_from(status.job).unwrap()]
                );
            }
            OpReply::Refused { busy: true, .. } => {
                assert_eq!(admitted, 1);
                busy += 1;
            }
            _ => {}
        }
    }
    check_retries(report, busy);
    batch.busy_retries += busy as u64;
    assert_eq!(inspectors, 2);
    assert_eq!(admitted, 2);
    assert_eq!(completed, ended);
    admitted
}

fn check_retries(report: &Simulation, busy: usize) {
    let mut calls = report
        .events
        .iter()
        .filter_map(|(at, event, _)| match event {
            Event::OpArrived {
                request: decision::Request::Call { function, .. },
                ..
            } if function.as_str() == "recall" => Some(*at),
            _ => None,
        });
    let mut sent = calls.next().unwrap();
    for attempt in 0..busy {
        let next = calls.next().unwrap();
        let millis = [100, 200, 400, 800, 1600]
            .get(attempt)
            .copied()
            .unwrap_or(2000);
        assert!(next >= sent + std::time::Duration::from_millis(millis));
        sent = next;
    }
    assert!(calls.next().is_none());
}

pub(super) fn settled(
    files: &BTreeMap<PathBuf, Vec<u8>>,
    run: &str,
    inventory: impl FnOnce() -> ownership::Snapshot,
) -> bool {
    let get = |name: &str| files.get(Path::new(name)).map(Vec::as_slice);
    runtime::settled(
        run,
        get("outcome.json"),
        || Ok(inventory()),
        get("reaps.jsonl").unwrap_or_default(),
    )
    .unwrap()
}

pub(super) fn inventory(files: &BTreeMap<PathBuf, Vec<u8>>, run: &str) -> ownership::Snapshot {
    let bytes = &files[Path::new(ownership::FILE)];
    ownership::Snapshot::read(run, bytes.as_slice()).unwrap()
}

pub(super) fn assigned(receipt: &ownership::Receipt) -> (&Name, &str) {
    let (ownership::Receipt::Pending { provider, id, .. }
    | ownership::Receipt::Created { provider, id, .. }) = receipt
    else {
        unreachable!("recovery must resolve every launch before recording its release")
    };
    (provider, id)
}

pub(super) fn unconfirmed<'a>(report: &Simulation, inventory: &'a ownership::Snapshot) -> &'a str {
    assert_eq!(report.live.len(), 1);
    let slot = *report.live.first().unwrap();
    assert!(!report.deleted.contains(&slot));
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::ReleaseRecorded(slot))
    );
    let mut remaining = inventory
        .slots
        .values()
        .filter(|entry| entry.deleted() != Some(true));
    let Some(ownership::Receipt::Created {
        id,
        provider,
        delete: Some(ownership::Deletion::Failed),
    }) = remaining.next()
    else {
        unreachable!("a failed delete must retain its ID")
    };
    assert!(remaining.next().is_none());
    let error = report
        .cleanup_error
        .as_ref()
        .or(report.outcome.as_ref().err())
        .unwrap()
        .to_string();
    assert!(
        error.contains(id) && error.contains(provider.as_str()),
        "{error}"
    );
    assert!(removals(report).next().is_none());
    id
}

pub(super) fn released(report: &Simulation, inventory: &ownership::Snapshot) -> bool {
    if !report.live.is_empty() || report.cleanup_error.is_some() {
        return false;
    }
    if inventory
        .slots
        .values()
        .any(|slot| slot.deleted().is_none())
    {
        return false;
    }
    let mut pending = outstanding(inventory);
    for Removal::Removed {
        provider,
        id,
        slots,
        ..
    } in removals(report)
    {
        for slot in slots {
            if pending.get(slot.as_str()).copied() == Some((&provider, id.as_str())) {
                pending.remove(slot.as_str());
            }
        }
    }
    pending.is_empty()
}

#[derive(Deserialize)]
#[serde(tag = "reaped", rename_all = "snake_case")]
pub(super) enum Removal {
    Removed {
        provider: Name,
        id: String,
        slots: Vec<String>,
        at_ns: String,
    },
}

pub(super) fn removals(report: &Simulation) -> impl Iterator<Item = Removal> {
    let lines = report
        .files
        .get(Path::new("reaps.jsonl"))
        .map_or("", |bytes| {
            assert!(bytes.ends_with(b"\n"));
            std::str::from_utf8(bytes).unwrap()
        });
    lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
}

fn outstanding(inventory: &ownership::Snapshot) -> BTreeMap<&str, (&Name, &str)> {
    inventory
        .slots
        .iter()
        .filter(|(_, receipt)| receipt.deleted() != Some(true))
        .map(|(slot, receipt)| (slot.as_str(), assigned(receipt)))
        .collect()
}

fn issued(report: &Simulation, after: &mut ownership::Snapshot, sent: usize) -> usize {
    let before = inventory(report.before_reap.as_ref().unwrap(), "simulation");
    let mut waiting = BTreeSet::new();
    for (_, event) in &report.trace {
        match event {
            Observation::Issued(slot) => {
                let key = format!("agents/{}", ROLES[usize::try_from(*slot).unwrap()]);
                let ownership::Receipt::Launch { launch, provider } = &before.slots[&key] else {
                    unreachable!("the driver crashed before learning any IDs");
                };
                assert_eq!(provider.as_str(), "sim");
                assert_eq!(launch.as_str(), format!("agent-{slot}"));
                assert!(waiting.insert(launch));
            }
            Observation::Dispatch(name) => assert!(waiting.remove(name)),
            _ => {}
        }
    }
    let claims = before.slots.len();
    assert_eq!(claims, sent + waiting.len());
    assert_eq!(after.slots.len(), claims);
    after.slots.retain(|slot, receipt| {
        let ownership::Receipt::Launch { launch, provider } = receipt else {
            return true;
        };
        assert!(
            matches!(&before.slots[slot], ownership::Receipt::Launch { launch: name, provider: on }
            if name == launch && on == provider)
        );
        waiting.remove(launch);
        let error = report.outcome.as_ref().unwrap_err().to_string();
        assert!(
            error.contains(&format!("launch `{launch}` is still pending on {provider}")),
            "{error}"
        );
        false
    });
    assert!(waiting.is_empty());
    claims
}

fn recovery_order(
    report: &Simulation,
    fault: Fault,
    claims: usize,
    published: bool,
    reap: Option<(runtime::ReapCrash, u64)>,
) {
    let mut events = report.trace.iter().map(|(_, event)| event);
    assert!(events.any(|event| *event == Observation::Injected(fault)));
    let mut lifecycle = events.filter(|event| {
        matches!(
            event,
            Observation::Create { .. }
                | Observation::Issued(_)
                | Observation::Dispatch(_)
                | Observation::Accept(_)
                | Observation::SandboxTurn(_)
                | Observation::Published
                | Observation::Recovered { .. }
                | Observation::ReapCrash(_)
        ) || reap.is_some() && matches!(event, Observation::Deleted(_))
    });
    assert_eq!(
        lifecycle.next(),
        Some(&Observation::Recovered { claims, published })
    );
    if let Some((at, id)) = reap {
        assert_eq!(lifecycle.next(), Some(&Observation::Deleted(id)));
        assert_eq!(lifecycle.next(), Some(&Observation::ReapCrash(at)));
        let claims = usize::from(at == runtime::ReapCrash::BeforeReceipt);
        // A lost run also has a durable outcome by the second restart.
        assert_eq!(
            lifecycle.next(),
            Some(&Observation::Recovered {
                claims,
                published: true
            })
        );
    }
    assert_eq!(lifecycle.next(), None);
}

pub(super) fn recovery(
    report: &Simulation,
    fault: Fault,
    pending: bool,
    reap: Option<(runtime::ReapCrash, u64)>,
) {
    let published = fault == Fault::CrashAfterVerdict;
    let mut inventory = inventory(&report.files, "simulation");
    let claims = match fault {
        Fault::CrashAfterDispatch(count) => issued(report, &mut inventory, count),
        _ => 1,
    };
    recovery_order(report, fault, claims, published, reap);
    assert!(report.live.is_empty());
    assert_eq!(report.outcome.is_ok(), published);
    let mut outstanding = outstanding(&inventory);
    let assigned = if matches!(fault, Fault::CrashAfterDispatch(_)) {
        inventory.slots.len()
    } else {
        claims
    };
    assert_eq!(outstanding.len(), assigned);
    assert_eq!(
        outstanding.values().collect::<BTreeSet<_>>().len(),
        assigned
    );
    if pending {
        assert!(
            report
                .outcome
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("is still pending")
        );
        assert!(!report.files.contains_key(Path::new("reaps.jsonl")));
        return;
    }
    for Removal::Removed {
        provider,
        id,
        slots,
        at_ns,
    } in removals(report)
    {
        at_ns.parse::<u64>().unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(
            outstanding.remove(slots[0].as_str()),
            Some((&provider, id.as_str()))
        );
    }
    assert!(outstanding.is_empty());
}

fn judge_deletion(report: &Simulation, judge: u64) {
    use Observation::{Close, Delete, Deleted, Published};

    let mut order = report.trace.iter().filter_map(|(_, event)| match event {
        Published => Some(event),
        Close(id) | Delete(id) | Deleted(id) if *id == judge => Some(event),
        _ => None,
    });
    for event in [Published, Close(judge), Delete(judge)] {
        assert_eq!(order.next(), Some(&event));
    }
    if report.cleanup_error.is_some() {
        assert_eq!(report.live, BTreeSet::from([judge]));
        let snapshot = inventory(&report.files, "simulation");
        assert_eq!(unconfirmed(report, &snapshot), "simulation.job-0");
    } else {
        assert_eq!(order.next(), Some(&Deleted(judge)));
        assert!(report.live.is_empty());
    }
    assert_eq!(order.next(), None);
}

pub(super) fn lifecycle(
    report: &Simulation,
    judge: u64,
    runners: impl Iterator<Item = u64>,
    missing: Option<usize>,
    fault: Option<Fault>,
) {
    judge_deletion(report, judge);
    let agents = &report.outcome.as_ref().unwrap().agents;
    let pending = report.cleanup_error.is_some();
    let expected = (0..judge)
        .filter(|id| Some(*id) != missing.map(|i| i as u64))
        .chain(runners);
    let mut deleted = report.deleted.clone();
    if !pending {
        assert_eq!(deleted.pop(), Some(judge));
    }
    deleted.sort_unstable();
    assert!(deleted.into_iter().eq(expected));
    let mut torn_down = BTreeSet::new();
    let mut shared = BTreeSet::new();
    let mut judging = false;
    for (_, event, actions) in &report.events {
        if let Event::AgentTornDown { agent } = event {
            assert!(!judging && torn_down.insert(agent));
        }
        if let Event::SharedTornDown { target } = event {
            assert!(!judging && shared.insert(target));
        }
        for action in actions {
            if let Action::StartFinalCall { selections, .. } = action {
                assert!(!judging);
                assert_eq!(torn_down.len(), agents.len());
                assert_eq!((shared.len() + torn_down.len()) as u64, judge);
                assert_eq!(selections.len(), agents.len());
                for ((agent, payload), expected) in selections.iter().zip(agents) {
                    assert_eq!(*agent, expected.agent);
                    assert_eq!(
                        payload.as_ref(),
                        expected.output.as_ref().map(|s| &s.payload)
                    );
                }
                judging = true;
            }
        }
    }
    assert!(judging);
    let mut events = report.events.iter().rev();
    if !pending && fault != Some(Fault::CrashAfterVerdict) {
        let snapshot = inventory(&report.files, "simulation");
        assert!(
            snapshot
                .slots
                .values()
                .all(|slot| slot.deleted() == Some(true))
        );
        assert!(
            matches!(events.next(), Some((_, Event::CallTornDown { .. }, actions)) if actions.is_empty())
        );
    }
    let (_, event, actions) = events.next().unwrap();
    assert!(matches!(&actions[..], [Action::Finish { .. }]));
    match &report.outcome.as_ref().unwrap().result {
        Ok(_) => assert!(matches!(event, Event::CallReturned { .. })),
        Err(_) => assert!(matches!(event, Event::CallFailed { .. })),
    }
}

pub(super) fn publication(report: &Simulation, prefix: &[u8], expected_job: u64) {
    #[derive(Deserialize)]
    struct Decision {
        event: Returned,
        actions: Vec<Value>,
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Returned {
        CallReturned { job: u64, returned: Value },
        CallFailed { job: u64, reason: String },
    }
    let line = prefix
        .strip_suffix(b"\n")
        .unwrap()
        .rsplit(|&b| b == b'\n')
        .next()
        .unwrap();
    let decision: Decision = serde_json::from_slice(line).unwrap();
    assert_eq!(decision.actions, [json!({"kind":"finish"})]);
    let result = &report.outcome.as_ref().unwrap().result;
    let verdict = match decision.event {
        Returned::CallReturned { job, returned } => {
            assert_eq!(job, expected_job);
            assert_eq!(
                runtime::returned_values(&returned).unwrap(),
                result.as_ref().unwrap().values()
            );
            json!({"kind":"returned","result":{"values":returned}})
        }
        Returned::CallFailed { job, reason } => {
            assert_eq!(job, expected_job);
            assert_eq!(
                result.as_ref().unwrap_err(),
                &decision::Failure::Error(reason.clone())
            );
            json!({"kind":"no_result","failure":{"kind":"error","reason":reason}})
        }
    };
    let agents: Vec<_> = report
        .outcome
        .as_ref()
        .unwrap()
        .agents
        .iter()
        .enumerate()
        .map(|(i, agent)| {
            let end = match &agent.work_end {
                WorkEnd::Deadline => json!({"kind":"deadline"}),
                WorkEnd::Finalized => json!({"kind":"finalized"}),
                WorkEnd::AgentFailed(reason) => json!({"kind":"agent_failed", "reason":reason}),
                WorkEnd::AgentExited(status) => json!({"kind":"agent_exited", "status":status}),
            };
            let mut row = json!({"role":ROLES[i], "output":agent.output, "work_end":end});
            if let Some(reason) = &agent.route_failure {
                row["route_failure"] = json!(reason);
            }
            row
        })
        .collect();
    let mut expected = json!({
        "state":"finished",
        "agents":agents,
        "verdict":verdict,
    });
    if let Some(Stopped::Failed(why)) = &report.cleanup_error {
        expected["cleanup"] = json!("pending");
        expected["cleanup_error"] = json!(why);
    }
    let recorded: Value = serde_json::from_slice(&report.files[Path::new("outcome.json")]).unwrap();
    assert_eq!(recorded, expected);
}
