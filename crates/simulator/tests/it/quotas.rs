use std::time::Duration;

use serde_json::{Value, json};
use stdx::process::{self, Bound, Echo, Environment, Run};

fn replay(seed: &str, count: &str) -> Value {
    let mut command = process::command(env!("CARGO_BIN_EXE_simulator"), Environment::Inherited);
    command.args(["--only", "quotas", "--seed", seed, "--count", count]);
    let output = process::run(
        &mut command,
        Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )
    .unwrap();
    let mut report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["quotas"].take()
}

#[test]
fn jobs_and_leases_across_grant_boundaries() {
    assert_eq!(
        replay("476", "14"),
        json!({
            "runs": 14,
            "scenarios": {
                "split": 3, "reopen": 1, "close_during_transfer": 1,
                "job_calls": 1, "job_time": 1, "shared_failure": 1, "hard_end": 1,
                "transfer_stopped": 1, "transfer_timed_out": 2, "transfer_expired": 1,
                "transfer_limit": 1,
            },
            "refusals": 86,
            "busy": 12,
            "leases_expired_together": 7,
            "retries_during_teardown": 0,
            "retries_with_runner": 0,
            "exact_timeout_reductions": 0,
        })
    );
}

#[test]
fn retries_before_and_after_target_teardown() {
    let released = replay("143", "1");
    assert!(released["retries_during_teardown"].as_u64().unwrap() > 0);
    let held = replay("25", "1");
    assert!(held["retries_with_runner"].as_u64().unwrap() > 0);
}

#[test]
fn a_later_call_spends_time_after_an_exact_timeout() {
    let report = replay("2034", "1");
    assert_eq!(report["scenarios"], json!({"job_with_lease": 1}));
    assert_eq!(report["exact_timeout_reductions"], 1);
}
