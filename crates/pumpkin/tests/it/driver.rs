use std::fs::{self, File, TryLockError};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use containerd_provider::Reached;
use expect_test::expect;
use provider::{RunTag, Sweep as _};
use serde_json::Value;
use test_support::{containerd_namespace, containerd_socket, ctr, sandboxd};

use super::{
    BUILDKIT, Scratch, Step, check, containers, files, invocation, local_machine, poll, ran,
    record, report, sandboxes, signal, with_room, workflow,
};

struct Cleanup<'a> {
    containers: &'a Reached,
    runs: PathBuf,
}

// Kills the drivers and removes the containers that a failed test would leave in containerd.
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let Ok(entries) = fs::read_dir(&self.runs) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(driver) = live_driver(&entry.path()) {
                let _ = signal("KILL", driver);
            }
            let Ok(tag) = RunTag::try_from(id) else {
                continue;
            };
            if let Ok(listed) = self.containers.list(&tag) {
                let ids: Vec<_> = listed.into_iter().map(|listed| listed.id).collect();
                let _ = self.containers.delete(&tag, &ids);
            }
        }
    }
}

fn unlocked(dir: &Path) {
    // A driver's main thread shows as ended, a zombie, while another thread may still be exiting,
    // holding the descriptors and so the lock.
    poll(|| Some(()).filter(|()| live_driver(dir).is_none()));
}

fn live_driver(dir: &Path) -> Option<i64> {
    let pid = File::open(dir.join("driver.pid")).ok()?;
    // A live driver holds an exclusive lock on its pid file; a stale file is unlocked.
    let held = matches!(pid.try_lock_shared(), Err(TryLockError::WouldBlock));
    let text = fs::read_to_string(dir.join("driver.pid")).ok()?;
    text.trim().parse().ok().filter(|_| held)
}

