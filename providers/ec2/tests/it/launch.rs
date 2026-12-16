use std::num::NonZeroU32;
use std::time::Duration;

use ec2::Instances;
use engine::CredentialHelper;
use provider::command::{Cause, Command, Failure, Job, List, Service as _, Step};
use provider::operation::Time;
use provider::{Create, ImageRef, Role, RunTag, SandboxId, SandboxdRef, UnixTime};
use schema::ir::Name;
use schema::sandbox::PrivateDial;
use serde_json::{Value, json};

use super::{ACCOUNT, INSTANCE, REGION, settings};

const NOW: Duration = Duration::from_secs(7);
const BY: Duration = Duration::from_secs(400);
const OTHER: &str = "i-11111111";
const THIRD: &str = "i-22222222";

fn instances(helper: Option<&CredentialHelper>) -> Instances {
    settings(8192)
        .unwrap()
        .instances(ACCOUNT.to_owned(), helper)
        .unwrap()
}

fn run() -> RunTag {
    RunTag::try_from("ours".to_owned()).unwrap()
}

fn create() -> Create {
    Create {
        run: run(),
        name: Name::from_static("agent-0"),
        role: Role {
            name: Name::from_static("agent"),
            user: serde_json::from_value(json!({"uid": 1000, "gid": 1000})).unwrap(),
            resources: serde_json::from_value(json!({"cpu_millis":1000, "memory_bytes":1 << 20}))
                .unwrap(),
            instances: NonZeroU32::MIN,
            companions: 0,
            trusted: None,
        },
        instance: 0,
        class: Name::from_static("cpu"),
        image: ImageRef::from("registry.example/role".to_owned()),
        assets: Vec::new(),
        sandboxd: SandboxdRef::from("registry.example/sandboxd".to_owned()),
        ops: true,
        model: true,
        hard_end: UnixTime::after_epoch(Duration::from_secs(1801)),
        by: UnixTime::after_epoch(Duration::from_secs(1600)),
    }
}

fn dial() -> PrivateDial {
    PrivateDial {
        gateway: "10.0.0.1:8888".parse().unwrap(),
    }
}

fn time() -> Time {
    Time {
        now: NOW,
        by: BY,
        unix: UnixTime::after_epoch(Duration::from_secs(1000)),
        machine: Duration::ZERO,
    }
}

#[expect(clippy::panic, reason = "the test expected a specific command")]
fn command<T>(step: Step<T>, service: &str, operation: &str) -> Command {
    let Step::Run(command) = step else {
        panic!("expected {operation}")
    };
    checked(command, service, operation)
}

#[expect(clippy::panic, reason = "launch visibility must be cancellable")]
fn visibility<T>(step: Step<T>) -> Command {
    let Step::Setup(command) = step else {
        panic!("expected a cancellable lookup")
    };
    checked(command, "ec2", "describe-instances")
}

fn checked(command: Command, service: &str, operation: &str) -> Command {
    assert_eq!(command.program, "aws");
    assert_eq!(command.arguments[0], service);
    assert_eq!(command.arguments[1], operation);
    assert_eq!(argument(&command, "--region"), REGION);
    assert!(
        command
            .arguments
            .iter()
            .any(|arg| arg == "--no-cli-auto-prompt")
    );
    assert!(command.arguments.iter().any(|arg| arg == "--no-cli-pager"));
    assert_eq!(
        command.retain_env,
        [
            "HOME",
            "PATH",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE"
        ]
    );
    command
}

fn argument<'a>(command: &'a Command, name: &str) -> &'a str {
    command
        .arguments
        .windows(2)
        .find(|pair| pair[0] == name)
        .unwrap()[1]
        .to_str()
        .unwrap()
}

fn failure(why: &str) -> Failure {
    exited(254, why)
}

fn exited(code: i32, stderr: &str) -> Failure {
    Failure {
        message: stderr.to_owned(),
        cause: Cause::Exited {
            code: Some(code),
            stderr: stderr.as_bytes().to_vec(),
        },
    }
}

