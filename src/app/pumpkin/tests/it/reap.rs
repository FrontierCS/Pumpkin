use std::fs::{self, File};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Stdio;

use expect_test::expect;
use serde_json::{Value, json};

use super::{
    Scratch, Step, check, invocation, lock_driver, poll, ran, report, returned,
    write_containerd_record, write_record,
};

const TURN: &str = "20261108-115900-0a000000";

const LOST: &str = "20261108-120000-0a000001";

const BARE: &str = "20261108-120100-0a000002";

const FINISHED: &str = "20261108-120200-0a000003";

const DAMAGED: &str = "20261108-120210-0a00000e";

const LIVE: &str = "20261108-120300-0a000004";

const UNLOCKED: &str = "20261108-120400-0a000005";

const UNREACHED: &str = "20261108-120500-0a000006";

const BAD_NAME: &str = "20261108-lost name";

const OTHER_FORM: &str = "20261108-120220-0a000011";

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the records, the steps and their snapshot"
)]
fn reaps() {
    let scratch = Scratch::new();
    write_record(&scratch, TURN, true, None);
    let turn = scratch.0.join(format!("runs/{TURN}"));
    let held = File::open(&turn).unwrap();
    held.lock().unwrap();
    write_record(&scratch, LOST, true, None);
    write_record(&scratch, BARE, true, None);
    let finished = returned(1.0);
    write_record(&scratch, FINISHED, true, Some(finished));
    write_record(&scratch, DAMAGED, true, None);
    scratch.write(&format!("runs/{DAMAGED}/outcome.json"), "{");
    write_record(&scratch, LIVE, true, None);
    let live = lock_driver(&scratch.0.join(format!("runs/{LIVE}")));
    write_record(&scratch, UNLOCKED, false, None);
    let failed = json!({ "state": "failed", "reason": "r" });
    write_containerd_record(
        &scratch,
        UNREACHED,
        "/nonexistent/containerd.sock",
        "pumpkin",
        Some(failed),
    );
    write_record(&scratch, BAD_NAME, true, None);
    let other =
        json!({ "version": "9.9.9", "commit": { "hash": "0f3a2b1c9d8e", "date": "2026-11-08" } });
    scratch.write(
        &format!("runs/{OTHER_FORM}/record.json"),
        &json!({ "record_version": "pumpkin.record/v9", "pumpkin": other, "args": [] }),
    );
    scratch.write("runs/notes/todo", "");
    scratch.write(&format!("runs/{LOST}/sockets/agent-0/s"), "");
    let reap = |runs: &str| {
        let mut reap = scratch.pumpkin(&["reap", "--runs", runs]);
        reap.env("PATH", "");
        ran(reap, &scratch.0, false)
    };
    let lost = scratch.0.join(format!("runs/{LOST}/outcome.json"));
    let mut first = scratch.pumpkin(&["reap", "--runs", "runs"]);
    first
        .env("PATH", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let invoked = invocation(&first);
    let child = first.spawn().unwrap();
    poll(|| Some(()).filter(|()| locks(child.id(), &turn) == [true]));
    let pid = locks(child.id(), &turn.join("driver.pid"));
    let waited = format!(
        "while the test holds {TURN}'s turn, reap waits for it, holding {} locks on its \
         driver.pid, and {LOST} has an outcome.json: {}",
        pid.len(),
        lost.exists()
    );
    drop(held);
    let output = child.wait_with_output().unwrap();
    let mut steps = vec![waited, report(invoked, &output, &scratch.0, false)];
    let left = |id| {
        let outcome = scratch.0.join(format!("runs/{id}/outcome.json"));
        let socket = scratch.0.join(format!("runs/{id}/sockets"));
        format!(
            "{id}: outcome.json: {}; socket directory: {}",
            fs::read_to_string(outcome)
                .unwrap_or_else(|_| "none".to_owned())
                .trim(),
            socket.exists()
        )
    };
    steps.extend([LOST, LIVE, BAD_NAME, DAMAGED].map(left));
    let wait = scratch.pumpkin(&["wait", LOST, "--runs", "runs"]);
    steps.push(ran(wait, &scratch.0, false));
    for unreaped in [UNLOCKED, BAD_NAME, DAMAGED] {
        fs::remove_dir_all(scratch.0.join(format!("runs/{unreaped}"))).unwrap();
    }
    steps.push(reap("runs"));
    fs::remove_dir_all(scratch.0.join(format!("runs/{UNREACHED}"))).unwrap();
    steps.push(reap("runs"));
    steps.push(reap("nowhere"));
    steps.push(ran(scratch.pumpkin(&["reap"]), &scratch.0, false));
    drop(live);
    check(
        &scratch,
        steps.into_iter().map(Step::Ran),
        false,
        &[],
        &expect![[r#"
            while the test holds 20261108-115900-0a000000's turn, reap waits for it, holding 0 locks on its driver.pid, and 20261108-120000-0a000001 has an outcome.json: false
            $ PATH= pumpkin reap --runs runs
            exit status: Some(1)
            pumpkin: run 20261108-115900-0a000000 was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run 20261108-120000-0a000001 left its socket directory, now removed: <scratch>/runs/20261108-120000-0a000001/sockets
            pumpkin: run 20261108-120000-0a000001 was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run 20261108-120100-0a000002 was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run 20261108-120210-0a00000e can't be reaped: <scratch>/runs/20261108-120210-0a00000e/outcome.json: EOF while parsing an object at line 1 column 1
            pumpkin: <scratch>/runs/20261108-120400-0a000005/driver.pid isn't there: expected the record of a run to have it
            pumpkin: run 20261108-120500-0a000006's sandboxes on provider `local`, if it left any, can't be removed, as it can't be reached: connecting to containerd at /nonexistent/containerd.sock failed: No such file or directory (os error 2): check that containerd is running and that this user can access its socket; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120500-0a000006, to stop reaping it
            pumpkin: run 20261108-lost name can't be reaped: the record <scratch>/runs/20261108-lost name is named by no run tag (the run tag `20261108-lost name` holds ` `: use only ASCII letters, digits, `_`, `.` and `-`): expected a record that `pumpkin run` made
            pumpkin: to reap runs made by pumpkin 9.9.9 (0f3a2b1c9 2026-11-08), use that build: 20261108-120220-0a000011
            pumpkin: 1 run ran on a provider that can't be reached, as said above: what each left there may remain
            pumpkin: 3 runs can't be reaped, as said above: fix what each says, and reap again
            pumpkin: to reap again: pumpkin reap --runs <scratch>/runs
            printed:
              20261108-115900-0a000000
              20261108-120000-0a000001
              20261108-120100-0a000002
            20261108-120000-0a000001: outcome.json: {
              "reason": "its driver ended without an outcome",
              "state": "failed"
            }; socket directory: false
            20261108-120300-0a000004: outcome.json: none; socket directory: false
            20261108-lost name: outcome.json: none; socket directory: false
            20261108-120210-0a00000e: outcome.json: {; socket directory: false
            $ pumpkin wait 20261108-120000-0a000001 --runs runs
            exit status: Some(1)
            pumpkin: run 20261108-120000-0a000001 failed: its driver ended without an outcome; its record is <scratch>/runs/20261108-120000-0a000001
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs <scratch>/task.star
            $ PATH= pumpkin reap --runs runs
            exit status: Some(3)
            pumpkin: run 20261108-120500-0a000006's sandboxes on provider `local`, if it left any, can't be removed, as it can't be reached: connecting to containerd at /nonexistent/containerd.sock failed: No such file or directory (os error 2): check that containerd is running and that this user can access its socket; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120500-0a000006, to stop reaping it
            pumpkin: to reap runs made by pumpkin 9.9.9 (0f3a2b1c9 2026-11-08), use that build: 20261108-120220-0a000011
            pumpkin: 1 run ran on a provider that can't be reached, as said above: what each left there may remain
            pumpkin: to reap again once it can be reached: pumpkin reap --runs <scratch>/runs
            $ PATH= pumpkin reap --runs runs
            exit status: Some(0)
            pumpkin: to reap runs made by pumpkin 9.9.9 (0f3a2b1c9 2026-11-08), use that build: 20261108-120220-0a000011
            $ PATH= pumpkin reap --runs nowhere
            exit status: Some(1)
            pumpkin: nowhere: No such file or directory (os error 2): expected the directory that runs are recorded in, as `--runs` names it
            $ pumpkin reap
            exit status: Some(0)"#]],
    );
}

/// Notes a sandbox that run `id` left on the provider that `report` tells of.
fn left_on_cloud(scratch: &Scratch, id: &str, report: &Value) {
    write_record(scratch, id, true, Some(returned(1.0)));
    let providers = json!({ "providers": { "cloud": { "report": report } } });
    scratch.write(&format!("runs/{id}/provider.json"), &providers);
    let sandbox = json!({ "provider": "cloud", "id": "job-0", "report": {} });
    scratch.write(&format!("runs/{id}/jobs/0/sandbox.json"), &sandbox);
}

/// Whoever reads that nothing was left stops looking for what still costs money.
#[test]
fn a_provider_that_this_build_cannot_read_is_not_reaped() {
    let scratch = Scratch::new();
    let unnamed = json!({ "profile": "sim", "account": "123456789012" });
    for (id, report) in [(TURN, json!({ "runtime": "gone" })), (BARE, unnamed)] {
        left_on_cloud(&scratch, id, &report);
    }
    let reap = scratch
        .pumpkin(&["reap", "--runs", "runs"])
        .output()
        .unwrap();
    assert_eq!(reap.status.code(), Some(1));
    for id in [TURN, BARE] {
        assert!(!scratch.0.join(format!("runs/{id}/reaps.jsonl")).exists());
    }
}

#[test]
fn a_program_that_reaches_nothing_leaves_its_sandboxes_to_a_later_reap() {
    let scratch = Scratch::new();
    let sha256 = "0".repeat(64);
    let unreachable = "#!/bin/sh\necho 'the cloud is down' >&2\nexit 1\n";
    scratch.write_executable(&format!("runs/.programs/{sha256}"), unreachable.as_bytes());
    let recorded = json!({
        "runtime": "program", "name": "cloud", "sha256": format!("sha256:{sha256}"),
        "environment": [], "settings": {}, "files": {},
    });
    let of_another_build = json!({ "runtime": "program", "program": "pumpkin-gone" });
    let status = |command: &[&str], report: &Value| {
        left_on_cloud(&scratch, FINISHED, report);
        let mut command = scratch.pumpkin(command);
        command
            .args(["--runs", "runs"])
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(status(&["cancel", FINISHED], &recorded), Some(3));
    assert_eq!(status(&["reap"], &recorded), Some(3));
    assert_eq!(status(&["reap"], &of_another_build), Some(1));
    let gone = json!({ "provider": "cloud", "id": "job-0", "reaped": "removed" });
    scratch.write(&format!("runs/{FINISHED}/reaps.jsonl"), &gone);
    assert_eq!(status(&["reap"], &recorded), Some(0));
    assert_eq!(status(&["reap"], &of_another_build), Some(0));
}

fn locks(pid: u32, path: &Path) -> Vec<bool> {
    let inode = format!(":{}", fs::metadata(path).unwrap().ino());
    let locks = fs::read_to_string("/proc/locks").unwrap();
    let found = locks.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (waits, rest) = match fields[..] {
            [_, "->", ref rest @ ..] => (true, rest),
            [_, ref rest @ ..] => (false, rest),
            [] => return None,
        };
        let [_, _, _, holder, file, ..] = rest[..] else {
            return None;
        };
        (holder == pid.to_string() && file.ends_with(&inode)).then_some(waits)
    });
    found.collect()
}
