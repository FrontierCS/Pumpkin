//! Variations on the shared workflow fixture in IR form.

use serde_json::{Value, json};

use crate::workflow;

/// Sets a field on an existing object in the [`workflow`] fixture.
pub fn fixture_with(pointer: &str, value: Value) -> Value {
    let mut ir = workflow();
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let parent = ir.pointer_mut(parent).unwrap().as_object_mut().unwrap();
    parent.insert(key.to_owned(), value);
    ir
}

pub fn asset_file(path: &str, digit: char) -> Value {
    json!({
        "path": path, "url": format!("https://example.com/{digit}"), "size": 963,
        "sha256": format!("sha256:{}", digit.to_string().repeat(64)),
    })
}

pub fn holding(path: &str, files: Value) -> Value {
    let mut asset = json!({ "path": path });
    asset["files"] = files;
    fixture_with("/roles/1/assets", Value::Array(vec![asset]))
}

/// Adds a runner named `gpu` and gives the agent a grant to lease it.
pub fn leasing() -> Value {
    let mut ir = workflow();
    let mut runner = ir["roles"][1].clone();
    runner["name"] = json!("gpu");
    runner["image"] = json!(format!("sha256:{}", "3".repeat(64)));
    runner["runtime"] = json!({ "runner": { "cwd": "/work", "env": ["CUDA=1"] } });
    ir["roles"].as_array_mut().unwrap().push(runner);
    let grant = json!({ "name": "gpu", "session": {
        "runner": "gpu", "instances": 2, "instance_seconds": 900,
        "cumulative_seconds": 1200, "commands": 32, "transfer_bytes": 1_048_576,
    } });
    ir["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .insert(1, grant);
    ir
}

/// Adds companions to the runner in [`leasing`].
pub fn accompanied(companions: Value) -> Value {
    let mut ir = leasing();
    ir["roles"][3]["runtime"]["runner"]["companions"] = companions;
    ir
}

pub fn companion(name: &str, digit: char) -> Value {
    json!({
        "name": name, "image": format!("sha256:{}", digit.to_string().repeat(64)),
        "user": { "uid": 65532, "gid": 65532 }, "cwd": "/testbed", "env": ["PORT=8001"],
    })
}
