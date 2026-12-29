use std::fs;
use std::path::Path;
use std::process::Command;

use super::{HELLO, Scratch, machine, write_hello};

fn offline(scratch: &Scratch, action: &str, entry: &str, config: &str) -> Command {
    let mut command = scratch.pumpkin(&[action, entry, "--config", config]);
    if action == "run" {
        command.args(["--runs", "runs"]);
    }
    command.env("PATH", scratch.0.join("empty"));
    command
}

#[track_caller]
fn accepted(mut command: Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[track_caller]
fn refused(mut command: Command) -> String {
    let output = command.output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{command:?}\n{stderr}");
    stderr
}

const NEEDS: &str = r#"{"cpu_millis": 500, "memory_bytes": 256 * MiB}"#;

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
    let task = task.replace(
        "load(\"//hello/count.star\"",
        "load(\"//hello/needs.star\", \"NEEDS\")\nload(\"//hello/count.star\"",
    );
    let task = task.replacen(NEEDS, "NEEDS", 1);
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
    accepted(check());

    write_needs(
        r#"{"cpu_millis": 500, "memory_bytes": 256 * MiB, "gpu": {"count": 1, "model": "H100"}}"#,
    );
    scratch.write(
        HELLO,
        &task.replacen(
            NEEDS,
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
        stderr.contains("hello/task.star:47:22: roles[1].needs"),
        "{stderr}"
    );
}