fn launched() -> Vec<u8> {
    serde_json::to_vec(&json!({"Instances": [{"InstanceId": INSTANCE}]})).unwrap()
}

fn described(items: &[(&str, &str, &str)]) -> Vec<u8> {
    let instances: Vec<_> = items
        .iter()
        .map(|(id, state, tag)| {
            json!({
                "InstanceId": id, "State": {"Name": state},
                "Tags": [{"Key": "pumpkin:run", "Value": tag}]
            })
        })
        .collect();
    serde_json::to_vec(&json!({"Reservations": [{"Instances": instances}]})).unwrap()
}

fn check_launch(launch: &Command, helper: Option<&CredentialHelper>) {
    assert!(
        launch
            .env
            .contains(&("AWS_CLI_ERROR_FORMAT".into(), "json".into()))
    );
    assert_eq!(launch.by, BY);
    assert_eq!(launch.input, None);
    assert_eq!(
        argument(launch, "--launch-template"),
        "LaunchTemplateId=lt-0123456789abcdef0,Version=1"
    );
    assert_eq!(
        argument(launch, "--instance-initiated-shutdown-behavior"),
        "terminate"
    );
    assert_eq!(
        argument(launch, "--metadata-options"),
        "HttpEndpoint=enabled,HttpTokens=required,HttpPutResponseHopLimit=1"
    );
    let tags: Vec<Value> = serde_json::from_str(argument(launch, "--tag-specifications")).unwrap();
    assert_eq!(tags.len(), 2);
    for entry in &tags {
        assert_eq!(
            entry["Tags"][0],
            json!({"Key":"pumpkin:run", "Value":"ours"})
        );
    }
    let input = argument(launch, "--user-data");
    assert!(input.len() <= 16 * 1024);
    let start = ec2_boot::start_in(input).unwrap();
    assert_eq!(
        start.credential_helper.as_deref(),
        helper.map(CredentialHelper::as_str)
    );
    assert_eq!(start.hard_end_unix_seconds, 1801);
    assert_eq!(start.pulls_by_unix_seconds, 1600);
}

#[test]
fn launch_claims_before_scheduling_and_requires_visibility() {
    let helper = CredentialHelper::try_from("ecr-login".to_owned()).unwrap();
    for helper in [None, Some(&helper)] {
        let service = instances(helper);
        let mut job = service.start(&create(), dial(), time()).unwrap();
        let launch = command(job.step(NOW, None), "ec2", "run-instances");
        check_launch(&launch, helper);
        let accepted = Some(Ok(launched()));
        assert!(matches!(
            job.step(NOW, accepted),
            Step::Claim(id) if id.as_str() == INSTANCE
        ));
        let timer = command(job.step(NOW, None), "scheduler", "create-schedule");
        assert_eq!(timer.by, BY);
        assert_eq!(argument(&timer, "--name"), format!("ours.{INSTANCE}"));
        assert_eq!(
            argument(&timer, "--schedule-expression"),
            "at(1970-01-01T00:31:00)"
        );
        assert_eq!(argument(&timer, "--action-after-completion"), "DELETE");
        let query = visibility(job.step(NOW, Some(Ok(Vec::new()))));
        assert_eq!(query.by, NOW + Duration::from_secs(200));
        let Step::Sleep(at) = job.step(NOW, Some(Ok(described(&[])))) else {
            panic!("not visible yet")
        };
        assert_eq!(at, NOW + Duration::from_secs(5));
        let retry = visibility(job.step(at, None));
        assert_eq!(retry.by, query.by);
        let seen = described(&[(INSTANCE, "pending", "ours")]);
        let Step::Done(Ok((made, _))) = job.step(at, Some(Ok(seen))) else {
            panic!("expected a visible instance")
        };
        assert_eq!(made.id.as_str(), INSTANCE);
    }
}

