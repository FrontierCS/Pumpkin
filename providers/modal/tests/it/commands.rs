use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;
use std::time::Duration;

use modal::{Commands, Settings};
use provider::command::{Cause, Command, Failure, List, Pending, Service, Step};
use provider::operation::Time;
use provider::{Create, ListenDials, Listened, Role, RunTag, SandboxId, UnixTime};
use schema::ir::{Name, User};
use schema::sandbox::{LISTEN_PORT, Listening, RegistrationGrant, SANDBOXD_GRANT};
use schema::workflow::{MemoryBytes, Resources};
use serde_json::{Value, json};

const NOW: Duration = Duration::from_secs(20);
const BY: Duration = Duration::from_secs(30);

fn commands() -> Commands {
    let settings: Settings = serde_json::from_value(json!({
        "profile":"sample", "config":"/settings/modal.toml", "dials_from":"192.0.2.8",
        "images":{"registry":"registry","repository":"pumpkin/roles"},
        "classes":{"cpu":{"cpu_millis":1000,"memory_bytes":1_073_741_824,"startup_seconds":10}}
    }))
    .unwrap();
    settings.commands(
        Path::new("/tools/helper.py"),
        Path::new("/cache"),
        serde_json::from_value(json!({"name":"work","id":"en-work"})).unwrap(),
    )
}

fn run() -> RunTag {
    RunTag::try_from("run-1".to_owned()).unwrap()
}

fn start(commands: &Commands) -> Pending<'_, Result<Listened, String>> {
    launch(commands, Duration::new(120, 123)).unwrap()
}

fn launch(
    commands: &Commands,
    lifetime: Duration,
) -> Result<Pending<'_, Result<Listened, String>>, String> {
    let time = Time {
        machine: Duration::from_secs(9),
        now: NOW,
        by: BY + Duration::from_secs(1),
        unix: UnixTime::after_epoch(Duration::from_secs(1000)),
    };
    let create = Create {
        run: run(),
        name: Name::from_static("agent-0"),
        role: Role {
            name: Name::from_static("agent"),
            user: User {
                uid: NonZeroU32::MIN,
                gid: NonZeroU32::MIN,
            },
            resources: Resources {
                cpu_millis: NonZeroU64::new(1000).unwrap(),
                memory_bytes: MemoryBytes::try_from(NonZeroU64::new(1 << 30).unwrap()).unwrap(),
            },
            instances: NonZeroU32::MIN,
            companions: 0,
        },
        instance: 0,
        class: Name::from_static("cpu"),
        image: format!("im-a@sha256:{}", "1".repeat(64)).into(),
        sandboxd: format!("/bin/sandboxd@sha256:{}", "2".repeat(64)).into(),
        assets: vec![],
        ops: true,
        model: false,
        hard_end: time.unix.saturating_add(lifetime),
        by: time
            .unix
            .saturating_add(lifetime.min(BY.checked_sub(NOW).unwrap())),
    };
    let dials = ListenDials {
        main: Listening {
            grant: RegistrationGrant::from([0xab; 16]),
        },
        companions: vec![],
    };
    commands.start(&create, dials, time)
}

fn request<T>(job: &mut Pending<'_, T>, by: Duration) -> Value {
    let Step::Run(command) = job.step(NOW, None) else {
        panic!("expected a helper invocation")
    };
    input(command, by)
}

fn input(command: Command, by: Duration) -> Value {
    assert_eq!(command.by, by);
    assert_eq!(command.program, "uv");
    assert_eq!(
        command.arguments,
        [
            "run",
            "--frozen",
            "--quiet",
            "--no-config",
            "--script",
            "/tools/helper.py"
        ]
    );
    assert_eq!(command.retain_env, ["HOME", "PATH"]);
    assert!(
        command
            .env
            .contains(&("MODAL_PROFILE".into(), "sample".into()))
    );
    assert!(
        command
            .env
            .contains(&("MODAL_CONFIG_PATH".into(), "/settings/modal.toml".into()))
    );
    assert!(
        command
            .env
            .contains(&("MODAL_ENVIRONMENT".into(), "work".into()))
    );
    assert!(
        command
            .env
            .contains(&("PUMPKIN_MODAL_ENVIRONMENT_ID".into(), "en-work".into()))
    );
    serde_json::from_slice(&command.input.unwrap()).unwrap()
}

