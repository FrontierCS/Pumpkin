use std::fs::{self, File, TryLockError};
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use containerd_provider::Reached;
use expect_test::expect;
use provider::{RunTag, Sweep as _};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use schema::ir::Sha256Digest;
use schema::sandbox::SANDBOXCTL_PATH;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use test_support::{containerd_namespace, containerd_socket, sandboxd};

use super::{
    BUILDKIT, Scratch, Step, check, containers, local_machine, poll, ran, record, signal,
    through_shell, with_room, workflow,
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
                let _ = pidfd_send_signal(driver, Signal::KILL);
            }
            let Ok(tag) = RunTag::try_from(id) else {
                continue;
            };
            if let Ok(ids) = self.containers.list(&tag) {
                let _ = self.containers.delete(&tag, &ids);
            }
        }
    }
}

fn unlocked(dir: &Path) {
    // A driver's main thread shows as ended, a zombie, while another thread may still be exiting,
    // holding the descriptors and so the lock.
    let file = File::open(dir.join("driver.pid")).unwrap();
    poll(|| file.try_lock_shared().ok());
}

fn live_driver(dir: &Path) -> Option<OwnedFd> {
    let mut file = File::open(dir.join("driver.pid")).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let pid = Pid::from_raw(text.trim().parse().ok()?)?;
    let handle = pidfd_open(pid, PidfdFlags::empty()).ok()?;
    // The driver holds this lock from before publication until exit. Check it
    // after opening the pidfd so PID reuse cannot redirect the signal.
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)).then_some(handle)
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
fn evaluation_observes_the_driver_stack_limit() {
    let scratch = Scratch::new();
    scratch.write("PUMPKIN.star", "");
    scratch.write_sandboxd("sandboxd");
    scratch.write("pumpkin.toml", &local_machine());
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lang/tests/fixtures");
    for file in ["bad/stack/task.star", "bad/stack/lib.star", "lib/deep.star"] {
        scratch.write(file, &fs::read_to_string(fixtures.join(file)).unwrap());
    }
    let command = scratch.pumpkin(&[
        "run",
        "bad/stack/task.star",
        "--config",
        "pumpkin.toml",
        "--runs",
        "runs",
        "--sandboxd",
        "sandboxd",
    ]);
    let evaluate = |limit| {
        let output = through_shell(&command, limit).output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        stderr
    };
    let raised = evaluate("ulimit -S -s 2048");
    assert!(raised.contains("in `deepest()`"), "{raised}");
    let refused = evaluate("ulimit -s 2048");
    assert!(refused.contains("hard stack limit"), "{refused}");
    assert!(
        refused.contains(&lang::STACK_BYTES.to_string()),
        "{refused}"
    );
    assert!(!scratch.0.join("runs").exists());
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
    pidfd_send_signal(driver, Signal::TERM).unwrap();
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

#[test]
#[ignore = "needs containerd and BuildKit: run cargo xtask live containerd"]
fn killed_driver_is_reaped_on_containerd() {
    let scratch = Scratch::new();
    let socket = containerd_socket();
    let namespace = containerd_namespace();
    let containers = containers(&socket, &namespace);
    let client = containerd::Client::connect(&socket, &namespace).unwrap();
    let _cleanup = Cleanup {
        containers: &containers,
        runs: scratch.0.join("runs"),
    };
    // The train call proves the agent received the output receipt. The
    // fixture's slow job keeps both sandboxes alive until the driver is killed.
    let script = format!(
        "printf saved > candidate && {SANDBOXCTL_PATH} call submit candidate --arg finalize=false && \
         printf slow > input && exec {SANDBOXCTL_PATH} call train input --wait 300"
    );
    scratch.write_task("crash", &workflow("", &["sh", "-c", &script]));
    scratch.write("pumpkin.toml", &local_machine());
    let mut run = scratch.pumpkin(&["run", "crash/task.star", "--sandboxd"]);
    run.arg(sandboxd())
        .args(["--runs", "runs", "--config", "pumpkin.toml"]);
    let output = with_room(&mut run);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let (id, dir) = record(&stderr).unwrap();
    let record = runtime::Record::open(&scratch.0.join(dir)).unwrap();
    let tag = RunTag::try_from(id.to_owned()).unwrap();
    let sha: [u8; 32] = Sha256::digest(b"saved").into();
    let digest = Sha256Digest::from(sha);
    poll(|| {
        let progress = record.progress().unwrap().progress?;
        progress
            .calls
            .iter()
            .find(|call| call.of == runtime::CallOf::Function("train".into()))?
            .sandbox
            .started
    });
    assert_eq!(record.payload(&digest).unwrap(), b"saved");
    let ids = [format!("{id}.agent-0"), format!("{id}.job-0")];
    for key in &ids {
        let task = client.task_status(key).unwrap().unwrap();
        assert_eq!(task, containerd::TaskState::Running);
    }
    let driver = live_driver(record.dir()).unwrap();
    pidfd_send_signal(driver, Signal::KILL).unwrap();
    unlocked(record.dir());
    assert_eq!(record.ending().unwrap(), Some(runtime::Ending::Lost));
    assert!(record.dir().join("sockets").is_dir());
    assert_eq!(containers.list(&tag).unwrap().len(), 2);
    let reap = || {
        let output = scratch
            .pumpkin(&["reap", "--runs", "runs"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_recovered(&record, &digest, &client, &ids);
        assert_eq!(containers.list(&tag).unwrap(), []);
        fs::read_to_string(record.dir().join("reaps.jsonl")).unwrap()
    };
    let first = reap();
    let mut removed: Vec<_> = first
        .lines()
        .map(|line| {
            let receipt: Value = serde_json::from_str(line).unwrap();
            assert_eq!(receipt["reaped"], "removed");
            receipt["id"].as_str().unwrap().to_owned()
        })
        .collect();
    removed.sort();
    assert_eq!(removed, ids);
    assert_eq!(reap(), first);
}

fn assert_recovered(
    record: &runtime::Record,
    digest: &Sha256Digest,
    client: &containerd::Client,
    ids: &[String],
) {
    let bytes = fs::read(record.dir().join("outcome.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        serde_json::json!({"state": "failed", "reason": "its driver ended without an outcome"})
    );
    assert_eq!(record.payload(digest).unwrap(), b"saved");
    assert!(!record.dir().join("sockets").try_exists().unwrap());
    for key in ids {
        assert_eq!(client.task_status(key).unwrap(), None);
        assert_eq!(client.list_containers(&format!("id=={key:?}")).unwrap(), []);
    }
    // Check the resource names independently of the provider's label filters.
    for args in [
        &[
            "snapshots",
            "--snapshotter",
            containerd::SNAPSHOTTER,
            "list",
        ][..],
        &["leases", "list", "--quiet"],
    ] {
        let output = test_support::ctr().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        for line in String::from_utf8(output.stdout).unwrap().lines() {
            let name = line.split_whitespace().next();
            assert!(
                !ids.iter().any(|id| Some(id.as_str()) == name),
                "{args:?} still lists {line}"
            );
        }
    }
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

const BUILD_EC2: &str = r#"[providers.aws.ec2]
region = "us-west-1"
classes = { cpu = { template = "lt-0aaaaaaaaaaaaaaaa", version = 1, vcpus = 4, memory_mib = 8192 } }
images = { registry = "local", roles = "pumpkin/roles", sandboxd = "pumpkin/sandboxd" }
timer = { group = "pumpkin", role_arn = "arn:aws:iam::123456789012:role/pumpkin-timer" }

[gateway]
private = "127.0.0.1:0"
"#;

fn setup_fake_buildkit_build(
    scratch: &Scratch,
    registry_addr: &str,
    provider: &str,
) -> std::process::Command {
    scratch.write("PUMPKIN.star", "");
    scratch.write("build/Dockerfile", "FROM scratch\n");
    scratch.write(
        "build/lib.star",
        "def finish(h, _outputs):\n    return {}\n",
    );
    scratch.write("build/task.star", BUILD_CANCEL_TASK);
    scratch.write_sandboxd("sandboxd");
    scratch.write("ca.pem", test_support::edge::root_pem());
    let config = format!(
        r#"{BUILDKIT}
[registries.local]
address = "{registry_addr}"

{provider}
"#
    );
    scratch.write("pumpkin.toml", &config);
    let fake_aws = r#"#!/bin/sh
case "$1" in
    --version) printf 'aws-cli/2.15.0 Python/3.11.0 Linux/6.0\n' ;;
    *) printf '{"Account":"123456789012","Arn":"arn:aws:iam::123456789012:root"}\n' ;;
esac
"#;
    scratch.write_executable("bin/aws", fake_aws.as_bytes());
    let fake_buildctl = r#"#!/bin/sh
if [ "$1" = --addr ]; then
    shift 2
fi
case "$1" in
    debug)
        printf '[{"id":"stub","platforms":[{"os":"linux","architecture":"amd64"}]}]\n'
        ;;
    build)
        /bin/sleep 30 &
        printf '%s\n' "$!" > build-grandchild.pid
        printf '%s\n' "$$" > build-child.pid
        wait
        ;;
    *) exit 1 ;;
esac
"#;
    scratch.write_executable("bin/buildctl", fake_buildctl.as_bytes());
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
    cmd.env("PATH", scratch.0.join("bin"))
        .env("SSL_CERT_FILE", scratch.0.join("ca.pem"));
    cmd
}

