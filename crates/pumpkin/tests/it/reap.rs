//! `reap`: what it removes of the runs that have ended, or are lost, and what it leaves.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Stdio;

use expect_test::expect;
use serde_json::{Value, json};

use super::{
    BUILDKIT, EC2, LOCAL, Scratch, Step, check, containerd_table, ec2_report, invocation,
    lock_driver, modal_report, poll, ran, report, returned, write_containerd_record, write_record,
};

/// A lost run, whose turn the test holds as the first reap begins.
const TURN: &str = "20261108-115900-0a000000";

/// A lost run, which left its socket directory.
const LOST: &str = "20261108-120000-0a000001";

/// A lost run, which left nothing else.
const BARE: &str = "20261108-120100-0a000002";

/// A run that finished, and left nothing.
const FINISHED: &str = "20261108-120200-0a000003";

/// A run whose `outcome.json` is not JSON.
const DAMAGED: &str = "20261108-120210-0a00000e";

/// A live run, whose lock the test holds.
const LIVE: &str = "20261108-120300-0a000004";

/// A record that holds no `driver.pid`.
const UNLOCKED: &str = "20261108-120400-0a000005";

/// A failed run whose containerd provider cannot be reached.
const UNREACHED: &str = "20261108-120500-0a000006";

/// A lost record whose name is no run tag.
const BAD_NAME: &str = "20261108-lost name";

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
            pumpkin: 1 run ran on a provider that can't be reached, as said above: what each left there may remain
            pumpkin: to reap again once it can be reached: pumpkin reap --runs <scratch>/runs
            $ PATH= pumpkin reap --runs runs
            exit status: Some(0)
            $ PATH= pumpkin reap --runs nowhere
            exit status: Some(1)
            pumpkin: nowhere: No such file or directory (os error 2): expected the directory that runs are recorded in, as `--runs` names it"#]],
    );
}

/// A provider `aws` of kind Modal.
const MODAL: &str = r#"[registries.files]
address = "registry.example"
[providers.aws.modal]
profile = "sim"
dials_from = "192.0.2.1"
images = {registry = "files", repository = "pumpkin/roles"}
classes = { box = {cpu_millis = 1000, memory_bytes = 1073741824, startup_seconds = 10} }
"#;

/// A finished run on `aws`, whose credentials now reach another AWS account.
const MOVED: &str = "20261108-120600-0a000007";

/// A finished run on `aws`, whose profile now reaches another Modal workspace.
const RENAMED: &str = "20261108-120700-0a000008";

/// A finished run on `aws`, whose Modal environment was replaced by one of the same name.
const REPLACED: &str = "20261108-121000-0a00000b";

/// A finished run on `aws`, whose instance timers are in another EC2 scheduler group.
const REGROUPED: &str = "20261108-121300-0a00000f";

/// A finished run on `aws`, which the configuration now names as the local containerd.
const LOCALIZED: &str = "20261108-121400-0a000010";