fn setup(job: &mut Pending<'_, Result<Listened, String>>) {
    let reply = json!({"ok":{
        "id":"sb-1",
        "phases":[{"name":"lookup","began_ns":9_010_000_000_u64,"took_ns":500}]
    }});
    let later = NOW + Duration::from_secs(3);
    let step = job.step(later, Some(Ok(serde_json::to_vec(&reply).unwrap())));
    assert!(matches!(step, Step::Claim(id) if id.as_str() == "sb-1"));
    let Step::Setup(command) = job.step(later, None) else {
        panic!("expected setup after recording the sandbox ID")
    };
    assert_eq!(
        input(command, BY),
        json!({
            "call":"setup", "id":"sb-1", "run":"run-1", "name":"agent-0",
            "ports":[LISTEN_PORT], "assets":[], "sidecars":[]
        })
    );
}

#[test]
fn a_launch_needs_a_supported_number_of_whole_seconds_before_dispatch() {
    let commands = commands();
    for lifetime in [
        Duration::ZERO,
        Duration::from_nanos(999_999_999),
        Duration::from_secs(86_401),
        Duration::MAX,
    ] {
        assert!(matches!(launch(&commands, lifetime), Err(why) if why.contains("hard end")));
    }
    for lifetime in [
        Duration::from_secs(1),
        Duration::from_hours(24),
        Duration::new(86_400, 999_999_999),
    ] {
        let mut job = launch(&commands, lifetime).unwrap();
        let hard_end = Duration::from_secs(1000) + lifetime;
        assert_eq!(
            request(&mut job, BY.min(NOW + lifetime))["hard_end_ns"],
            json!(hard_end.as_nanos())
        );
    }
}

#[test]
fn only_an_explicit_unsent_reply_withdraws_the_launch() {
    let commands = commands();
    let mut job = start(&commands);
    request(&mut job, BY);
    let reply = br#"{"unsent":"too late"}"#;
    assert!(matches!(
        job.step(NOW, Some(Ok(reply.to_vec()))),
        Step::Unsent
    ));
    assert!(matches!(job.step(NOW, None), Step::Done(Err(why)) if why == "too late"));
    for reply in [
        r#"{"error":"too late"}"#,
        r#"{"unsent":"too late","ok":{"id":"sb-1"}}"#,
        r#"{"unsent":"too late","unsent":"too late"}"#,
        r#"{"unsent":"too late"} junk"#,
        r#"{"unsent":true}"#,
        r#"{"unsent":" "}"#,
        "",
    ] {
        let mut job = start(&commands);
        request(&mut job, BY);
        let result = job.step(NOW, Some(Ok(reply.as_bytes().to_vec())));
        assert!(matches!(result, Step::Done(Err(why)) if why.contains("cleanup pending")));
    }
    for cause in [
        Cause::Unwatched,
        Cause::Exited {
            code: Some(1),
            stderr: reply.to_vec(),
        },
    ] {
        let mut job = start(&commands);
        request(&mut job, BY);
        let failure = Failure {
            cause,
            message: "too late".into(),
        };
        let result = job.step(NOW, Some(Err(failure)));
        assert!(matches!(result, Step::Done(Err(why)) if why.contains("cleanup pending")));
    }
    let mut job = start(&commands);
    request(&mut job, BY);
    setup(&mut job);
    assert!(matches!(
        job.step(NOW, Some(Ok(reply.to_vec()))),
        Step::Done(Err(why)) if why.contains("sandbox sb-1")
    ));
}

#[test]
fn create_claims_the_id_even_if_the_tunnel_is_unusable() {
    let commands = commands();
    for port in [443, 0, 65_536] {
        let mut job = start(&commands);
        let sent = request(&mut job, BY);
        assert_eq!(sent["call"], "create");
        assert_eq!(sent["run"], "run-1");
        assert_eq!(sent["source"], "192.0.2.8/32");
        assert_eq!(sent["ports"], json!([LISTEN_PORT]));
        assert_eq!(sent["hard_end_ns"], 1_120_000_000_123_u64);
        assert_eq!(sent["env"][SANDBOXD_GRANT], "ab".repeat(16));
        assert!(sent.get("sidecars").is_none());
        assert!(sent.get("assets").is_none());
        setup(&mut job);
        let reply = json!({"ok":{
            "tunnels":[{"host":"example.org","port":port}],
            "phases":[{"name":"tunnels","began_ns":12_010_000_000_u64,"took_ns":200}]
        }});
        let output = Some(Ok(serde_json::to_vec(&reply).unwrap()));
        let Step::Done(result) = job.step(NOW + Duration::from_secs(4), output) else {
            panic!("expected a completed create")
        };
        if port == 443 {
            let made = result.unwrap();
            assert_eq!(made.created.id.as_str(), "sb-1");
            assert_eq!(u32::from(made.main.port()), port);
            assert_eq!(made.created.phases[0].began, Duration::from_millis(10));
            assert_eq!(made.created.phases[0].took, Duration::from_nanos(500));
            assert_eq!(made.created.phases[1].began, Duration::from_millis(3010));
            assert_eq!(made.created.phases[1].took, Duration::from_nanos(200));
        } else {
            assert!(result.unwrap_err().contains("sandbox sb-1"));
        }
    }
}

