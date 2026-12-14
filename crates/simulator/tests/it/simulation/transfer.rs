use std::path::Path;

use decision::Event;
use schema::ir::Name;
use schema::sandbox::op::TransferEnd;
use serde_json::{Value, json};

use super::{AGENT_OUTPUT, Setup, assert_clean, drive, provider};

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
    let model = provider();
    let report = drive(7, Setup::Transfer, &model, super::agent_calls()).unwrap();
    assert_clean(&model.daemon.inventory());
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
