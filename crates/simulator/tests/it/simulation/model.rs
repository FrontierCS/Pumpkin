use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use route::Cut;
use runtime::{ModelOperation, Observation, Simulation, SimulationCall, SimulationFault as Fault};
use schema::frame;
use schema::ir::{Name, Sha256Digest};
use serde_json::{Value, json};

use super::{AGENT_OUTPUT, Setup, assert_clean, fixture, provider};

#[path = "../../../src/incident.rs"]
mod incident;
use incident::{Script, THOUGHT, answers, delivered};

fn drive(idle: u32, deadline: u64, pauses: &[u64], fault: Option<Fault>) -> Simulation {
    run(
        Script::streaming(idle, pauses, frame::MAX_BODY_BYTES),
        deadline,
        fault,
    )
}

fn run(script: Script, deadline: u64, fault: Option<Fault>) -> Simulation {
    let report = exercise(script, deadline, fault, None);
    assert_eq!(
        report
            .outcome
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .values(),
        [(Name::from_static("agent"), json!(AGENT_OUTPUT))]
    );
    report
}

fn exercise(
    script: Script,
    deadline: u64,
    fault: Option<Fault>,
    other: Option<&str>,
) -> Simulation {
    let provider = provider();
    let mut outputs = vec![vec![
        SimulationCall::submit(Name::from_static("submit"), AGENT_OUTPUT.into(), false),
        SimulationCall::submit(Name::from_static("submit"), AGENT_OUTPUT.into(), true),
    ]];
    if let Some(other) = other {
        outputs.push(super::submit("answer1", other));
    }
    let report = fixture(Setup::Model(deadline), outputs.len(), |placed, bodies| {
        script.run(
            placed,
            bodies,
            &super::task::single(&provider),
            super::schedule(7, fault),
            outputs,
        )
    });
    assert_clean(&provider.daemon.inventory());
    assert!(report.live.is_empty());
    assert_eq!(report.durable, report.files[Path::new("log.jsonl")].len());
    if let Some(fault) = fault {
        assert!(
            report
                .trace
                .iter()
                .any(|(_, step)| *step == Observation::Injected(fault))
        );
    }
    report
}

#[test]
fn only_new_model_items_count_towards_the_split_limit() {
    for last in [0, 64] {
        let items = (0..64)
            .chain([last])
            .map(|n| json!({"role":"user","parts":[{"text":n.to_string()}]}))
            .collect::<Vec<_>>();
        let body = json!({"contents":items});
        let mut script = Script::streaming(600, &[1], frame::MAX_BODY_BYTES);
        script.body = serde_json::to_vec(&body).unwrap();
        let report = run(script, 1000, Some(Fault::ConnectTimeout));
        let kept: Value =
            serde_json::from_slice(&report.files[Path::new("model/0.request")]).unwrap();
        let files = report.files.keys().filter(|p| p.starts_with("model/items"));
        assert_eq!(files.count(), 64);
        if last == 64 {
            assert_eq!(kept, body);
        } else {
            let digests: Vec<Sha256Digest> =
                serde_json::from_value(kept["contents"].clone()).unwrap();
            assert_eq!(digests[0], digests[64]);
        }
    }
}

#[test]
fn a_head_that_outgrows_its_gateway_frame_cuts_before_local_delivery() {
    for fault in [None, Some(Fault::PauseModel(Duration::from_secs(3)))] {
        cut_before_head(fault);
    }
}

