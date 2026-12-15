use std::path::Path;

use decision::Event;
use runtime::{Observation, Simulation, SimulationFault, Stopped};
use schema::ir::Name;
use schema::sandbox::op::TransferEnd;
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
    let report = transfer(&provider(), None).unwrap();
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
    model: &containerd_provider::Simulated,
    fault: Option<SimulationFault>,
) -> Result<Simulation, Stopped> {
    let report = super::fixture(Setup::Transfer, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(model),
            super::schedule(7, fault),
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
    let baseline = transfer(&provider(), None).unwrap();
    let at = baseline
        .trace
        .iter()
        .filter_map(|(at, event)| matches!(event, Observation::Checkpoint(2)).then_some(*at))
        .nth(2)
        .unwrap();
    let report = transfer(&provider(), Some(SimulationFault::InterruptAfter(at))).unwrap();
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
        transfer(&model, None).unwrap()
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
