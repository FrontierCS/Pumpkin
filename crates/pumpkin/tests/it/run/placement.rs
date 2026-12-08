//! Placement with no engine or provider executable on PATH.

use std::fs;
use std::path::Path;
use std::process::Command;

use super::{A100, BUILDKIT, EC2, HELLO, Scratch, machine, write_example, write_hello};

fn offline(scratch: &Scratch, action: &str, entry: &str, config: &str) -> Command {
    let mut command = scratch.pumpkin(&[action, entry, "--config", config]);
    if action == "run" {
        command.args(["--sandboxd", "sandboxd", "--runs", "runs"]);
    }
    command.env("PATH", scratch.0.join("empty"));
    command
}

#[track_caller]
fn refused(mut command: Command) -> String {
    let output = command.output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{command:?}\n{stderr}");
    stderr
}

#[test]
fn containerd_host() {
    let scratch = Scratch::new();
    write_hello(&scratch, "test=placement");
    let local_cfg = machine(
        "unix:///run/buildkit/buildkitd.sock",
        Path::new("/run/containerd/containerd.sock"),
        "pumpkin",
    );
    scratch.write("containerd.toml", &local_cfg);
    let task = fs::read_to_string(scratch.0.join(HELLO)).unwrap();
    let needs = r#"{"cpu_millis": 500, "memory_bytes": 256 * MiB}"#;
    let task = task.replace(
        "load(\"//hello/count.star\"",
        "load(\"//hello/needs.star\", \"NEEDS\")\nload(\"//hello/count.star\"",
    );
    let task = task.replacen(needs, "NEEDS", 1);
    scratch.write(HELLO, &task);
    let write_needs = |needs| {
        scratch.write(
            "examples/hello/needs.star",
            &format!("\"\"\"Resources for the agent.\"\"\"\n\nNEEDS = {needs}\n"),
        );
    };
    write_needs(
        r#"{"cpu_millis": 128000, "memory_bytes": 256 * GiB, "cpu_features": ["avx512f"]}"#,
    );
    let check = || offline(&scratch, "check", HELLO, "containerd.toml");
    let output = check().output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    write_needs(
        r#"{"cpu_millis": 500, "memory_bytes": 256 * MiB, "gpu": {"count": 1, "model": "H100"}}"#,
    );
    scratch.write(
        HELLO,
        &task.replacen(
            needs,
            r#"{"cpu_millis": 500, "memory_bytes": 256 * MiB, "cpu_model": "EPYC"}"#,
            1,
        ),
    );
    let stderr = refused(check());
    assert!(
        stderr.contains("hello/needs.star:3:9: roles[0].needs"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hello/task.star:53:22: roles[1].needs"),
        "{stderr}"
    );
}

const CPU: &str =
    "classes.cpu = { cpu_millis = 1000, memory_bytes = 536870912, startup_seconds = 60 }";

#[test]
fn private_gateway() {
    let scratch = Scratch::new();
    write_hello(&scratch, "test=placement");
    scratch.write_sandboxd("sandboxd");
    scratch.write("ec2.toml", &format!("{BUILDKIT}\n{EC2}"));
    // Modal's smaller class takes every role. The unused EC2 provider needs no gateway.
    scratch.write("both.toml", &format!("{BUILDKIT}\n{EC2}\n{A100}\n{CPU}"));
    let output = offline(&scratch, "check", HELLO, "both.toml")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for action in ["check", "run"] {
        let stderr = refused(offline(&scratch, action, HELLO, "ec2.toml"));
        assert!(
            stderr.contains("`[gateway]` names no `private` address"),
            "{stderr}"
        );
    }
    assert!(!scratch.0.join("runs").exists());
}

#[test]
fn companions_and_asset_paths() {
    let scratch = Scratch::new();
    let cpu =
        "classes.cpu = { cpu_millis = 4000, memory_bytes = 4294967296, startup_seconds = 60 }";
    scratch.write("modal.toml", &format!("{BUILDKIT}\n{A100}\n{cpu}"));
    let files = ["task.star", "final.star", "Dockerfile"];
    write_example(&scratch, "companions", &files, "test=placement");
    let companions = "examples/companions/task.star";
    let local_cfg = machine(
        "unix:///run/buildkit/buildkitd.sock",
        Path::new("/run/containerd/containerd.sock"),
        "pumpkin",
    );
    scratch.write("containerd.toml", &local_cfg);
    let stderr = refused(offline(&scratch, "check", companions, "containerd.toml"));
    assert!(stderr.contains("holds no companions"), "{stderr}");

    let mut command = offline(&scratch, "check", companions, "modal.toml");
    command.args(["--arg", "cpu_millis=32", "--arg", "companions=2"]);
    let stderr = refused(command);
    assert!(stderr.contains("declare at most 1 companion"), "{stderr}");

    write_example(&scratch, "assets", &files, "test=placement");
    let assets = "examples/assets/task.star";
    let task = fs::read_to_string(scratch.0.join(assets)).unwrap();
    scratch.write(assets, &task.replace("/opt/model", "/__modal/weights"));
    let stderr = refused(offline(&scratch, "check", assets, "modal.toml"));
    assert!(
        stderr.contains("holds no asset at `/__modal/weights`"),
        "{stderr}"
    );
}
