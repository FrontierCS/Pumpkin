use std::time::Duration;

use serde_json::Value;
use stdx::process::{self, Bound, Echo, Environment, Run};

#[test]
fn each_refusal_has_a_placed_neighbor() {
    const COUNT: u64 = 256;
    let mut command = process::command(env!("CARGO_BIN_EXE_simulator"), Environment::Inherited);
    let count = COUNT.to_string();
    command.args(["--only", "offers", "--seed", "0", "--count", &count]);
    let output = process::run(
        &mut command,
        Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )
    .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let offers = &report["offers"];
    for field in ["accepted", "rejected"] {
        let total: u64 = offers[field]
            .as_object()
            .unwrap()
            .values()
            .map(|n| n.as_u64().unwrap())
            .sum();
        assert_eq!(total, COUNT, "{offers}");
    }
    reached(
        &offers["accepted"],
        &[
            "ec2/zen",
            "ec2/vector",
            "ec2/wide",
            "modal/h100",
            "modal/a100",
            "sim/container",
        ],
    );
    reached(
        &offers["rejected"],
        &[
            "cores",
            "instances",
            "transfer",
            "companion_limit",
            "host_flags",
            "host_gpu",
            "gpu_count",
            "gpu_surplus",
            "gpu_model",
            "mount",
            "assets",
            "empty",
        ],
    );
    reached(
        &offers["reserved_mounts"],
        &[
            "/etc/hosts",
            "/etc/resolv.conf/db",
            "/tmp",
            "/__modal",
            "/__modal/models",
        ],
    );
}

fn reached(counts: &Value, keys: &[&str]) {
    for &key in keys {
        assert!(
            counts[key].as_u64().is_some_and(|n| n > 0),
            "{key}: {counts}"
        );
    }
}