// An emulator such as Rosetta, as Lima registers it, gives the driver the executable's path as its
// `argv[0]`, as this command does.
#[test]
fn known_by_its_command() {
    let scratch = Scratch::new();
    let id = "20261123-120000-0a000001";
    let driver = scratch.pumpkin(&["driver", "1", id, "operator", "--", "run", "task.star"]);
    check(
        &scratch,
        [driver],
        false,
        &[],
        &expect![[r#"
            $ pumpkin driver 1 20261123-120000-0a000001 operator -- run task.star
            exit status: Some(1)
            pumpkin: `run` ended before its driver asked to end with it"#]],
    );
}

#[test]
#[ignore = "needs containerd and BuildKit: run cargo xtask live containerd"]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the run's steps and their snapshot"
)]
fn lost_on_containerd() {
    let scratch = Scratch::new();
    let sandboxd = sandboxd().into_os_string().into_string().unwrap();
    let socket = containerd_socket();
    let namespace = containerd_namespace();
    let containers = containers(&socket, &namespace);
    scratch.write_task("sleeps", &workflow("", &["sleep", "300"]));
    scratch.write("pumpkin.toml", &local_machine());
    let _cleanup = Cleanup {
        containers: &containers,
        runs: scratch.0.join("runs"),
    };
    let temp = scratch.0.join("tmp");
    fs::create_dir(&temp).unwrap();
    let mut run = scratch.pumpkin(&["run", "sleeps/task.star", "--sandboxd", &sandboxd]);
    run.args(["--runs", "runs", "--config", "pumpkin.toml"]);
    run.env("TMPDIR", &temp);
    let invoked = invocation(&run);
    let output = with_room(&mut run);
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let (id, dir) = record(&stderr).unwrap();
    let tag = RunTag::try_from(id.to_owned()).unwrap();
    let record = scratch.0.join(dir);
    // Killed once the agent has started, which the summary's line of the agent needs.
    let log = || fs::read_to_string(record.join("log.jsonl")).unwrap_or_default();
    poll(|| Some(()).filter(|()| log().contains(r#""kind":"agent_started""#)));
    let listed = containers.list(&tag).unwrap();
    let agent = listed[0].id.as_str().to_owned();
    let driver = live_driver(&record).unwrap();
    assert!(signal("KILL", driver), "the driver is gone");
    unlocked(&record);
    let mut killed = vec![report(invoked, &output, &scratch.0, false)];
    killed.extend(sandboxes(&record));
    // Names only: the agent's socket goes once the agent connects, which the kill may precede.
    let sockets = fs::read_dir(scratch.0.join(dir).join("sockets")).unwrap();
    let mut sockets: Vec<_> = sockets.map(|entry| entry.unwrap().file_name()).collect();
    sockets.sort();
    killed.push(format!("its socket directories: {sockets:?}"));
    killed.push(format!("its temporary directory holds: {:?}", files(&temp)));
    let mut steps = vec![killed.join("\n")];
    let pumpkin = |args: &[&str]| ran(scratch.pumpkin(args), &scratch.0, false);
    steps.push(pumpkin(&["wait", id, "--runs", "runs"]));
    steps.push(pumpkin(&["cancel", id, "--runs", "runs"]));
    let ir = fs::read_to_string(record.join("ir.json")).unwrap();
    let ir: serde_json::Value = serde_json::from_str(&ir).unwrap();
    let digest = ir["roles"][0]["image"].as_str().unwrap();
    let client = containerd::Client::connect(&socket, &namespace).unwrap();
    let image = client.find_image_by_digest(digest).unwrap().unwrap();
    let unstarted = format!("pumpkin-unstarted-{id}");
    let mut create = ctr();
    create.args([
        "containers",
        "create",
        "--label",
        &format!("pumpkin.run={id}"),
        &image.name,
        &unstarted,
        "true",
    ]);
    let created = create.output().unwrap();
    assert!(created.status.success(), "{created:?}");
    steps.push(pumpkin(&["reap", "--runs", "runs"]));
    let left = containers.list(&tag).unwrap().len();
    steps.push(format!("containers left: {left}"));
    let shown = [
        (&sandboxd[..], "<sandboxd>"),
        (id, "<id>"),
        (&agent[..], "<the agent's container>"),
        (&unstarted[..], "<the unstarted container>"),
    ];
    check(
        &scratch,
        steps.into_iter().map(Step::Ran),
        false,
        &shown,
        &expect![[r#"
            $ TMPDIR=<scratch>/tmp pumpkin run sleeps/task.star --sandboxd <sandboxd> --runs runs --config pumpkin.toml
            exit status: Some(0)
            pumpkin: run <id> records into <scratch>/runs/<id>
            pumpkin: run <id> started
            pumpkin: to follow it: pumpkin wait --runs <scratch>/runs <id>
            pumpkin: to stop it: pumpkin cancel --runs <scratch>/runs <id>
            outcome.json: none
            printed the id alone: true
            agent `agent`'s sandbox, agents/agent/sandbox.json: {"id":"<container>","provider":"local"}
            its socket directories: ["agent-0"]
            its temporary directory holds: []
            $ pumpkin wait <id> --runs runs
            exit status: Some(1)
            pumpkin: run <id> started <t> after it was asked for, and ran <t>:
                   <t> agent on local/container, started at <t>
                sandboxes: 1 on local/container, <t> in all, 1 created, 0 deleted
            pumpkin: run <id> is lost: its driver ended without writing outcome.json, so nothing says how it ended; its record is <scratch>/runs/<id>
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs --config <scratch>/pumpkin.toml --sandboxd <sandboxd> <scratch>/sleeps/task.star
            pumpkin: to remove what it left: pumpkin cancel --runs <scratch>/runs <id>
            pumpkin: to remove what every run that has ended left: pumpkin reap --runs <scratch>/runs
            $ pumpkin cancel <id> --runs runs
            exit status: Some(0)
            pumpkin: run <id> left 1 sandbox on provider `local`, now removed: <the agent's container>
            pumpkin: run <id> left its socket directory, now removed: <scratch>/runs/<id>/sockets
            pumpkin: run <id> was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run <id> started <t> after it was asked for, and ran <t>:
                   <t> agent on local/container, started at <t>
                sandboxes: 1 on local/container, <t> in all, 1 created, 0 deleted
            pumpkin: run <id> failed: its driver ended without an outcome; its record is <scratch>/runs/<id>
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs --config <scratch>/pumpkin.toml --sandboxd <sandboxd> <scratch>/sleeps/task.star
            $ pumpkin reap --runs runs
            exit status: Some(0)
            pumpkin: run <id> left 1 sandbox on provider `local`, now removed: <the unstarted container>
            printed:
              <id>
            containers left: 0"#]],
    );
}

#[test]
#[ignore = "needs containerd and BuildKit: run cargo xtask live containerd"]
fn signaled_on_containerd() {
    let scratch = Scratch::new();
    let sandboxd = sandboxd().to_str().unwrap().to_owned();
    let socket = containerd_socket();
    let namespace = containerd_namespace();
    let containers = containers(&socket, &namespace);
    let ir = workflow("", &["sleep", "300"]);
    let deadline = ir["deadline_seconds"].as_u64();
    let deadline = Duration::from_secs(deadline.unwrap());
    scratch.write_task("sleeps", &ir);
    scratch.write("pumpkin.toml", &local_machine());
    let _cleanup = Cleanup {
        containers: &containers,
        runs: scratch.0.join("runs"),
    };
    let mut run = scratch.pumpkin(&["run", "sleeps/task.star", "--sandboxd", &sandboxd]);
    run.args(["--runs", "runs", "--config", "pumpkin.toml"]);
    let output = with_room(&mut run);
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let (id, dir) = record(&stderr).unwrap();
    let record = scratch.0.join(dir);
    let log = || fs::read_to_string(record.join("log.jsonl")).unwrap_or_default();
    poll(|| Some(()).filter(|()| log().contains(r#""kind":"agent_started""#)));
    let driver = live_driver(&record).unwrap();
    assert!(signal("TERM", driver), "the driver is gone");
    // So that `wait` finds the run ended, rather than follow it while the driver ends.
    unlocked(&record);
    let wait = ran(
        scratch.pumpkin(&["wait", id, "--runs", "runs"]),
        &scratch.0,
        false,
    );
    // The sandboxes' deletes come after the stop's note, in records that hold none.
    let log = log();
    let records = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let last = records
        .rev()
        .find(|record| record["note"].is_string())
        .unwrap();
    let at = Duration::from_nanos(last["at_ns"].as_str().unwrap().parse().unwrap());
    let tag = RunTag::try_from(id.to_owned()).unwrap();
    let sockets = record.join("sockets");
    let lines = [
        wait,
        format!("the run log's last note: {}", last["note"]),
        format!("it came before the deadline: {}", at < deadline),
        format!("containers left: {}", containers.list(&tag).unwrap().len()),
        format!("socket directory left: {}", sockets.exists()),
    ];
    let shown = [(id, "<id>"), (&sandboxd[..], "<sandboxd>")];
    check(
        &scratch,
        lines.map(Step::Ran),
        false,
        &shown,
        &expect![[r#"
            $ pumpkin wait <id> --runs runs
            exit status: Some(1)
            pumpkin: run <id> started <t> after it was asked for, and ran <t>:
                   <t> agent on local/container, started at <t>
                sandboxes: 1 on local/container, <t> in all, 1 created, all deleted
            pumpkin: run <id> was interrupted by SIGTERM; its record is <scratch>/runs/<id>
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs --config <scratch>/pumpkin.toml --sandboxd <sandboxd> <scratch>/sleeps/task.star
            the run log's last note: "the run was interrupted by SIGTERM"
            it came before the deadline: true
            containers left: 0
            socket directory left: false"#]],
    );
}

const BUILD_CANCEL_TASK: &str = r#"
load("//build/lib.star", "finish")
IMG = image("Dockerfile", context = "//build")
workflow(
    name = "build-cancel",
    deadline_seconds = 60,
    roles = [
        {
            "name": "agent",
            "image": IMG,
            "user": {"uid": 1000, "gid": 1000},
            "needs": {"cpu_millis": 1000, "memory_bytes": 1073741824},
            "runtime": {
                "agent": {
                    "command": {"argv": ["/bin/true"], "cwd": "/"},
                    "stdin": "",
                    "files": [],
                    "finalize_grace_seconds": 10,
                    "grants": [],
                }
            },
        },
        {
            "name": "judge",
            "image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "user": {"uid": 1000, "gid": 1000},
            "needs": {"cpu_millis": 1000, "memory_bytes": 1073741824},
            "runtime": {"target": {"cwd": "/"}},
        },
    ],
    final = {"target": "judge", "body": finish, "payload_max_bytes": 16384, "timeout_seconds": 30},
)
"#;

/// Starts a minimal local HTTPS OCI registry stub on `localhost:<port>` that accepts repo probes
/// and reports cache misses.
fn start_stub_registry() -> String {
    let port = test_support::edge::front_of(|mut stream| {
        let mut buf = [0u8; 4096];
        let Ok(n) = stream.read(&mut buf) else {
            return;
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let first = req.lines().next().unwrap_or("");
        let body = r#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#;
        let response = if first.starts_with("HEAD ") {
            "HTTP/1.1 404 Not Found\r\nDocker-Distribution-Api-Version: registry/2.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        } else {
            format!(
                "HTTP/1.1 404 Not Found\r\nDocker-Distribution-Api-Version: registry/2.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let _ = stream.write_all(response.as_bytes());
    });
    format!("{}:{port}", test_support::edge::NAME)
}

fn setup_fake_buildkit_build(
    scratch: &Scratch,
    registry_addr: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    scratch.write("PUMPKIN.star", "");
    scratch.write("build/Dockerfile", "FROM scratch\n");
    scratch.write(
        "build/lib.star",
        "def finish(h, _submissions):\n    return {}\n",
    );
    scratch.write("build/task.star", BUILD_CANCEL_TASK);
    scratch.write_sandboxd("sandboxd");
    scratch.write("ca.pem", test_support::edge::root_pem());
    let ca_pem = scratch.0.join("ca.pem");
    let config = format!(
        r#"{BUILDKIT}
[registries.local]
address = "{registry_addr}"

[providers.aws.ec2]
region = "us-west-1"
classes = {{ cpu = {{ template = "lt-0aaaaaaaaaaaaaaaa", version = 1, vcpus = 4, memory_mib = 8192 }} }}
images = {{ registry = "local", roles = "pumpkin/roles", sandboxd = "pumpkin/sandboxd" }}
timer = {{ group = "pumpkin", role_arn = "arn:aws:iam::123456789012:role/pumpkin-timer" }}

[gateway]
private = "127.0.0.1:0"
"#
    );
    scratch.write("pumpkin.toml", &config);
    let child_pid = scratch.0.join("build-child.pid");
    let grandchild_pid = scratch.0.join("build-grandchild.pid");
    let fake_buildctl = format!(
        r#"#!/bin/sh
if [ "$1" = --addr ]; then
    shift 2
fi
case "$1" in
    debug)
        printf '[{{"id":"stub","platforms":[{{"os":"linux","architecture":"amd64"}}]}}]\n'
        ;;
    build)
        sleep 30 &
        printf '%s\n' "$!" > "{grandchild}"
        printf '%s\n' "$$" > "{child}"
        wait
        ;;
    *) exit 1 ;;
esac
"#,
        child = child_pid.display(),
        grandchild = grandchild_pid.display(),
    );
    scratch.write_executable("bin/buildctl", fake_buildctl.as_bytes());
    (child_pid, grandchild_pid, ca_pem)
}

#[test]
fn signal_to_run_during_build_terminates_build_process_group() {
    let registry_addr = start_stub_registry();
    let sts_stub = super::StubAws::start(
        "200 OK",
        r#"<GetCallerIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><GetCallerIdentityResult><Account>123456789012</Account><Arn>arn:aws:iam::123456789012:root</Arn></GetCallerIdentityResult></GetCallerIdentityResponse>"#,
    );
    for (sig_name, expect_clean_exit) in [("INT", true), ("TERM", true), ("KILL", false)] {
        let scratch = Scratch::new();
        let (child_pid_file, grandchild_pid_file, ca_pem) =
            setup_fake_buildkit_build(&scratch, &registry_addr);
        let mut path = vec![scratch.0.join("bin")];
        if let Some(existing) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&existing));
        }
        let mut cmd = scratch.pumpkin(&[
            "run",
            "build/task.star",
            "--sandboxd",
            "sandboxd",
            "--runs",
            "runs",
            "--config",
            "pumpkin.toml",
        ]);
        cmd.env("PATH", std::env::join_paths(path).unwrap())
            .env("SSL_CERT_FILE", &ca_pem)
            .env("AWS_ENDPOINT_URL", sts_stub.endpoint())
            .env("AWS_ACCESS_KEY_ID", super::STUB_AWS_KEY_ID)
            .env("AWS_SECRET_ACCESS_KEY", super::STUB_AWS_SECRET);
        let child = stdx::process::spawn(
            &mut cmd,
            std::process::Stdio::null(),
            std::process::Stdio::piped(),
            std::process::Stdio::piped(),
        )
        .unwrap();
        let run_pid = i64::from(child.id());

        let read_pid = |p: &Path| {
            fs::read_to_string(p)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
        };
        let build_pid = poll(|| read_pid(&child_pid_file));
        let grandchild_pid = poll(|| read_pid(&grandchild_pid_file));

        assert!(
            signal(sig_name, run_pid),
            "failed to signal run with {sig_name}"
        );
        let output = child.wait_with_output().unwrap();
        if expect_clean_exit {
            assert_eq!(
                output.status.code(),
                Some(1),
                "expected clean exit 1 on SIG{sig_name}, got {:?}; stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("interrupted by SIG{sig_name}")),
                "stderr missing interruption reason for SIG{sig_name}: {stderr}"
            );
        }

        // Both the `spawn_group` `buildctl build` leader and its grandchild must be terminated.
        poll(|| {
            let alive = Path::new("/proc").join(build_pid.to_string()).exists()
                || Path::new("/proc").join(grandchild_pid.to_string()).exists();
            (!alive).then_some(())
        });
    }
}
