use std::path::Path;
use std::time::Duration;

use decision::Event;
use runtime::{Observation, Simulation, SimulationFault, Stopped, TreeOperation};
use schema::frame;
use schema::ir::Name;
use schema::sandbox::op::{Receipt, TransferEnd};
use schema::sandbox::{HelloReply, ToSandbox};
use serde_json::{Value, json};

use super::{AGENT_OUTPUT, Setup, assert_clean, provider};

pub(super) const BODY: &str = r#"
def copy(runner: Runner):
    runner.put("/workspace/source", "/work/input")
    runner.get("/work/input", "/workspace/output")

def final_call(target: Target, outputs):
    target.put("/workspace/source", outputs["agent"])
    target.with_runner("box", copy)
    return {"copy": target.get("/workspace/output/source")}
"#;

pub(super) fn runner(roles: &mut Vec<Value>) {
    let mut runner = roles[1].clone();
    runner["name"] = json!("worker");
    runner["image"] = json!(format!("sha256:{}", "3".repeat(64)));
    runner["runtime"] = json!({"runner":{"cwd":"/work"}});
    roles.push(runner);
    roles[1]["runtime"]["target"]["sessions"] = json!([{"name":"box","session":{
        "runner":"worker", "instances":1, "instance_seconds":60, "transfer_bytes":AGENT_OUTPUT.len()
    }}]);
}

#[test]
fn the_judge_copies_its_output_through_a_runner() {
    let report = transfer(7, &provider(), None).unwrap();
    assert_eq!(
        report.outcome.unwrap().result.unwrap().values(),
        [(Name::from_static("copy"), json!(AGENT_OUTPUT))]
    );
    assert_eq!(
        report.sandboxes[&2][Path::new("/work/input/source")],
        AGENT_OUTPUT.as_bytes()
    );
    let moved = TransferEnd::Moved {
        entries: 1,
        bytes: AGENT_OUTPUT.len() as u64,
    };
    let ends = report
        .events
        .iter()
        .filter_map(|(_, event, _)| match event {
            Event::TransferEnded { end, .. } => Some(end),
            _ => None,
        });
    assert!(ends.eq([&moved, &moved]));
    assert!(
        report
            .files
            .keys()
            .all(|path| !path.starts_with("leases/0/transfer"))
    );
}

fn transfer(
    seed: u64,
    model: &containerd_provider::Simulated,
    fault: Option<SimulationFault>,
) -> Result<Simulation, Stopped> {
    let report = super::fixture(Setup::Transfer, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(model),
            super::schedule(seed, fault),
            super::agent_calls(),
            runtime::SimulationScript::Direct,
        )
    })?;
    assert_eq!(model.daemon.fault.get(), None);
    assert_clean(&model.daemon.inventory());
    Ok(report)
}

#[test]
fn interrupting_a_runner_launch_preserves_the_signal_through_cleanup() {
    let baseline = transfer(7, &provider(), None).unwrap();
    let at = baseline
        .trace
        .iter()
        .filter_map(|(at, event)| matches!(event, Observation::Checkpoint(2)).then_some(*at))
        .nth(2)
        .unwrap();
    let report = transfer(7, &provider(), Some(SimulationFault::InterruptAfter(at))).unwrap();
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::CancelCreate(2))
    );
    assert_eq!(
        report.outcome.unwrap_err(),
        Stopped::Interrupted(runtime::Signal::Term)
    );
}

#[test]
fn a_lost_start_reply_preserves_a_final_failure_but_never_frees_a_runner() {
    use containerd::simulation::{Fault, Rpc};

    // The agent starts first, followed by the final target, then the runner.
    let lost_start = |skip| {
        let model = provider();
        model.daemon.fault.set(Some(Fault::After(Rpc::StartTask)));
        model.daemon.skip.set(skip);
        transfer(7, &model, None).unwrap()
    };
    let judge = lost_start(1);
    let outcome = judge.outcome.unwrap();
    assert!(outcome.result.is_err());
    assert!(outcome.agents[0].output.as_ref().unwrap().finalized);
    assert!(
        !judge
            .events
            .iter()
            .any(|(_, event, _)| matches!(event, Event::CallTornDown { .. }))
    );

    let report = lost_start(2);
    assert!(
        !report.events.iter().any(|(_, event, _)| matches!(
            event,
            Event::LeaseFailed { .. } | Event::LeaseEnded { .. }
        )),
        "the runner is still owned until the cleanup sweep"
    );
    let Err(runtime::Stopped::Failed(why)) = report.outcome else {
        panic!("an unresolved launch must stop the run");
    };
    assert!(why.contains("launch of lease-0 is unresolved"), "{why}");
}

fn faulted(fault: SimulationFault) -> Simulation {
    let report = transfer(7, &provider(), Some(fault)).unwrap();
    let injected = report.trace.iter().filter_map(|(_, event)| match event {
        Observation::Injected(fault) => Some(*fault),
        _ => None,
    });
    assert!(injected.eq([fault]));
    assert!(report.live.is_empty());
    assert!(
        report
            .files
            .keys()
            .all(|path| !path.starts_with("leases/0/transfer"))
    );
    report
}