/// Writes a finished run `id` on provider `aws`, which ran with the configuration `config` in the
/// scratch directory, reported `report`, and left the sandbox `sandbox`.
fn write_cloud_record(scratch: &Scratch, id: &str, config: &str, report: &Value, sandbox: &str) {
    write_record(scratch, id, true, Some(returned(1.0)));
    let record =
        json!({"record_version":"pumpkin.record/v1","args":["--config",scratch.0.join(config)]});
    scratch.write(&format!("runs/{id}/record.json"), &record);
    scratch.write(
        &format!("runs/{id}/provider.json"),
        &json!({"providers":{"aws":{"report":report}}}),
    );
    scratch.write(
        &format!("runs/{id}/jobs/0/sandbox.json"),
        &json!({"provider":"aws","id":sandbox,"report":{}}),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the cases and their snapshot"
)]
fn a_provider_name_alone_cannot_authorize_cleanup() {
    let scratch = Scratch::new();
    scratch.write("ec2.toml", &format!("{BUILDKIT}\n{EC2}"));
    scratch.write("modal.toml", &format!("{BUILDKIT}\n{MODAL}"));
    let socket = Path::new("/run/containerd/containerd.sock");
    let local = containerd_table(socket, "pumpkin");
    scratch.write(
        "local.toml",
        &format!("{BUILDKIT}\n{local}\n[providers.aws.containerd]\n"),
    );
    stand_in_cloud_tools(&scratch);
    let aws = ec2_report("us-west-1", "123456789012", "pumpkin");
    let modal = modal_report("original", "main", "en-main");
    // An older build's report, which names no runtime.
    let ambiguous = json!({"profile":"sim","account":"123456789012"});
    let cases = [
        (TURN, "ec2.toml", modal.clone()),
        (
            LOST,
            "ec2.toml",
            ec2_report("us-west-2", "123456789012", "pumpkin"),
        ),
        (BARE, "modal.toml", aws.clone()),
        (FINISHED, "modal.toml", ambiguous),
        (MOVED, "ec2.toml", aws.clone()),
        (RENAMED, "modal.toml", modal),
        (
            REPLACED,
            "modal.toml",
            modal_report("team", "dev", "en-dev"),
        ),
        (
            REGROUPED,
            "ec2.toml",
            ec2_report("us-west-1", "123456789012", "other"),
        ),
        (LOCALIZED, "local.toml", aws),
    ];
    for (id, config, report) in &cases {
        let sandbox = if report["runtime"] == "modal" {
            "sb-123"
        } else {
            "i-01234567"
        };
        write_cloud_record(&scratch, id, config, report, sandbox);
    }
    let mut reap = scratch.pumpkin(&["reap", "--runs", "runs"]);
    reap.env("PATH", scratch.0.join("bin"));
    check(
        &scratch,
        [Step::Ran(ran(reap, &scratch.0, false))],
        false,
        &[],
        &expect![[r#"
            $ PATH=<scratch>/bin pumpkin reap --runs runs
            exit status: Some(3)
            pumpkin: run 20261108-115900-0a000000's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the configuration that ran it, <scratch>/ec2.toml, names provider `aws` of kind `ec2`, but the run recorded one of kind `modal`: put its `[providers.aws]` table back there, as it was when the run ran; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-115900-0a000000, to stop reaping it
            pumpkin: run 20261108-120000-0a000001's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the run ran in EC2 region `us-west-2`, but the configuration's `region` is `us-west-1`: set it back to `us-west-2`; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120000-0a000001, to stop reaping it
            pumpkin: run 20261108-120100-0a000002's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the configuration that ran it, <scratch>/modal.toml, names provider `aws` of kind `modal`, but the run recorded one of kind `ec2`: put its `[providers.aws]` table back there, as it was when the run ran; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120100-0a000002, to stop reaping it
            pumpkin: run 20261108-120200-0a000003's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: provider.json does not identify the run's provider (missing field `runtime`): reap it with the Pumpkin build that ran it; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120200-0a000003, to stop reaping it
            pumpkin: run 20261108-120600-0a000007's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the AWS credentials reach account 999999999999, but the run ran in account 123456789012: use credentials for account 123456789012; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120600-0a000007, to stop reaping it
            pumpkin: run 20261108-120700-0a000008's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: Modal profile `sim` reaches workspace `team`, but the run ran in workspace `original`: use a profile for workspace `original`; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120700-0a000008, to stop reaping it
            pumpkin: run 20261108-121000-0a00000b's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: Modal profile `sim` reaches environment `dev` (en-replacement), but the run ran in environment `dev` (en-dev): restore that environment, or use a profile that reaches it; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-121000-0a00000b, to stop reaping it
            pumpkin: run 20261108-121300-0a00000f's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the run's instance timers are in scheduler group `other`, but the configuration's `timer.group` is `pumpkin`: set it back to `other`; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-121300-0a00000f, to stop reaping it
            pumpkin: run 20261108-121400-0a000010's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the configuration that ran it, <scratch>/local.toml, names provider `aws` of kind `containerd`, but the run recorded one of kind `ec2`: put its `[providers.aws]` table back there, as it was when the run ran; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-121400-0a000010, to stop reaping it
            pumpkin: 9 runs ran on a provider that can't be reached, as said above: what each left there may remain
            pumpkin: to reap again once it can be reached: pumpkin reap --runs <scratch>/runs"#]],
    );
    for (id, _, _) in cases {
        let root = scratch.0.join(format!("runs/{id}"));
        assert!(!root.join("reaps.jsonl").exists());
        let bytes = fs::read(root.join("outcome.json")).unwrap();
        let saved: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved, returned(1.0));
    }
}

/// A finished run on `aws`, whose credentials reach the AWS account that it ran in.
const MATCHED: &str = "20261108-121500-0a000011";

#[test]
fn ec2_cleanup_goes_on_in_the_recorded_account() {
    let scratch = Scratch::new();
    scratch.write("ec2.toml", &format!("{BUILDKIT}\n{EC2}"));
    stand_in_cloud_tools(&scratch);
    let report = ec2_report("us-west-1", "999999999999", "pumpkin");
    write_cloud_record(&scratch, MATCHED, "ec2.toml", &report, "i-01234567");
    let output = scratch
        .pumpkin(&["reap", "--runs", "runs"])
        .env("PATH", scratch.0.join("bin"))
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{said}");
    let reaps = scratch.0.join(format!("runs/{MATCHED}/reaps.jsonl"));
    assert!(
        fs::read_to_string(reaps)
            .unwrap()
            .contains(r#""id":"i-01234567""#)
    );
    let calls = fs::read_to_string(scratch.0.join("bin/aws.calls")).unwrap();
    expect![[r#"
        --version
        sts get-caller-identity --no-cli-pager --output json --region us-west-1
        ec2 describe-instances --filters Name=tag:pumpkin:run,Values=20261108-121500-0a000011 --no-cli-pager --output json --region us-west-1
        ec2 describe-instances --filters Name=instance-id,Values=i-01234567 --no-cli-pager --output json --region us-west-1
        scheduler delete-schedule --group-name pumpkin --name 20261108-121500-0a000011.i-01234567 --no-cli-pager --output json --region us-west-1
    "#]]
    .assert_eq(&calls);
}

/// A finished run on `aws`, in a Modal environment that the profile no longer defaults to.
const PINNED: &str = "20261108-121200-0a00000d";

#[test]
fn modal_cleanup_stays_in_the_recorded_environment() {
    let scratch = Scratch::new();
    scratch.write("modal.toml", &format!("{BUILDKIT}\n{MODAL}"));
    stand_in_cloud_tools(&scratch);
    let report = modal_report("team", "work", "en-work");
    write_cloud_record(&scratch, PINNED, "modal.toml", &report, "sb-123");
    let output = scratch
        .pumpkin(&["reap", "--runs", "runs"])
        .env("PATH", scratch.0.join("bin"))
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{said}");
    let reaps = scratch.0.join(format!("runs/{PINNED}/reaps.jsonl"));
    assert!(
        fs::read_to_string(reaps)
            .unwrap()
            .contains(r#""id":"sb-123""#)
    );
    let calls = fs::read_to_string(scratch.0.join("bin/uv.calls")).unwrap();
    expect![[r#"
        work en-work {"call":"ready"}
        work en-work {"call":"list","run":"20261108-121200-0a00000d"}
        work en-work {"call":"delete","ids":["sb-123"],"run":"20261108-121200-0a00000d"}
    "#]]
    .assert_eq(&calls);
}

/// Puts stand-ins for `aws` and Modal's helper in `bin`. The credentials reach AWS account
/// 999999999999, where EC2 describes no instance. The profile reaches Modal workspace `team`.
/// There the profile defaults to environment `main`, `work` keeps its ID, and every other name
/// leads to a replacement. Each stand-in appends what it was asked to `bin/<name>.calls`: `aws`
/// its arguments, and the helper the environment it was given and its request.
fn stand_in_cloud_tools(scratch: &Scratch) {
    let aws = r#"#!/bin/sh
printf '%s\n' "$*" >>"$0.calls"
case "$1 $2" in
    '--version ') printf 'aws-cli/2.15.0 Python/3.11.0 Linux/6.0\n' ;;
    'sts get-caller-identity')
        printf '{"Account":"999999999999","Arn":"arn:aws:iam::999999999999:root"}\n'
        ;;
    'ec2 describe-instances') printf '{"Reservations":[]}\n' ;;
esac
"#;
    scratch.write_executable("bin/aws", aws.as_bytes());
    let uv = r#"#!/bin/sh
IFS= read -r request
printf '%s %s %s\n' "$MODAL_ENVIRONMENT" "$PUMPKIN_MODAL_ENVIRONMENT_ID" "$request" >>"$0.calls"
name=${MODAL_ENVIRONMENT:-main}
case "$name" in
    main | work) id=en-$name ;;
    *) id=en-replacement ;;
esac
case "$request" in
    *'"call":"ready"'*)
        printf '{"ok":{"workspace":"team","environment":{"name":"%s","id":"%s"}}}' "$name" "$id"
        ;;
    *'"call":"list"'*) printf '{"ok":[]}' ;;
    *'"call":"delete"'*) printf '{"ok":{"failed":{}}}' ;;
