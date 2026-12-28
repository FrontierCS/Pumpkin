use std::fs::{self, File, TryLockError};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

use containerd_provider::Reached;
use expect_test::expect;
use provider::{RunTag, Sweep as _};
use serde_json::Value;
use test_support::{containerd_namespace, containerd_socket};

use super::{
    BUILDKIT, Scratch, Step, check, containers, local_machine, poll, ran, record, signal,
    with_room, workflow,
};

struct Cleanup<'a> {
    containers: &'a Reached,
    runs: PathBuf,
}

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
    poll(|| Some(()).filter(|()| live_driver(dir).is_none()));
}

fn live_driver(dir: &Path) -> Option<i64> {
    let pid = File::open(dir.join("driver.pid")).ok()?;
    let held = matches!(pid.try_lock_shared(), Err(TryLockError::WouldBlock));
    let text = fs::read_to_string(dir.join("driver.pid")).ok()?;
    text.trim().parse().ok().filter(|_| held)
}

#[test]
fn known_by_its_command() {
    let scratch = Scratch::new();
    let id = "20261123-120000-0a000001";
    let driver = scratch.pumpkin(&["driver", "1", id, "--", "run", "task.star"]);
    check(
        &scratch,
        [driver],
        false,
        &[],
        &expect![[r#"
            $ pumpkin driver 1 20261123-120000-0a000001 -- run task.star
            exit status: Some(1)
            pumpkin: `run` ended before its driver asked to end with it"#]],
    );
}

#[test]
#[ignore = "needs containerd and BuildKit: run cargo xtask live containerd"]
fn signaled_on_containerd() {
    let scratch = Scratch::new();
    let socket = containerd_socket();
    let namespace = containerd_namespace();
    let containers = containers(&socket, &namespace);
    let script = "echo so far; /.pumpkin/bin/sandboxctl ops >/dev/null; exec sleep 300";
    let ir = workflow("", &["sh", "-c", script]);
    let deadline = ir["deadline_seconds"].as_u64();
    let deadline = Duration::from_secs(deadline.unwrap());
    scratch.write_task("sleeps", &ir);
    scratch.write("pumpkin.toml", &local_machine());
    let _cleanup = Cleanup {
        containers: &containers,
        runs: scratch.0.join("runs"),
    };
    let mut run = scratch.pumpkin(&["run", "sleeps/task.star"]);
    run.args(["--runs", "runs", "--config", "pumpkin.toml"]);
    let output = with_room(&mut run);
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let (id, dir) = record(&stderr).unwrap();
    let record = scratch.0.join(dir);
    let log = || fs::read_to_string(record.join("log.jsonl")).unwrap_or_default();
    poll(|| Some(()).filter(|()| log().contains(r#""kind":"op_arrived""#)));
    let driver = live_driver(&record).unwrap();
    assert!(signal("TERM", driver), "the driver is gone");
    unlocked(&record);
    let wait = ran(
        scratch.pumpkin(&["wait", id, "--runs", "runs"]),
        &scratch.0,
        false,
    );
    let log = log();
    let stopped = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["note"] == "the run was interrupted by SIGTERM")
        .unwrap();
    let at = Duration::from_nanos(stopped["at_ns"].as_str().unwrap().parse().unwrap());
    let printed = record.join("agents/agent/log/command.stdout");
    let tag = RunTag::try_from(id.to_owned()).unwrap();
    let sockets = record.join("sockets");
    let lines = [
        wait,
        format!("it was stopped before the deadline: {}", at < deadline),
        format!(
            "the agent printed: {}",
            fs::read_to_string(printed).unwrap().trim_end()
        ),
        format!("containers left: {}", containers.list(&tag).unwrap().len()),
        format!("socket directory left: {}", sockets.exists()),
    ];
    let shown = [(id, "<id>")];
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
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs --config <scratch>/pumpkin.toml <scratch>/sleeps/task.star
            it was stopped before the deadline: true
            the agent printed: so far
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
        "def finish(h, _outputs):\n    return {}\n",
    );
    scratch.write("build/task.star", BUILD_CANCEL_TASK);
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
    let fake_aws = r#"#!/bin/sh
case "$1" in
    --version) printf 'aws-cli/2.15.0 Python/3.11.0 Linux/6.0\n' ;;
    *) printf '{"Account":"123456789012","Arn":"arn:aws:iam::123456789012:root"}\n' ;;
esac
"#;
    scratch.write_executable("bin/aws", fake_aws.as_bytes());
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

/// Starts `pumpkin run` on the task whose build [`setup_fake_buildkit_build`] stands in for.
fn run_build(scratch: &Scratch, ca_pem: &Path) -> Child {
    let mut path = vec![scratch.0.join("bin")];
    if let Some(existing) = std::env::var_os("PATH") {
        path.extend(std::env::split_paths(&existing));
    }
    let args = ["--runs", "runs", "--config", "pumpkin.toml"];
    let mut cmd = scratch.pumpkin(&["run", "build/task.star"]);
    cmd.args(args)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("SSL_CERT_FILE", ca_pem)
        // Runs that build the same inputs lock a file here, so a copy of the test in another
        // checkout would hold up this one.
        .env("XDG_RUNTIME_DIR", scratch.0.join("run"));
    process::spawn(&mut cmd, Stdio::null(), Stdio::piped(), Stdio::piped()).unwrap()
}

#[test]
fn a_run_says_that_it_waits_for_another_build() {
    let scratch = Scratch::new();
    let (build_pid, _, ca_pem) = setup_fake_buildkit_build(&scratch, &start_stub_registry());
    let first = run_build(&scratch, &ca_pem);
    poll(|| {
        fs::read_to_string(&build_pid)
            .ok()
            .filter(|pid| pid.ends_with('\n'))
    });
    let mut second = run_build(&scratch, &ca_pem);
    let mut said = String::new();
    let mut stderr = BufReader::new(second.stderr.take().unwrap());
    stderr.read_line(&mut said).unwrap();
    assert_eq!(
        said,
        "pumpkin: waiting for another build of the same inputs before building an image in \
         pumpkin/build\n"
    );
    for (run, name) in [(second, "INT"), (first, "TERM")] {
        assert!(signal(name, run.id().into()));
        assert_eq!(run.wait_with_output().unwrap().status.code(), Some(1));
    }
}

#[test]
fn signal_to_run_during_build_terminates_build_process_group() {
    let registry_addr = start_stub_registry();
    for (sig_name, expect_clean_exit) in [("INT", true), ("TERM", true), ("KILL", false)] {
        let scratch = Scratch::new();
        let (child_pid_file, grandchild_pid_file, ca_pem) =
            setup_fake_buildkit_build(&scratch, &registry_addr);
        let child = run_build(&scratch, &ca_pem);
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

        poll(|| {
            let alive = Path::new("/proc").join(build_pid.to_string()).exists()
                || Path::new("/proc").join(grandchild_pid.to_string()).exists();
            (!alive).then_some(())
        });
    }
}