fn no_destination(report: &Simulation) {
    let frames = report
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Write(2, bytes) => Some(bytes.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    let mut wire = frames.as_slice();
    assert_eq!(
        frame::read::<HelloReply>(&mut wire).unwrap().unwrap().0,
        HelloReply::Accepted
    );
    while let Some((message, _)) = frame::read::<ToSandbox>(&mut wire).unwrap() {
        assert!(!matches!(message, ToSandbox::Put { dir, .. } if dir.as_str() == "/work/input"));
    }
}

#[test]
fn a_rejected_source_never_opens_the_runner_destination() {
    let model = provider();
    let large = super::fixture(Setup::Transfer, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(7, None),
            vec![super::submit("submit", format!("{AGENT_OUTPUT}!"))],
            runtime::SimulationScript::Direct,
        )
        .unwrap()
    });
    assert_clean(&model.daemon.inventory());
    let failed = faulted(SimulationFault::FailTree(TreeOperation::Stage));
    for report in [large, failed] {
        no_destination(&report);
        assert!(report.outcome.unwrap().result.is_err());
        assert!(report.events.iter().any(|(_, event, _)| matches!(
            event,
            Event::TransferEnded {
                end: TransferEnd::Failed(_),
                ..
            }
        )));
        assert!(
            report
                .files
                .keys()
                .all(|path| !path.starts_with("leases/0/transfer"))
        );
    }
}

#[test]
fn a_buffered_end_cannot_answer_a_new_request_after_staging_stops() {
    use runtime::SimulationFault::{DelayTreeReply, FailTree};
    let stage = TreeOperation::Stage;
    for (fault, cause) in [
        (FailTree(stage), "the tree storage operation failed"),
        (
            DelayTreeReply(stage, Duration::from_secs(61)),
            "lease 0 ended (Expired)",
        ),
    ] {
        let report = transfer(2, &provider(), Some(fault)).unwrap();
        no_destination(&report);
        assert!(
            report
                .trace
                .iter()
                .any(|(_, event)| *event == Observation::Injected(fault))
        );
        let error = report.outcome.unwrap().result.unwrap_err();
        assert!(
            matches!(&error, decision::Failure::Error(why) if why.contains(cause)),
            "{error:?}"
        );
    }
}

#[test]
fn late_staging_replies_cannot_reopen_an_expired_lease() {
    for operation in [TreeOperation::Stage, TreeOperation::ReadStaged] {
        let delay = Duration::from_secs(61);
        let fault = SimulationFault::DelayTreeReply(operation, delay);
        let report = faulted(fault);
        let at = report
            .trace
            .iter()
            .find(|(_, event)| *event == Observation::Injected(fault))
            .unwrap()
            .0;
        let expired = report
            .events
            .iter()
            .find_map(|(time, event, _)| {
                matches!(
                    event,
                    Event::TransferEnded {
                        end: TransferEnd::Failed(_),
                        ..
                    }
                )
                .then_some(*time)
            })
            .unwrap();
        assert!(at < expired && expired < at + delay);
        assert!(report.trace.last().unwrap().0 >= at + delay);
        if operation == TreeOperation::Stage {
            no_destination(&report);
        }
        assert!(!report.sandboxes[&2].contains_key(Path::new("/work/input/source")));
        assert!(!report.events.iter().any(|(_, event, _)| matches!(
            event,
            Event::TransferEnded {
                end: TransferEnd::Moved { .. },
                ..
            }
        )));
        assert!(report.outcome.unwrap().result.is_err());
    }
}

#[test]
fn a_lost_tree_reply_stops_the_driver_without_reissuing_the_transfer() {
    for operation in [
        TreeOperation::LeaseLog,
        TreeOperation::Open,
        TreeOperation::Write,
        TreeOperation::Readback,
        TreeOperation::Stage,
        TreeOperation::ReadStaged,
    ] {
        let report = faulted(SimulationFault::LoseTreeReply(operation));
        assert!(report.outcome.is_err());
        assert!(
            !report
                .trace
                .iter()
                .any(|(_, event)| *event == Observation::Published)
        );
        assert_eq!(
            report
                .trace
                .iter()
                .filter(|(_, event)| *event == Observation::Tree(operation))
                .count(),
            1
        );
        assert_eq!(report.payloads.len(), 1);
    }
}

#[test]
fn a_local_tree_error_reaches_the_waiting_call() {
    for operation in [
        TreeOperation::LeaseLog,
        TreeOperation::Write,
        TreeOperation::Readback,
        TreeOperation::ReadStaged,
    ] {
        let report = faulted(SimulationFault::FailTree(operation));
        assert!(matches!(
            report.outcome.unwrap().result,
            Err(decision::Failure::Error(_))
        ));
        assert_eq!(report.deleted, [0, 2, 1]);
    }
    // The first collect is the exiting agent's optional output directory.
    let report = faulted(SimulationFault::FailTree(TreeOperation::Open));
    assert!(report.outcome.unwrap().result.is_ok());
    assert_eq!(
        report.files[Path::new("jobs/0/got/1/source")],
        AGENT_OUTPUT.as_bytes()
    );
}