#[test]
fn a_silent_listing_or_failed_timer_leaves_the_claim_for_cleanup() {
    let service = instances(None);
    for timer_failed in [true, false] {
        let mut job = service.start(&create(), dial(), time()).unwrap();
        command(job.step(NOW, None), "ec2", "run-instances");
        let launched = Some(Ok(launched()));
        assert!(matches!(job.step(NOW, launched), Step::Claim(_)));
        command(job.step(NOW, None), "scheduler", "create-schedule");
        if timer_failed {
            let result = job.step(NOW, Some(Err(failure("refused"))));
            assert!(matches!(result, Step::Done(Err(why)) if why.contains(INSTANCE)));
        } else {
            let describe = visibility(job.step(NOW, Some(Ok(Vec::new()))));
            assert!(matches!(
                job.step(NOW, Some(Ok(described(&[(INSTANCE, "running", "theirs")])))),
                Step::Sleep(_)
            ));
            let result = job.step(describe.by, None);
            assert!(matches!(result, Step::Done(Err(why)) if why.contains(INSTANCE)));
        }
    }
}

#[expect(clippy::panic, reason = "the instance must be looked up again")]
fn absent_again<T>(job: &mut dyn Job<T>, now: Duration, listed: Vec<u8>) -> Command {
    let Step::Sleep(at) = job.step(now, Some(Ok(listed))) else {
        panic!("expected another lookup");
    };
    assert_eq!(at, now + Duration::from_secs(5));
    let retry = command(job.step(at, None), "ec2", "describe-instances");
    assert!(matches!(
        job.step(at, Some(Ok(described(&[])))),
        Step::Sleep(_)
    ));
    retry
}

#[test]
fn teardown_only_targets_owned_instances_and_keeps_unconfirmed_timers() {
    let service = instances(None);
    let ids = [
        INSTANCE,
        OTHER,
        THIRD,
        "i-33333333",
        "i-44444444",
        "i-66666666",
    ]
    .map(|id| SandboxId::from(id.to_owned()));
    let mut job = service.operations().delete(&run(), &ids);
    command(job.step(NOW, None), "ec2", "describe-instances");
    let found = described(&[
        (INSTANCE, "running", "ours"),
        (OTHER, "pending", "ours"),
        (THIRD, "shutting-down", "ours"),
        ("i-33333333", "stopped", "theirs"),
        ("i-55555555", "running", "ours"),
        ("i-66666666", "terminated", ""),
    ]);
    let retry = absent_again(job.as_mut(), NOW, found);
    assert_eq!(
        argument(&retry, "--filters"),
        "Name=instance-id,Values=i-44444444"
    );
    assert_eq!(retry.by, NOW + Duration::from_secs(30));
    let now = retry.by;
    let terminate = command(job.step(now, None), "ec2", "terminate-instances");
    assert_eq!(argument(&terminate, "--instance-ids"), INSTANCE);
    let second = command(
        job.step(now, Some(Err(failure("rejected")))),
        "ec2",
        "terminate-instances",
    );
    assert_eq!(argument(&second, "--instance-ids"), OTHER);
    let verify = command(
        job.step(now, Some(Ok(Vec::new()))),
        "ec2",
        "describe-instances",
    );
    assert_eq!(verify.by, now + Duration::from_mins(10));
    let remaining = described(&[(OTHER, "running", "ours"), (THIRD, "terminated", "")]);
    let waiting = absent_again(job.as_mut(), now, remaining);
    assert_eq!(waiting.by, verify.by);
    assert_eq!(
        argument(&waiting, "--filters"),
        format!("Name=instance-id,Values={OTHER}")
    );
    let first = command(job.step(verify.by, None), "scheduler", "delete-schedule");
    assert_eq!(argument(&first, "--name"), format!("ours.{THIRD}"));
    let missing = Some(Err(failure(
        r#"{"Code":"ResourceNotFoundException","Message":"gone"}"#,
    )));
    let next = command(job.step(verify.by, missing), "scheduler", "delete-schedule");
    assert_eq!(argument(&next, "--name"), "ours.i-66666666");
    let Step::Done(Err(failed)) = job.step(verify.by, Some(Err(failure("not allowed")))) else {
        panic!("expected partial failures")
    };
    assert!(failed.why(&ids[0]).unwrap().contains("rejected"));
    assert!(failed.why(&ids[1]).unwrap().contains("may still run"));
    assert_eq!(failed.why(&ids[2]), None);
    assert!(
        failed
            .why(&ids[3])
            .unwrap()
            .contains("no sandbox of run `ours`")
    );
    assert!(failed.why(&ids[4]).unwrap().contains("may still run"));
    assert!(failed.why(&ids[5]).unwrap().contains("not allowed"));
}