fn cut_before_head(fault: Option<Fault>) {
    let mut script = Script::streaming(600, &[0, 1], 16);
    let padded = "\"".repeat(frame::MAX_MESSAGE_BYTES / 2);
    let reply = format!("HTTP/1.1 200 OK\r\nRetry-After: {padded}\r\nContent-Length: 0\r\n\r\n");
    script.responses[0] = vec![(Duration::ZERO, reply.into_bytes())];
    let report = run(script, 1000, fault);
    let messages = report
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::ModelRead {
                request,
                complete,
                bytes,
            } => Some((*request, *complete, *bytes)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(messages[0], (0, false, 0));
    assert_eq!(
        messages[1],
        (
            1,
            true,
            report.files[Path::new("model/1.response")].len() as u64
        )
    );
    assert_eq!(messages.len(), 2);
    let log = std::str::from_utf8(&report.files[Path::new("log.jsonl")]).unwrap();
    assert!(log.contains(&json!({"kind":"cut","reason":Cut::Downstream}).to_string()));
    assert!(
        report.outcome.unwrap().agents[0]
            .output
            .as_ref()
            .unwrap()
            .finalized
    );
}

#[test]
fn bodiless_replies_are_complete_only_after_the_gateway_end() {
    for (method, status, finalized) in [
        ("POST", 204, true),
        ("POST", 304, false),
        ("HEAD", 200, false),
    ] {
        let mut script = Script::streaming(600, &[0], 0);
        if method == "HEAD" {
            script.method = method;
            script.body.clear();
        }
        let reply = format!("HTTP/1.1 {status} Empty\r\n\r\n");
        script.responses[0] = vec![(Duration::ZERO, reply.into_bytes())];
        let report = run(script, 1000, None);
        assert!(report.trace.iter().any(|(_, event)| matches!(
            event,
            Observation::ModelRead {
                request: 0,
                complete: true,
                bytes: 0
            }
        )));
        assert_eq!(
            report.outcome.unwrap().agents[0]
                .output
                .as_ref()
                .unwrap()
                .finalized,
            finalized
        );
    }
}

#[test]
fn a_large_function_call_after_a_long_quiet_period() {
    let report = drive(600, 1000, &[305], None);
    let times = answers(&report, &[json!({"kind":"forwarded"})]);
    assert!(times.ended[0] >= Duration::from_secs(305));
    delivered(&report, &[false], frame::MAX_BODY_BYTES);
    assert_eq!(report, drive(600, 1000, &[305], None));
}

#[test]
fn idle_read_cuts_the_stream_and_the_agent_retries() {
    let report = drive(300, 1000, &[305, 1], None);
    let cut = Cut::IdleRead {
        seconds: NonZeroU32::new(300).unwrap(),
    };
    let times = answers(
        &report,
        &[
            json!({"kind":"cut","reason":cut}),
            json!({"kind":"forwarded"}),
        ],
    );
    assert_eq!(times.ended[0].as_secs(), 300);
    delivered(&report, &[true, false], frame::MAX_BODY_BYTES);
}

#[test]
fn a_paused_reader_leaves_the_other_stream_and_control_socket_runnable() {
    for seconds in [5, 40] {
        let pause = Duration::from_secs(seconds);
        let size = 64 * 1024;
        let replay = || {
            run(
                Script::concurrent(size),
                1000,
                Some(Fault::PauseModel(pause)),
            )
        };
        let report = replay();
        let counted = incident::concurrent(&report, size, pause);
        assert_eq!((counted.input, counted.output), (236, 122));
        assert_eq!(report, replay());
    }
}

#[test]
fn a_local_write_timeout_cancels_the_agent_with_its_output_saved() {
    let fault = Fault::PauseModel(Duration::from_secs(40));
    let report = drive(600, 240, &[305], Some(fault));
    let times = answers(&report, &[json!({"kind":"cut","reason":Cut::Cancelled})]);
    let mut trace = report.trace.iter();
    let paused = trace
        .find(|(_, event)| *event == Observation::Injected(fault))
        .unwrap()
        .0;
    let closed = trace
        .find(|(_, event)| {
            *event
                == Observation::ModelRead {
                    request: 0,
                    complete: false,
                    bytes: 0,
                }
        })
        .unwrap()
        .0;
    assert_eq!(closed.checked_sub(paused).unwrap().as_secs(), 30);
    assert!(times.ended[0] >= closed && times.ended[0] < Duration::from_secs(31));
    assert_eq!(
        report.files[Path::new("model/0.response")],
        THOUGHT.as_bytes()
    );
    assert_eq!(report.replies.len(), 1);
}

#[test]
fn a_blocked_gateway_spends_no_upstream_idle_time() {
    let fault = Fault::PauseGateway(Duration::from_secs(401));
    let report = drive(300, 1000, &[604], Some(fault));
    assert!(!incident::buffered(&report));
    let times = answers(&report, &[json!({"kind":"forwarded"})]);
    assert!(times.ended[0] >= Duration::from_secs(604));
    delivered(&report, &[false], frame::MAX_BODY_BYTES);
}

#[test]
fn the_judge_keeps_the_saved_output_after_the_stream_is_cancelled() {
    for (fault, reason) in [
        (Some(Fault::ExitDuringModel), Cut::Cancelled),
        (Some(Fault::ExtraModelData), Cut::Cancelled),
        (None, Cut::Deadline),
    ] {
        let report = drive(600, 240, &[305], fault);
        let times = answers(&report, &[json!({"kind":"cut","reason":reason})]);
        assert!(times.ended[0] < Duration::from_secs(305));
        assert_eq!(
            report.files[Path::new("model/0.response")],
            THOUGHT.as_bytes()
        );
        assert_eq!(report.replies.len(), 1);
    }
}

#[test]
fn a_connection_timeout_is_reported_before_the_work_deadline() {
    let report = drive(600, 1000, &[1], Some(Fault::ConnectTimeout));
    incident::connection_timeout(&report);
    assert_eq!(report.replies.len(), 1);
}

#[test]
fn a_401_arriving_just_before_the_deadline_still_refuses_the_key() {
    key_refusal_at_deadline(incident::UNAUTHORIZED);
}

#[test]
fn a_complete_gemini_key_error_arriving_just_before_the_deadline_still_refuses_the_key() {
    key_refusal_at_deadline(incident::INVALID_KEY);
}

fn key_refusal_at_deadline(refusal: incident::KeyRefusal) {
    struct Seen {
        report: Simulation,
        deadline: Duration,
        read: Duration,
        closed: Duration,
    }

    let observe = |delay| {
        let report = run(refusal.script(delay), 2, None);
        let start = report
            .events
            .iter()
            .find_map(|(at, event, _)| matches!(event, decision::Event::WorkStarted).then_some(*at))
            .unwrap();
        let read = report
            .trace
            .iter()
            .find_map(|(at, step)| {
                matches!(step, Observation::UpstreamRead(0, n) if *n > 0).then_some(*at)
            })
            .unwrap();
        let closed = report
            .trace
            .iter()
            .find_map(|(at, step)| matches!(step, Observation::UpstreamClose(0)).then_some(*at))
            .unwrap();
        Seen {
            report,
            deadline: start + Duration::from_secs(2),
            read,
            closed,
        }
    };
    // Replay the same schedule with the deadline just before the upstream closes,
    // then just after the read, before the driver decodes even the response head.
    let delay = Duration::from_secs(1);
    let control = observe(delay);
    refusal.check(&control.report, None);
    let edge = Duration::from_nanos(100);
    for offset in [
        control.deadline.checked_sub(control.closed).unwrap() + edge,
        control.deadline.checked_sub(control.read + edge).unwrap(),
    ] {
        let seen = observe(delay + offset);
        assert!(seen.read < seen.deadline && seen.deadline <= seen.closed);
        let agent = &seen.report.outcome.as_ref().unwrap().agents[0];
        assert_eq!(agent.work_end, decision::WorkEnd::Deadline);
        refusal.check(&seen.report, Some(Cut::Deadline));
    }
}

#[test]
fn the_gateway_pause_can_fall_on_either_side_of_the_first_event() {
    // One workload, two schedules differing by one byte. Both pause the
    // gateway as soon as the guest decodes the response head.
    let workload = "35bfaf8258a7062cf6ae958a11793fd3caeb5d926407fb1b";
    let run = |schedule| {
        super::simulator(&[
            "--only",
            "driver",
            "--seed",
            "0",
            "--count",
            "1",
            "--choices",
            &format!("{schedule}{workload}"),
        ])
        .unwrap()
    };
    for (batch, order, tokens, saved) in [
        (super::replay("343"), "blocked", 61, 0),
        (run("6d9c8061dd9fb9f6"), "blocked", 61, 0),
        (run("6d9c8033dd9fb9f6"), "buffered", 25, 1),
    ] {
        assert_eq!(batch["injected"], json!({"PauseGateway(401s)": 1}));
        let models = &batch["models"];
        assert_eq!(models["exchanges"], json!({order: 1}));
        assert_eq!(models["input_tokens"], 118);
        assert_eq!(models["output_tokens"], tokens);
        assert_eq!(models["saved_for_judge"], saved);
        assert_eq!(batch["outputs"]["replaced"], 1 - saved);
        assert_eq!(batch["judged"], 1);
        assert_eq!(batch["runner_leases"], 2);
    }
}

#[derive(serde::Deserialize)]
struct Logged {
    event: Option<ModelEvent>,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ModelEvent {
    ModelAnswered {
        kept: Value,
        first_byte_ns: String,
        first_token_ns: String,
    },
    #[serde(other)]
    Other,
}

fn kept(report: &Simulation) -> Value {
    let mut answers = serde_json::Deserializer::from_slice(&report.files[Path::new("log.jsonl")])
        .into_iter::<Logged>()
        .filter_map(|line| match line.unwrap().event {
            Some(ModelEvent::ModelAnswered {
                kept,
                first_byte_ns,
                first_token_ns,
            }) => {
                let byte = first_byte_ns.parse::<u64>().unwrap();
                let token = first_token_ns.parse::<u64>().unwrap();
                assert!(byte <= token && token < 1_000_000_000);
                Some(kept)
            }
            _ => None,
        });
    let answer = answers.next().unwrap();
    assert!(answers.next().is_none());
    answer
}

#[test]
fn a_buffered_token_keeps_its_arrival_time_through_storage_and_deadline() {
    for deadline in [2, 60] {
        let mut script = Script::streaming(1, &[0], 16);
        let response = &mut script.responses[0];
        let (_, token) = response.pop().unwrap();
        let first = &mut response[0].1;
        let headers = first.windows(4).position(|b| b == b"\r\n\r\n").unwrap() + 4;
        first.truncate(headers);
        let beat = ": heartbeat\n\n";
        first.extend_from_slice(format!("{:x}\r\n{beat}\r\n", beat.len()).as_bytes());
        first.extend_from_slice(&token);
        let fault = Fault::DelayModelReply(ModelOperation::Response, Duration::from_secs(5));
        let report = run(script, deadline, Some(fault));
        assert!(
            report
                .trace
                .iter()
                .any(|(_, event)| *event == Observation::Injected(fault))
        );
        let mut reads = report.trace.iter().filter_map(|(at, event)| {
            matches!(event, Observation::UpstreamRead(0, 1..)).then_some(at.as_nanos())
        });
        let arrival = reads.next().unwrap().to_string();
        assert_eq!(reads.next(), None);
        let mut answers =
            serde_json::Deserializer::from_slice(&report.files[Path::new("log.jsonl")])
                .into_iter::<Logged>()
                .filter_map(|line| match line.unwrap().event {
                    Some(ModelEvent::ModelAnswered {
                        first_byte_ns,
                        first_token_ns,
                        ..
                    }) => Some([first_byte_ns, first_token_ns]),
                    _ => None,
                });
        let [byte, token] = answers.next().unwrap();
        assert_eq!(byte, arrival);
        assert_eq!(token, arrival);
        assert!(answers.next().is_none());
    }
}

#[test]
fn another_agent_can_submit_during_model_file_writes() {
    submit_during(Fault::DelayModel);
}

#[test]
fn another_agent_can_submit_while_model_write_replies_are_delayed() {
    submit_during(Fault::DelayModelReply);
}

fn submit_during(delay_model: fn(ModelOperation, Duration) -> Fault) {
    use ModelOperation::{Request, Response, Sync};
    use schema::sandbox::op::Receipt;

    let delay = Duration::from_secs(5);
    for operation in [Request, Response, Sync] {
        let fault = delay_model(operation, delay);
        let other = "b".repeat(65_536);
        let report = exercise(
            Script::streaming(1, &[0], 16),
            60,
            Some(fault),
            Some(&other),
        );
        let mut events = report.trace.iter();
        let (start, _) = events
            .find(|(_, event)| *event == Observation::Injected(fault))
            .unwrap();
        let (accepted, _) = events
            .find(|(_, event)| {
                matches!(
                    event,
                    Observation::OutputRead {
                        slot: 1,
                        receipt: Some(Receipt::Accepted),
                        ..
                    }
                )
            })
            .unwrap();
        let (complete, _) = events
            .find(|(_, event)| {
                matches!(
                    event,
                    Observation::ModelRead {
                        request: 0,
                        complete: true,
                        ..
                    }
                )
            })
            .unwrap();
        assert!(start < accepted && *accepted < *start + delay && *complete >= *start + delay);
        assert_eq!(
            report.files[Path::new("jobs/0/got/2/alternate1")],
            other.as_bytes()
        );
        answers(&report, &[json!({"kind":"forwarded"})]);
        delivered(&report, &[false], 16);
        check_buffered(&report, operation);
        assert!(report.outcome.unwrap().result.is_ok());
    }
}

fn check_buffered(report: &Simulation, operation: ModelOperation) {
    let kept = kept(report);
    let first = THOUGHT.len() as u64;
    let second = report.files[Path::new("model/0.response")].len() as u64 - first;
    let request = kept["request"]["body_bytes"].as_u64().unwrap();
    let peak = if operation == ModelOperation::Request {
        request + first
    } else {
        request.max(first)
    };
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::ModelBuffered(peak.max(second)))
    );
    for part in ["request", "response"] {
        assert_eq!(
            kept[part]["bytes"],
            report.files[Path::new(&format!("model/0.{part}"))].len()
        );
    }
}