#[test]
fn setup_failure_claims_the_sandbox_before_reporting_the_error() {
    let commands = commands();
    let mut job = start(&commands);
    request(&mut job, BY);
    setup(&mut job);
    let reply = br#"{"error":"the asset at /data wasn't mounted: RuntimeError: mount failed"}"#;
    let Step::Done(Err(why)) = job.step(BY, Some(Ok(reply.to_vec()))) else {
        panic!("expected a setup failure")
    };
    assert!(why.contains("sandbox sb-1"));
    assert!(why.contains("the asset at /data wasn't mounted"));

    let mut job = start(&commands);
    request(&mut job, BY);
    let reply = br#"{"error":"image lookup failed"}"#;
    assert!(matches!(
        job.step(NOW, Some(Ok(reply.to_vec()))),
        Step::Done(Err(why)) if why.contains("image lookup failed")
    ));
}

#[test]
fn setup_command_failure_never_restarts_creation() {
    let commands = commands();
    for cause in [
        Cause::Expired,
        Cause::TimedOut,
        Cause::Unstarted,
        Cause::Unwatched,
    ] {
        let mut job = start(&commands);
        request(&mut job, BY);
        setup(&mut job);
        let failure = Failure {
            cause,
            message: "failed helper".into(),
        };
        let Step::Done(Err(why)) = job.step(BY, Some(Err(failure))) else {
            panic!("expected a failed setup")
        };
        assert!(why.contains("sandbox sb-1"));
        assert!(why.contains("failed helper"));
    }
}

#[test]
fn an_invalid_id_can_neither_replace_a_launch_nor_enter_the_inventory() {
    let commands = commands();
    for id in ["sb-", "im-123", ""] {
        let mut job = start(&commands);
        request(&mut job, BY);
        let reply = json!({"ok":{"id":id,"phases":[]}});
        let output = Some(Ok(serde_json::to_vec(&reply).unwrap()));
        assert!(matches!(job.step(NOW, output), Step::Done(Err(_))));
        let mut list = commands.operations().list(&run(), List::Inventory);
        request(&mut list, NOW + Duration::from_mins(2));
        let reply = json!({"ok":["sb-valid",id]});
        let output = Some(Ok(serde_json::to_vec(&reply).unwrap()));
        assert!(matches!(list.step(NOW, output), Step::Done(Err(_))));
    }
}

#[test]
fn a_bad_timing_does_not_hide_an_assigned_id() {
    let commands = commands();
    let mut job = start(&commands);
    request(&mut job, BY);
    let reply = br#"{"ok":{"id":"sb-1","phases":1}}"#;
    assert!(matches!(
        job.step(NOW, Some(Ok(reply.to_vec()))),
        Step::Claim(id) if id.as_str() == "sb-1"
    ));
    assert!(matches!(job.step(NOW, None), Step::Done(Err(why)) if why.contains("sandbox sb-1")));
}

#[test]
fn a_lost_create_reply_leaves_cleanup_to_the_run_tag() {
    let commands = commands();
    let mut job = start(&commands);
    request(&mut job, BY);
    let timeout = Failure {
        cause: Cause::TimedOut,
        message: "the helper timed out".into(),
    };
    let Step::Done(Err(why)) = job.step(BY, Some(Err(timeout))) else {
        panic!("expected an uncertain create")
    };
    assert_eq!(
        why,
        "the Modal helper's `create`: the helper timed out: expected Modal to answer by then. \
         A lost reply can leave cleanup pending if Modal cannot find the sandbox by its run and launch tags"
    );
    let mut list = commands.operations().list(&run(), List::Inventory);
    assert_eq!(
        request(&mut list, NOW + Duration::from_mins(2)),
        json!({"call":"list","run":"run-1"})
    );
    let reply = br#"{"ok":["sb-1"]}"#.to_vec();
    let Step::Done(Ok(listed)) = list.step(BY, Some(Ok(reply))) else {
        panic!("expected listed sandboxes")
    };
    assert_eq!(listed, [SandboxId::from("sb-1".to_owned())]);
}

#[test]
fn startup_checks_watched_ids_for_confirmed_exits() {
    let commands = commands();
    let ids = ["sb-1", "sb-2"].map(|id| SandboxId::from(id.to_owned()));
    let mut ended = commands.operations().list(&run(), List::Ended(&ids));
    assert_eq!(
        request(&mut ended, NOW + Duration::from_mins(2)),
        json!({"call":"ended","run":"run-1","ids":["sb-1","sb-2"]})
    );
    let reply = br#"{"ok":["sb-2"]}"#.to_vec();
    let Step::Done(Ok(exits)) = ended.step(BY, Some(Ok(reply))) else {
        panic!("expected confirmed exits")
    };
    assert_eq!(exits, [ids[1].clone()]);
}