#[test]
fn only_a_missing_schedule_counts_as_deleted_after_an_error() {
    let service = instances(None);
    let id = SandboxId::from(INSTANCE.to_owned());
    let missing = r#"{"Code":"ResourceNotFoundException","Message":"gone"}"#;
    let legacy = "An error occurred (ResourceNotFoundException) when calling the DeleteSchedule operation: gone";
    for (code, reply, deleted) in [
        (254, missing, true),
        (254, legacy, true),
        (253, missing, false),
        (255, legacy, false),
        (254, r#"["ResourceNotFoundException"]"#, false),
        (
            254,
            r#"{"Code":"ResourceNotFoundException","Code":"AccessDenied"}"#,
            false,
        ),
        (254, "An error occurred (ResourceNotFoundException)", false),
        (
            254,
            "An error occurred (ResourceNotFoundException) when calling the AssumeRole operation: gone",
            false,
        ),
        (
            254,
            r#"{"Code":"AccessDeniedException","Message":"An error occurred (ResourceNotFoundException)"}"#,
            false,
        ),
    ] {
        let mut job = service
            .operations()
            .delete(&run(), std::slice::from_ref(&id));
        command(job.step(NOW, None), "ec2", "describe-instances");
        let unset = command(
            job.step(NOW, Some(Ok(described(&[(INSTANCE, "terminated", "")])))),
            "scheduler",
            "delete-schedule",
        );
        assert!(
            unset
                .env
                .contains(&("AWS_CLI_ERROR_FORMAT".into(), "json".into()))
        );
        let Step::Done(result) = job.step(NOW, Some(Err(exited(code, reply)))) else {
            panic!("expected the result of deleting the timer")
        };
        assert_eq!(result.is_ok(), deleted, "{code}, {reply}");
    }
}

#[test]
fn confirming_a_pending_id_requires_ownership_or_termination() {
    let service = instances(None);
    let id = SandboxId::from(INSTANCE.to_owned());
    let invalid = SandboxId::from("not-an-instance".to_owned());
    assert!(
        service
            .operations()
            .confirm(&run(), &id, &json!("unknown"))
            .is_err()
    );
    assert!(
        service
            .operations()
            .confirm(&run(), &invalid, &Value::Null)
            .is_err()
    );

    let untagged = |id, state| {
        Ok(serde_json::to_vec(&json!({"Reservations": [{"Instances": [{
            "InstanceId": id, "State": {"Name": state}
        }]}]}))
        .unwrap())
    };
    for (reply, confirmed) in [
        (Ok(described(&[(INSTANCE, "pending", "ours")])), true),
        (Ok(described(&[(INSTANCE, "terminated", "ours")])), true),
        (untagged(INSTANCE, "terminated"), true),
        (untagged(INSTANCE, "shutting-down"), false),
        (untagged(INSTANCE, "running"), false),
        (untagged(OTHER, "terminated"), false),
        (Ok(described(&[])), false),
        (Ok(described(&[(OTHER, "running", "ours")])), false),
        (Ok(described(&[(INSTANCE, "running", "theirs")])), false),
        (Err(failure("lookup failed")), false),
    ] {
        let mut job = service
            .operations()
            .confirm(&run(), &id, &Value::Null)
            .unwrap();
        let query = command(job.step(NOW, None), "ec2", "describe-instances");
        assert_eq!(query.by, NOW + aws::CALL_TIMEOUT);
        assert_eq!(
            argument(&query, "--filters"),
            format!("Name=instance-id,Values={INSTANCE}")
        );
        let Step::Done(result) = job.step(NOW, Some(reply)) else {
            panic!("a confirmation takes exactly one lookup")
        };
        assert_eq!(result.is_ok(), confirmed, "{result:?}");
    }
}

#[test]
fn listing_and_console_check_run_ownership() {
    let service = instances(None);
    let watched = [INSTANCE, OTHER, THIRD].map(|id| SandboxId::from(id.to_owned()));
    for (which, expected) in [
        (List::Inventory, [INSTANCE, OTHER]),
        (List::Ended(&watched), [OTHER, THIRD]),
    ] {
        let mut list = service.operations().list(&run(), which);
        let query = command(list.step(NOW, None), "ec2", "describe-instances");
        assert_eq!(
            argument(&query, "--filters"),
            "Name=tag:pumpkin:run,Values=ours"
        );
        let seen = described(&[
            (INSTANCE, "running", "ours"),
            (OTHER, "stopped", "ours"),
            (THIRD, "terminated", "ours"),
            ("i-33333333", "running", "theirs"),
            ("i-44444444", "stopped", "theirs"),
        ]);
        let Step::Done(Ok(listed)) = list.step(NOW, Some(Ok(seen))) else {
            panic!("expected listing")
        };
        assert_eq!(listed, expected.map(|id| SandboxId::from(id.to_owned())));
    }

    let id = SandboxId::from(INSTANCE.to_owned());
    let mut console = service.operations().console(&run(), &id);
    command(console.step(NOW, None), "ec2", "describe-instances");
    assert!(matches!(
        console.step(NOW, Some(Ok(described(&[(INSTANCE, "running", "theirs")])))),
        Step::Done(Err(_))
    ));
    let mut console = service.operations().console(&run(), &id);
    command(console.step(NOW, None), "ec2", "describe-instances");
    command(
        console.step(NOW, Some(Ok(described(&[(INSTANCE, "running", "ours")])))),
        "ec2",
        "get-console-output",
    );
    let logs =
        serde_json::to_vec(&json!({"Output":"unrelated\n[1] pumpkin-ec2: reached\n"})).unwrap();
    let Step::Done(Ok(console)) = console.step(NOW, Some(Ok(logs))) else {
        panic!("expected console output")
    };
    assert_eq!(console.text, "pumpkin-ec2: reached\n");
}

#[test]
fn launch_errors_never_quote_user_data() {
    let service = instances(None);
    let mut oversized = create();
    oversized.image = ImageRef::from("x".repeat(16 * 1024));
    let Err(why) = service.start(&oversized, dial(), time()) else {
        panic!("oversized boot data reached the CLI")
    };
    assert!(why.contains("16 KiB") && !why.contains("xxx"), "{why}");

    for malformed in [true, false] {
        let mut job = service.start(&create(), dial(), time()).unwrap();
        let launch = command(job.step(NOW, None), "ec2", "run-instances");
        let input = argument(&launch, "--user-data");
        let output = if malformed {
            Ok(serde_json::to_vec(&json!({"Instances":[{"InstanceId":input}]})).unwrap())
        } else {
            Err(failure(input))
        };
        let Step::Done(Err(why)) = job.step(NOW, Some(output)) else {
            panic!("unexpected instance from a failed launch")
        };
        assert!(!why.contains("registry.example") && !why.contains("cloud-config"));
    }
}

#[test]
fn launch_failures_keep_the_code_without_exposing_the_message() {
    let service = instances(None);
    for (code, expected) in [
        (254, "InsufficientInstanceCapacity"),
        (253, "credentials"),
        (252, "arguments"),
    ] {
        let mut job = service.start(&create(), dial(), time()).unwrap();
        let launch = command(job.step(NOW, None), "ec2", "run-instances");
        let reply = json!({
            "Code":"InsufficientInstanceCapacity",
            "Message":argument(&launch, "--user-data"),
        });
        let Step::Done(Err(why)) = job.step(NOW, Some(Err(exited(code, &reply.to_string()))))
        else {
            panic!("expected a failed launch")
        };
        assert!(why.contains(expected), "{why}");
        assert!(!why.contains("registry.example") && !why.contains("cloud-config"));
    }
}

#[test]
fn conflicting_owners_do_not_authorize_a_termination() {
    let service = instances(None);
    let id = SandboxId::from(INSTANCE.to_owned());
    let mut job = service
        .operations()
        .delete(&run(), std::slice::from_ref(&id));
    command(job.step(NOW, None), "ec2", "describe-instances");
    let found = described(&[
        (INSTANCE, "running", "ours"),
        (INSTANCE, "running", "theirs"),
    ]);
    let Step::Done(Err(failed)) = job.step(NOW, Some(Ok(found))) else {
        panic!("conflicting metadata led to another command")
    };
    assert!(failed.why(&id).unwrap().contains("more than once"));
}

#[test]
fn locating_a_lost_launch_requires_its_run_and_token() {
    let service = instances(None);
    let create = create();
    let mut launch = service.start(&create, dial(), time()).unwrap();
    let sent = command(launch.step(NOW, None), "ec2", "run-instances");
    let token = argument(&sent, "--client-token");
    for (owner, reported, expected) in [
        ("ours", token, true),
        ("theirs", token, false),
        ("ours", "wrong", false),
    ] {
        let mut job = service.operations().locate(&create.run, &create.name);
        let mut now = NOW;
        for delay in [5, 10] {
            let query = command(job.step(now, None), "ec2", "describe-instances");
            assert_eq!(query.by, NOW + Duration::from_secs(30));
            assert_eq!(
                argument(&query, "--filters"),
                "Name=tag:pumpkin:run,Values=ours"
            );
            assert!(
                query
                    .arguments
                    .contains(&format!("Name=client-token,Values={token}").into())
            );
            let Step::Sleep(at) = job.step(now, Some(Ok(described(&[])))) else {
                panic!("expected a retry after an empty lookup")
            };
            assert_eq!(at, now + Duration::from_secs(delay));
            now = at;
        }
        command(job.step(now, None), "ec2", "describe-instances");
        let reply = json!({"Reservations":[{"Instances":[{
            "InstanceId": INSTANCE, "State":{"Name":"pending"}, "ClientToken": reported,
            "Tags":[{"Key":"pumpkin:run","Value":owner}]
        }]}]});
        let output = Some(Ok(serde_json::to_vec(&reply).unwrap()));
        let Step::Done(found) = job.step(now, output) else {
            panic!("expected a terminal lookup result")
        };
        assert_eq!(found.is_ok(), expected);
        if let Ok(id) = found {
            assert_eq!(id.as_str(), INSTANCE);
        }
    }
}

fn large_delete_ids() -> Vec<SandboxId> {
    (0..401)
        .map(|i| SandboxId::from(format!("i-{i:017x}")))
        .collect()
}

fn describe_batch<T>(step: Step<T>, batch: &[SandboxId], by: Duration) {
    let query = command(step, "ec2", "describe-instances");
    let values = batch
        .iter()
        .map(SandboxId::as_str)
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        argument(&query, "--filters"),
        format!("Name=instance-id,Values={values}")
    );
    assert_eq!(query.by, by);
}