esac
"#;
    scratch.write_executable("bin/uv", uv.as_bytes());
    // `pumpkin` looks for the helper beside itself, and `uv` stands in for running it.
    for helper in ["pumpkin-modal.py", "pumpkin-modal.py.lock"] {
        scratch.write(&format!(".pumpkin/bin/{helper}"), "");
    }
}

/// A lost run on `aws`, which left a sandbox there, and which `cancel` is asked to reap.
const CANCELLED: &str = "20261108-120800-0a000009";

/// A lost run on `aws`, whose configuration is gone.
const UNCONFIGURED: &str = "20261108-120900-0a00000a";

/// A lost run on `aws`, which the configuration that ran it no longer names.
const UNNAMED: &str = "20261108-121100-0a00000c";

#[test]
fn reaps_providers() {
    let scratch = Scratch::new();
    // No `aws` is on the `PATH`, so the provider `aws` can't be reached.
    let path = scratch.0.join("nowhere");
    let config = scratch.0.join("pumpkin.toml");
    scratch.write("pumpkin.toml", &format!("{BUILDKIT}\n{EC2}"));
    scratch.write(
        "bare.toml",
        &format!(
            "{BUILDKIT}\n{}\n{LOCAL}",
            containerd_table(Path::new("/run/containerd/containerd.sock"), "pumpkin")
        ),
    );
    // Each run's record, which names the configuration that ran it, and what its provider
    // reported.
    let records = [
        (CANCELLED, config),
        (UNCONFIGURED, scratch.0.join("gone.toml")),
        (UNNAMED, scratch.0.join("bare.toml")),
    ];
    for (id, config) in records {
        write_record(&scratch, id, true, None);
        let args = [
            "--runs".to_owned(),
            scratch.0.join("runs").display().to_string(),
            "--config".to_owned(),
            config.display().to_string(),
        ];
        let record = json!({ "record_version": "pumpkin.record/v1", "args": args });
        scratch.write(&format!("runs/{id}/record.json"), &record);
        let report = ec2_report("us-west-1", "123456789012", "pumpkin");
        let provided = json!({ "providers": { "aws": { "report": report } } });
        scratch.write(&format!("runs/{id}/provider.json"), &provided);
    }
    let sandbox = json!({ "provider": "aws", "id": "i-00000000000000039", "report": {} });
    scratch.write(&format!("runs/{CANCELLED}/jobs/0/sandbox.json"), &sandbox);
    let command = |args: &[&str]| {
        let mut command = scratch.pumpkin(args);
        command.args(["--runs", "runs"]).env("PATH", &path);
        ran(command, &scratch.0, false)
    };
    let steps = [command(&["cancel", CANCELLED]), command(&["reap"])];
    check(
        &scratch,
        steps.map(Step::Ran),
        false,
        &[],
        &expect![[r#"
            $ PATH=<scratch>/nowhere pumpkin cancel 20261108-120800-0a000009 --runs runs
            exit status: Some(3)
            pumpkin: run 20261108-120800-0a000009's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: `aws --version` didn't start: No such file or directory (os error 2): install AWS CLI v2 on `PATH`; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120800-0a000009, to stop reaping it
            pumpkin: run 20261108-120800-0a000009 was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run 20261108-120800-0a000009 failed: its driver ended without an outcome; its record is <scratch>/runs/20261108-120800-0a000009
            pumpkin: to run it again: pumpkin run --runs <scratch>/runs --config <scratch>/pumpkin.toml
            pumpkin: to remove what it left once its provider can be reached: pumpkin reap --runs <scratch>/runs
            $ PATH=<scratch>/nowhere pumpkin reap --runs runs
            exit status: Some(3)
            pumpkin: run 20261108-120800-0a000009's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: `aws --version` didn't start: No such file or directory (os error 2): install AWS CLI v2 on `PATH`; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120800-0a000009, to stop reaping it
            pumpkin: run 20261108-120900-0a00000a's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the configuration that ran it, <scratch>/gone.toml, can't be read (No such file or directory (os error 2)): put it back there, as it was when the run ran; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-120900-0a00000a, to stop reaping it
            pumpkin: run 20261108-120900-0a00000a was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: run 20261108-121100-0a00000c's sandboxes on provider `aws`, if it left any, can't be removed, as it can't be reached: the configuration that ran it, <scratch>/bare.toml, names no provider `aws`: put its `[providers.aws]` table back there, as it was when the run ran; once it can be, `pumpkin reap --runs <scratch>/runs` removes them, and if it is gone for good, remove the record, <scratch>/runs/20261108-121100-0a00000c, to stop reaping it
            pumpkin: run 20261108-121100-0a00000c was lost, as its driver ended without an outcome.json: it is now recorded as failed
            pumpkin: 3 runs ran on a provider that can't be reached, as said above: what each left there may remain
            pumpkin: to reap again once it can be reached: pumpkin reap --runs <scratch>/runs
            printed:
              20261108-120900-0a00000a
              20261108-121100-0a00000c"#]],
    );
}

/// For each lock that process `pid` holds or waits for on the file `path`, as `/proc/locks` lists
/// it, whether it waits.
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