#[test]
fn delete_and_console_are_scoped_to_the_run() {
    let commands = commands();
    let ids = ["gone", "sb-a", "sb-b"].map(|id| SandboxId::from(id.to_owned()));
    let mut delete = commands.operations().delete(&run(), &ids);
    assert_eq!(
        request(&mut delete, NOW + Duration::from_mins(10)),
        json!({"call":"delete","run":"run-1","ids":["sb-a","sb-b"]})
    );
    let reply = br#"{"ok":{"failed":{"sb-b":"not ours"}}}"#.to_vec();
    let Step::Done(Err(failed)) = delete.step(BY, Some(Ok(reply))) else {
        panic!("expected partial failure")
    };
    assert_eq!(failed.why(&ids[0]), None);
    assert_eq!(failed.why(&ids[1]), None);
    assert!(failed.why(&ids[2]).unwrap().contains("not ours"));
    assert!(matches!(
        commands
            .operations()
            .delete(&run(), &ids[..1])
            .step(NOW, None),
        Step::Done(Ok(()))
    ));
    let mut console = commands.operations().console(&run(), &ids[1]);
    assert_eq!(
        request(&mut console, NOW + Duration::from_mins(2)),
        json!({"call":"console","run":"run-1","id":"sb-a"})
    );
    let reply = br#"{"error":"sandbox sb-a belongs to a different run."}"#.to_vec();
    assert!(
        matches!(console.step(BY, Some(Ok(reply))), Step::Done(Err(why)) if why.contains("belongs to a different run: fix what Modal reports"))
    );
}

#[test]
fn lost_launch_lookup_retries_only_an_empty_result_within_one_deadline() {
    let commands = commands();
    let name = Name::from_static("agent-0");
    let by = NOW + Duration::from_secs(30);
    let lookup = || commands.operations().locate(&run(), &name);
    let mut job = lookup();
    let sent = request(&mut job, by);
    assert_eq!(
        sent,
        json!({"call":"locate","run":"run-1","name":"agent-0"})
    );
    let empty = || Some(Ok(br#"{"ok":[]}"#.to_vec()));
    let Step::Sleep(at) = job.step(NOW, empty()) else {
        panic!("expected Modal to retry an empty lookup")
    };
    assert_eq!(at, NOW + Duration::from_secs(2));
    let Step::Run(retry) = job.step(at, None) else {
        panic!("expected a second lookup")
    };
    assert_eq!(retry.by, by);
    assert_eq!(
        serde_json::from_slice::<Value>(&retry.input.unwrap()).unwrap(),
        sent
    );
    let found = || Some(Ok(br#"{"ok":["sb-one"]}"#.to_vec()));
    assert!(matches!(job.step(at, found()), Step::Done(Ok(id)) if id.as_str() == "sb-one"));

    let mut job = lookup();
    request(&mut job, by);
    assert!(matches!(job.step(by, found()), Step::Done(Err(why)) if why.contains("agent-0")));

    let mut job = lookup();
    request(&mut job, by);
    assert!(
        matches!(job.step(by.checked_sub(Duration::from_secs(1)).unwrap(), empty()), Step::Sleep(at) if at == by)
    );
    assert!(matches!(job.step(by, None), Step::Done(Err(why)) if why.contains("agent-0")));
    for reply in [json!({"ok":["sb-"]}), json!({"ok":["sb-one","sb-two"]})] {
        let mut job = lookup();
        request(&mut job, by);
        let output = Some(Ok(serde_json::to_vec(&reply).unwrap()));
        assert!(matches!(job.step(NOW, output), Step::Done(Err(_))));
    }
}

#[test]
fn cleanup_distinguishes_environment_changes_from_older_records() {
    let report = |environment| {
        serde_json::from_value::<modal::Report>(json!({
            "workspace": "team",
            "environment": environment
        }))
    };
    let legacy = serde_json::from_value::<modal::Report>(json!({"workspace":"team"})).unwrap();
    let original = report(json!({"name":"work","id":"en-work"})).unwrap();
    let replacement = report(json!({"name":"work","id":"en-replacement"})).unwrap();
    assert!(legacy != original);
    assert!(original != replacement);
    for malformed in [
        Value::Null,
        json!({"name":"work"}),
        json!({"id":"en-work"}),
        json!({"name":"work","id":""}),
        json!({"name":"","id":"en-work"}),
    ] {
        assert!(report(malformed).is_err());
    }
}