#[test]
fn a_lookup_timeout_keeps_missing_and_unchecked_instances_pending() {
    let service = instances(None);
    let ids = large_delete_ids();
    let mut job = service.operations().delete(&run(), &ids);
    let by = NOW + aws::CALL_TIMEOUT;
    describe_batch(job.step(NOW, None), &ids[..200], by);
    describe_batch(job.step(NOW, Some(Ok(described(&[])))), &ids[200..400], by);
    let timeout = Failure {
        message: "timed out".into(),
        cause: Cause::TimedOut,
    };
    let Step::Done(Err(failed)) = job.step(by, Some(Err(timeout))) else {
        panic!("the lookup deadline elapsed");
    };
    for id in &ids {
        assert!(failed.why(id).is_some());
    }
    assert_eq!(failed.to_string().matches("timed out").count(), 1);
}

#[test]
fn large_deletes_keep_checking_later_instances_after_a_failed_batch() {
    let service = instances(None);
    let mut ids = large_delete_ids();
    ids.push(ids[0].clone());
    let mut job = service.operations().delete(&run(), &ids);
    let first = &ids[..200];
    let middle = &ids[200..400];
    let last = &ids[400..401];
    let id = last[0].as_str();
    let by = NOW + aws::CALL_TIMEOUT;
    describe_batch(job.step(NOW, None), first, by);
    let now = NOW + Duration::from_secs(1);
    describe_batch(
        job.step(now, Some(Err(failure("lookup failed")))),
        middle,
        by,
    );
    let mut instances: Vec<_> = middle
        .iter()
        .map(|id| (id.as_str(), "shutting-down", "ours"))
        .collect();
    instances.push((id, "terminated", ""));
    describe_batch(job.step(now, Some(Ok(described(&instances)))), last, by);
    let Step::Sleep(retry) = job.step(now, Some(Ok(described(&[])))) else {
        panic!("expected a retry for the missing instance");
    };
    assert_eq!(retry, now + Duration::from_secs(5));
    describe_batch(job.step(retry, None), last, now + Duration::from_secs(30));
    let found = described(&[(id, "running", "ours")]);
    let terminate = command(
        job.step(retry, Some(Ok(found))),
        "ec2",
        "terminate-instances",
    );
    assert_eq!(argument(&terminate, "--instance-ids"), id);

    let until = retry + Duration::from_mins(10);
    describe_batch(job.step(retry, Some(Ok(Vec::new()))), middle, until);
    let now = retry + Duration::from_secs(1);
    describe_batch(
        job.step(now, Some(Err(failure("wait failed")))),
        last,
        until,
    );
    let Step::Sleep(retry) = job.step(now, Some(Ok(described(&[])))) else {
        panic!("expected a retry for the unconfirmed termination");
    };
    assert_eq!(retry, now + Duration::from_secs(5));
    describe_batch(job.step(retry, None), last, until);
    let ended = described(&[(id, "terminated", "")]);
    let unset = command(
        job.step(retry, Some(Ok(ended))),
        "scheduler",
        "delete-schedule",
    );
    assert_eq!(argument(&unset, "--name"), format!("ours.{id}"));
    let Step::Done(Err(failed)) = job.step(retry, Some(Ok(Vec::new()))) else {
        panic!("only the last timer can be removed");
    };
    for id in first {
        assert!(failed.why(id).unwrap().contains("lookup failed"));
    }
    for id in middle {
        assert!(failed.why(id).unwrap().contains("wait failed"));
    }
    assert_eq!(failed.why(&last[0]), None);
}

#[test]
fn only_pinned_assets_reach_user_data() {
    let service = instances(None);
    let mut create = create();
    let digest = schema::ir::Sha256Digest::from([1; 32]);
    let image = schema::ir::Image::try_from(format!("sha256:{}", "ab".repeat(32))).unwrap();
    let published = ec2::published_asset(&digest.clone().into(), &image, false);
    let path = "/opt/--pumpkin-ec2-part/model data";
    create.assets.push(provider::HeldAsset {
        path: path.to_owned().try_into().unwrap(),
        reference: published.reference,
    });
    let mut job = service.start(&create, dial(), time()).unwrap();
    let launch = command(job.step(NOW, None), "ec2", "run-instances");
    let start = ec2_boot::start_in(argument(&launch, "--user-data")).unwrap();
    assert_eq!(start.assets.len(), 1);
    assert_eq!(start.assets[0].digest, digest);
    assert_eq!(start.assets[0].image, image);
    assert_eq!(start.assets[0].path.as_str(), path);
    create.assets[0].reference = format!("{digest}@mutable").into();
    assert!(service.start(&create, dial(), time()).is_err());
}