#[test]
fn delayed_tree_io_preserves_the_complete_copy_in_both_directions() {
    for operation in [
        TreeOperation::Stage,
        TreeOperation::ReadStaged,
        TreeOperation::Write,
        TreeOperation::Readback,
    ] {
        let delay = Duration::from_secs(2);
        let fault = SimulationFault::DelayTree(operation, delay);
        let report = faulted(fault);
        let mut events = report.trace.iter();
        let (start, _) = events
            .find(|(_, event)| *event == Observation::Injected(fault))
            .unwrap();
        let (finished, _) = events
            .find(|(_, event)| *event == Observation::Tree(operation))
            .unwrap();
        assert!(*finished >= *start + delay);
        assert_eq!(
            report.outcome.unwrap().result.unwrap().values(),
            [(Name::from_static("copy"), json!(AGENT_OUTPUT))]
        );
        assert_eq!(
            report.sandboxes[&2][Path::new("/work/input/source")],
            AGENT_OUTPUT.as_bytes()
        );
    }
}

#[test]
fn a_second_agent_can_submit_while_the_first_collect_waits_for_disk() {
    super::fixture(Setup::Complete, 2, |placed, bodies| {
        let model = provider();
        let delay = Duration::from_secs(1);
        let fault = SimulationFault::DelayTree(TreeOperation::Open, delay);
        let other = "b".repeat(16_384);
        let report = runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(7, Some(fault)),
            vec![
                super::submit("submit", "one"),
                super::submit("answer1", other.as_str()),
            ],
            runtime::SimulationScript::Direct,
        )
        .unwrap();
        let mut events = report.trace.iter();
        let (start, _) = events
            .find(|(_, event)| *event == Observation::Injected(fault))
            .unwrap();
        let (read, _) = events
            .find(|(_, event)| {
                matches!(
                    event,
                    Observation::OutputRead {
                        slot: 1,
                        receipt: Some(Receipt::Accepted),
                        ..
                    }
                )
            })
            .unwrap();
        let (end, _) = events
            .find(|(_, event)| *event == Observation::Tree(TreeOperation::Open))
            .unwrap();
        assert!(start < read && *read < *start + delay && *start + delay <= *end);
        assert_eq!(
            report.files[Path::new("jobs/0/got/2/alternate1")],
            other.as_bytes()
        );
        assert!(report.outcome.unwrap().result.is_ok());
        assert_clean(&model.daemon.inventory());
    });
}

#[test]
fn a_late_capture_cannot_satisfy_teardown_or_resume_the_judge() {
    let delay = Duration::from_secs(121);
    let fault = SimulationFault::DelayTreeReply(TreeOperation::Readback, delay);
    let report = faulted(fault);
    let at = report
        .trace
        .iter()
        .find(|(_, event)| *event == Observation::Injected(fault))
        .unwrap()
        .0;
    let timeout = report
        .events
        .iter()
        .find_map(|(time, event, _)| matches!(event, Event::CallTimedOut { .. }).then_some(*time))
        .unwrap();
    assert!(at < timeout && timeout < at + delay);
    assert!(report.trace.last().unwrap().0 >= at + delay);
    assert_eq!(
        report.files[Path::new("jobs/0/got/1/source")],
        AGENT_OUTPUT.as_bytes()
    );
    assert!(report.outcome.unwrap().result.is_err());
    assert_eq!(report.deleted, [0, 2, 1]);
}

#[test]
fn an_unrelated_run_keeps_its_own_capture_after_a_storage_failure() {
    super::fixture(Setup::Complete, 1, |placed, bodies| {
        for fault in [
            SimulationFault::FailTree(TreeOperation::Write),
            SimulationFault::LoseTreeReply(TreeOperation::Readback),
        ] {
            let model = provider();
            let mut damaged = super::request(placed, bodies, "damaged", Duration::ZERO);
            damaged.schedule.fault = Some(fault);
            let start = Duration::from_millis(1);
            let other = super::request(placed, bodies, "other", start);
            let runs =
                runtime::simulate_runs(&super::task::single(&model), vec![damaged, other]).unwrap();
            let damaged = runs[0].as_ref().unwrap();
            let other = runs[1].as_ref().unwrap();
            let at = damaged
                .trace
                .iter()
                .find(|(_, event)| *event == Observation::Injected(fault))
                .unwrap()
                .0;
            assert!(start < at && at < start + other.trace.last().unwrap().0);
            assert!(
                !damaged
                    .outcome
                    .as_ref()
                    .is_ok_and(|outcome| outcome.result.is_ok())
            );
            assert_eq!(other.files[Path::new("jobs/0/got/1/agent")], b"other");
            assert!(other.outcome.as_ref().unwrap().result.is_ok());
            assert_eq!(other.cleanup_error, None);
            assert_clean(&model.daemon.inventory());
        }
    });
}
