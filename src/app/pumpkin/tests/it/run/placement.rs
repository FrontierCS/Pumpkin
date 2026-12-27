use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use super::{A100, BUILDKIT, EC2, HELLO, Scratch, machine, write_example, write_hello};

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

const CPU: &str =
    "classes.cpu = { cpu_millis = 1000, memory_bytes = 536870912, startup_seconds = 60 }";

#[test]
fn provider_capabilities() {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;
    use std::num::NonZeroU64;

    use schema::workflow::Offers;

    let mut table =
        String::from("| Provider | GPUs | Assets | Companions |\n| --- | --- | --- | --- |\n");
    let mut row = |name, offers: &[Offers]| {
        let any = |has: fn(&Offers) -> bool| {
            if offers.iter().any(has) { "yes" } else { "no" }
        };
        let gpu = any(|o| o.gpu.is_some());
        let assets = any(|o| o.assets);
        let companions = any(|o| o.companions);
        writeln!(table, "| {name} | {gpu} | {assets} | {companions} |").unwrap();
    };
    let local = containerd_provider::HOST.offers(NonZeroU64::MIN, NonZeroU64::MIN, BTreeSet::new());
    row("Containerd", &[local]);

    for example in [EC2, A100] {
        let text = format!("{BUILDKIT}\n{example}");
        let config = config::parse(Path::new("pumpkin.toml"), &text).unwrap();
        let config::Execution::Remote { providers, .. } = config.execution else {
            panic!("expected remote providers");
        };
        for provider in providers.by_name().values() {
            let (name, classes) = match provider {
                config::RemoteKind::Ec2 { settings, .. } => ("EC2", settings.classes()),
                config::RemoteKind::Modal { settings, .. } => ("Modal", settings.classes()),
            };
            let offers: Vec<_> = classes.into_values().map(|class| class.offers).collect();
            row(name, &offers);
        }
    }
    let guide = include_str!("../../../../../../docs/providers.md");
    assert!(
        guide.contains(&table),
        "docs/providers.md lacks this table:\n{table}"
    );
}

#[test]
fn private_gateway() {
    let scratch = Scratch::new();
    write_hello(&scratch, "test=placement");
    scratch.write("ec2.toml", &format!("{BUILDKIT}\n{EC2}"));
    let both = format!("{BUILDKIT}\n{EC2}\n{A100}\n{CPU}");
    scratch.write("both.toml", &both);
    accepted(offline(&scratch, "check", HELLO, "both.toml"));
    for action in ["check", "run"] {
        let stderr = refused(offline(&scratch, action, HELLO, "ec2.toml"));
        assert!(
            stderr.contains("`[gateway]` names no `private` address"),
            "{stderr}"
        );
    }
    let task = fs::read_to_string(scratch.0.join(HELLO)).unwrap();
    scratch.write(
        HELLO,
        &task.replacen(NEEDS, &NEEDS.replace("500", "124"), 1),
    );
    for action in ["check", "run"] {
        let stderr = refused(offline(&scratch, action, HELLO, "both.toml"));
        assert!(
            stderr.contains("roles are placed on provider `aws`"),
            "{stderr}"
        );
    }
    scratch.write(
        "gateway.toml",
        &format!("{both}\n[gateway]\nprivate = \"172.31.0.10:7433\""),
    );
    accepted(offline(&scratch, "check", HELLO, "gateway.toml"));
    assert!(!scratch.0.join("runs").exists());
}

#[test]
fn modal_resource_limits() {
    let scratch = Scratch::new();
    write_hello(&scratch, "test=placement");
    let task = fs::read_to_string(scratch.0.join(HELLO)).unwrap();
    let memory = 512_u64 << 30;
    let a100 = A100.replace("85899345920", &memory.to_string());
    let classes = format!(
        "classes.large = {{ cpu_millis = 65000, memory_bytes = {memory}, startup_seconds = 60 }}\n\
         classes.tiny = {{ cpu_millis = 124, memory_bytes = 536870912, startup_seconds = 60 }}"
    );
    scratch.write("modal.toml", &format!("{BUILDKIT}\n{a100}\n{classes}"));
    let check = |needs: Value| {
        scratch.write(HELLO, &task.replacen(NEEDS, &needs.to_string(), 1));
        offline(&scratch, "check", HELLO, "modal.toml")
    };
    for (cpu, mib) in [
        (124, 128_u64),
        (125, 127),
        (64_001, 128),
        (125, (336 << 10) + 1),
        (124, 600 << 10),
    ] {
        let stderr = refused(check(json!({"cpu_millis": cpu, "memory_bytes": mib << 20})));
        let large = stderr.lines().find(|line| line.contains("`a100/large`:"));
        assert!(
            large.is_some_and(|line| line.contains("Modal CPU-only")),
            "{stderr}"
        );
        assert!(!stderr.contains("add a class"), "{stderr}");
        assert!(!stderr.contains("lower the role"), "{stderr}");
    }
    let gpu = json!({"count": 1, "model": "H100"});
    let needs = json!({"cpu_millis": 124, "memory_bytes": 128 << 20, "gpu": gpu});
    let stderr = refused(check(needs));
    assert!(!stderr.contains("Modal CPU-only"), "{stderr}");
    assert!(stderr.contains("add a class with 1 × `H100`"), "{stderr}");
    for needs in [
        json!({"cpu_millis": 125, "memory_bytes": 128 << 20}),
        json!({"cpu_millis": 64_000, "memory_bytes": 336_u64 << 30}),
        json!({
            "cpu_millis": 4000, "memory_bytes": memory,
            "gpu": {"model": "NVIDIA A100-SXM4-80GB", "count": 1},
        }),
    ] {
        accepted(check(needs));
    }
    scratch.write("modal.toml", &format!("{BUILDKIT}\n{A100}\n{CPU}"));
    let needs = json!({"cpu_millis": 1000, "memory_bytes": 400_u64 << 30});
    let stderr = refused(check(needs));
    let lower = "lower the role's `memory_bytes` to 536870912 (512.0 MiB), which `a100/cpu` offers";
    assert!(stderr.contains(lower), "{stderr}");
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
    assert!(stderr.contains("holds 1 companion"), "{stderr}");
    assert!(!stderr.contains("declare at most"), "{stderr}");

    let mut command = offline(&scratch, "check", companions, "modal.toml");
    command.args(["--arg", "cpu_millis=125", "--arg", "companions=4"]);
    let stderr = refused(command);
    assert!(stderr.contains("declare at most 3 companions"), "{stderr}");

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