#[test]
fn a_late_response_write_cannot_extend_a_model_deadline() {
    use ModelOperation::Response;
    let delay = Duration::from_secs(10);
    for fault in [
        Fault::DelayModel(Response, delay),
        Fault::DelayModelReply(Response, delay),
    ] {
        let report = run(Script::streaming(1, &[1], 16), 2, Some(fault));
        let times = answers(&report, &[json!({"kind":"cut","reason": Cut::Deadline})]);
        assert_eq!(times.ended[0].as_secs(), 2);
        assert!(report.trace.last().unwrap().0 >= delay);
        assert_eq!(
            report.files[Path::new("model/0.response")],
            THOUGHT.as_bytes()
        );
        assert_eq!(kept(&report)["response"]["bytes"], THOUGHT.len());
        assert_eq!(report.replies.len(), 1);
    }
}

#[test]
fn a_failed_item_link_keeps_the_original_body_and_removes_its_temporary_file() {
    let report = run(
        Script::streaming(1, &[0], 16),
        60,
        Some(Fault::FailModelItem),
    );
    let sent = serde_json::from_slice::<Value>(incident::REQUEST)
        .unwrap()
        .to_string();
    assert_eq!(report.files[Path::new("model/0.request")], sent.as_bytes());
    assert!(
        !report
            .files
            .keys()
            .any(|path| path.starts_with("model/items"))
    );
    assert!(kept(&report)["request"].get("items").is_none());
    delivered(&report, &[false], 16);
}

