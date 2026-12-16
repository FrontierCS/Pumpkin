use std::time::Duration;

use serde_json::{Value, json};
use stdx::process::{self, Bound, Echo, Environment, Run};

fn replay(seed: u64, count: u64) -> Value {
    let mut command = process::command(env!("CARGO_BIN_EXE_simulator"), Environment::Inherited);
    command.args([
        "--only",
        "language",
        "--seed",
        &seed.to_string(),
        "--count",
        &count.to_string(),
    ]);
    let output = process::run(
        &mut command,
        Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )
    .unwrap();
    let mut batch: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(batch["count"], count);
    let language = batch["language"].take();
    assert_eq!(language["checked"], count);
    language
}

#[test]
fn expressions_and_typed_arguments() {
    let report = replay(0, 8);
    assert_eq!(report["files"], json!({"4":1, "5":4, "6":1, "7":2}));
    assert_eq!(report["executions"], json!({"success":2}));
    assert_eq!(report["int_min"], 2);
    assert_eq!(report["int_max"], 2);
    assert_eq!(report["default_text"], 2);
    assert_eq!(report["empty_text"], 2);
    assert_eq!(
        report["operations"],
        json!({"affine": 3, "floor": 2, "remainder": 5, "branch": 5, "sort": 8,
               "comprehension": 4, "union": 3, "float": 5, "keyword": 7, "json": 6})
    );
    assert_eq!(
        report["rejections"],
        json!({"duplicate_argument":1, "unknown_argument":1, "integer":1, "boolean":1,
               "private_load":1, "load_cycle":1})
    );
}

#[test]
fn source_and_evaluation_errors() {
    let report = replay(8, 8);
    assert_eq!(report["executions"], json!({"success":1,"max_depth":1}));
    assert_eq!(
        report["rejections"],
        json!({"missing_file":1, "syntax":1, "unknown_name":1, "recursion":1, "overflow":1, "bytes":1})
    );
}

#[test]
fn expression_limit() {
    assert_eq!(replay(33, 1)["rejections"], json!({"steps":1}));
}

#[test]
fn loading_a_body_and_calling_a_job_are_distinct_checks() {
    let report = replay(16, 8);
    assert_eq!(
        report["executions"],
        json!({"missing_argument":1, "payload_result":1})
    );
    assert_eq!(
        report["rejections"],
        json!({"nesting":1, "calls":1, "recipe":1, "body":1, "nonfinite":1, "keyword_type":1})
    );
}

#[test]
fn resource_and_final_body_limits() {
    let report = replay(24, 8);
    assert_eq!(report["longest_name"], 1);
    assert_eq!(
        report["executions"],
        json!({"final_caller":1, "result_depth":1})
    );
    assert_eq!(
        report["rejections"],
        json!({"caller_type":1, "memory":1, "payload":1, "role_name":1, "placement":1, "capacity":1})
    );
}

#[test]
fn the_sandbox_and_the_grant_enforce_different_byte_limits() {
    assert_eq!(replay(32, 1)["executions"], json!({"oversized_file": 1}));
    assert_eq!(replay(36, 1)["executions"], json!({"oversized_output": 1}));
}