#[test]
fn signal_during_provider_setup_stops_the_helper_before_recording() {
    let modal = r#"[providers.test.modal]
profile = "sample"
images = { registry = "local", repository = "pumpkin/roles" }
dials_from = "192.0.2.8"
classes = { cpu = { cpu_millis = 1000, memory_bytes = 1073741824, startup_seconds = 10 } }
"#;
    let get = format!("credential_helper = \"stub\"\n{BUILD_EC2}");
    let version = r#"if [ "$1" = --version ]; then echo aws-cli/2; exit; fi"#;
    for (config, helper, before) in [
        (BUILD_EC2, "aws", ""),
        (BUILD_EC2, "aws", version),
        (modal, "uv", ""),
        (&get, "docker-credential-stub", ""),
    ] {
        let scratch = Scratch::new();
        let mut cmd = setup_fake_buildkit_build(&scratch, "127.0.0.1:1", config);
        scratch.write(".pumpkin/bin/pumpkin-modal.py", "");
        scratch.write(".pumpkin/bin/pumpkin-modal.py.lock", "");
        let script = format!(
            r#"#!/bin/sh
{before}
echo "$$" > helper.pid
kill -TERM "$PPID"
exec /bin/sleep 3
"#
        );
        scratch.write_executable(&format!("bin/{helper}"), script.as_bytes());
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{helper}: {stderr}");
        assert!(stderr.contains("was interrupted"), "{helper}: {stderr}");
        let pid = fs::read_to_string(scratch.0.join("helper.pid")).unwrap();
        assert!(!Path::new("/proc").join(pid.trim()).exists());
        assert!(!scratch.0.join("runs").exists());
    }
}

#[test]
fn signal_to_run_during_build_terminates_build_process_group() {
    let registry_addr = start_stub_registry();
    for (sig_name, expect_clean_exit) in [("INT", true), ("TERM", true), ("KILL", false)] {
        let scratch = Scratch::new();
        let mut cmd = setup_fake_buildkit_build(&scratch, &registry_addr, BUILD_EC2);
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
        let build_pid = poll(|| read_pid(&scratch.0.join("build-child.pid")));
        let grandchild_pid = poll(|| read_pid(&scratch.0.join("build-grandchild.pid")));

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