#[test]
fn model_storage_failures_preserve_usage_and_only_claim_confirmed_bytes() {
    use ModelOperation::{Request, Response, Sync};
    for op in [Request, Response, Sync] {
        for fault in [Fault::FailModel(op), Fault::LoseModelReply(op)] {
            let report = run(Script::streaming(1, &[0], 16), 60, Some(fault));
            answers(&report, &[json!({"kind":"forwarded"})]);
            let kept = kept(&report);
            let log = std::str::from_utf8(&report.files[Path::new("log.jsonl")]).unwrap();
            assert_eq!(log.matches("model request 0 wasn't kept whole").count(), 1);
            match fault {
                Fault::LoseModelReply(_) => {
                    assert_eq!(kept, json!({}));
                    assert!(log.contains("model storage stopped before replying"));
                    let writes = report.trace.iter().filter(|(_, event)| {
                        *event
                            == Observation::ModelRecord {
                                number: 0,
                                operation: op,
                            }
                    });
                    assert_eq!(writes.count(), 1);
                }
                Fault::FailModel(Request) => {
                    assert_eq!(kept, json!({}));
                    assert!(!report.files.contains_key(Path::new("model/0.request")));
                }
                Fault::FailModel(Response) => {
                    assert_eq!(kept["response"]["bytes"], 0);
                    assert_eq!(report.files[Path::new("model/0.response")], b"");
                }
                Fault::FailModel(Sync) => {
                    assert!(log.contains("syncing it failed"));
                    assert_eq!(
                        kept["response"]["bytes"],
                        report.files[Path::new("model/0.response")].len()
                    );
                }
                _ => unreachable!("this table contains only model storage faults"),
            }
            assert!(
                report.outcome.unwrap().agents[0]
                    .output
                    .as_ref()
                    .unwrap()
                    .finalized
            );
        }
    }
}

#[test]
fn a_lost_recording_reply_cannot_claim_a_later_retry() {
    let report = run(
        Script::streaming(1, &[2, 0], 16),
        60,
        Some(Fault::LoseModelReply(ModelOperation::Sync)),
    );
    let cut = Cut::IdleRead {
        seconds: NonZeroU32::new(1).unwrap(),
    };
    let usage = answers(
        &report,
        &[
            json!({"kind":"cut","reason":cut}),
            json!({"kind":"forwarded"}),
        ],
    );
    assert_eq!((usage.input, usage.output), (236, 86));
    let log = &report.files[Path::new("log.jsonl")];
    let answers = serde_json::Deserializer::from_slice(log)
        .into_iter::<Logged>()
        .filter_map(|line| match line.unwrap().event {
            Some(ModelEvent::ModelAnswered { kept, .. }) => Some(kept),
            _ => None,
        });
    assert!(answers.eq([json!({}), json!({})]));
    assert_eq!(
        report.files[Path::new("model/0.response")],
        THOUGHT.as_bytes()
    );
    assert!(!report.files.contains_key(Path::new("model/1.response")));
    assert!(
        report.outcome.unwrap().agents[0]
            .output
            .as_ref()
            .unwrap()
            .finalized
    );
}

#[test]
fn a_late_model_sync_cannot_reopen_an_expired_session() {
    let delay = Duration::from_hours(24);
    let fault = Fault::DelayModelReply(ModelOperation::Sync, delay);
    let report = run(Script::streaming(1, &[0], 16), 2, Some(fault));
    let observed = answers(&report, &[json!({"kind":"forwarded"})]);
    assert!(observed.ended[0] < Duration::from_secs(1));
    let at = report
        .trace
        .iter()
        .find(|(_, event)| *event == Observation::Injected(fault))
        .unwrap()
        .0;
    let published = report
        .trace
        .iter()
        .find(|(_, event)| *event == Observation::Published)
        .unwrap()
        .0;
    assert!(at < published && published < at + delay);
    assert!(report.trace.last().unwrap().0 >= at + delay);
    assert_eq!(report.replies.len(), 1);
    assert!(
        !report.outcome.unwrap().agents[0]
            .output
            .as_ref()
            .unwrap()
            .finalized
    );
}

#[test]
fn a_large_request_can_reach_the_upstream_over_short_writes() {
    let mut script = Script::streaming(600, &[1], 16);
    let body = json!({"contents":[{"role":"user","parts":[{"text":"x".repeat(256 * 1024)}]}]});
    script.body = serde_json::to_vec(&body).unwrap();
    let report = run(script, 1000, None);
    delivered(&report, &[false], 16);
}
