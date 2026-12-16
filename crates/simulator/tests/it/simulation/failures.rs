use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use decision::{Action, Event, WorkEnd};
use runtime::{
    ListenerOperation, Observation, Simulation, SimulationFault as Fault, SimulationScript,
};
use schema::ir::Name;
use schema::sandbox::op::{CallReply, OpCall, OpReply, OutputReply, Receipt};
use schema::sandbox::{self, FromSandbox, HelloReply};
use serde_json::Value;
use stdx::reactor::Interest;

use super::{AGENT_OUTPUT, Setup, assert_clean, fixture, provider};

#[test]
fn rejecting_a_file_over_the_protocol_limit_leaves_the_next_call_usable() {
    let model = provider();
    let mut calls = super::submit("submit", "this file grew");
    calls.extend(super::submit("submit", AGENT_OUTPUT));
    let report = fixture(Setup::Complete, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(7, Some(Fault::OversizedFile)),
            vec![calls],
            SimulationScript::Direct,
        )
        .unwrap()
    });
    let limit = sandbox::MAX_OP_PAYLOAD_BYTES;
    let expected = format!("/workspace/output holds more than {limit} bytes: send at most that");
    assert!(report.trace.iter().any(|(_, observation)| matches!(
        observation, Observation::LocalRefusal {slot: 0, message} if message == &expected
    )));
    assert_eq!(
        report
            .events
            .iter()
            .filter(|(_, event, _)| matches!(event, Event::OpArrived { .. }))
            .count(),
        1
    );
    assert_eq!(report.replies.len(), 1);
    assert_eq!(report.payloads.len(), 1);
    let outcome = report.outcome.unwrap();
    let selected = outcome.agents[0].output.as_ref().unwrap();
    assert!(selected.finalized);
    assert_eq!(
        report.payloads[&selected.payload.digest].as_ref(),
        AGENT_OUTPUT.as_bytes()
    );
    assert_eq!(
        outcome.result.unwrap().values(),
        [(Name::from_static("agent"), serde_json::json!(AGENT_OUTPUT))]
    );
    assert_clean(&model.daemon.inventory());
}

fn inject(fault: Fault) -> Simulation {
    let model = provider();
    let setup = if fault == Fault::DelayedLaunch {
        Setup::ZeroGrace
    } else {
        Setup::Complete
    };
    let attempt = fixture(setup, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(7, Some(fault)),
            super::agent_calls(),
            runtime::SimulationScript::Direct,
        )
        .unwrap()
    });
    let reached: Vec<_> = attempt
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Injected(at) => Some(*at),
            _ => None,
        })
        .collect();
    assert_eq!(reached, [fault]);
    let end = model.daemon.clock.now();
    assert!(attempt.trace.iter().all(|(at, _)| *at <= end));
    if fault == Fault::StallOutput {
        assert!(end >= Duration::from_secs(1));
    }
    assert_clean(&model.daemon.inventory());
    assert!(attempt.live.is_empty());
    if let Err(stopped) = &attempt.outcome {
        let saved: Value =
            serde_json::from_slice(&attempt.files[Path::new("outcome.json")]).unwrap();
        let expected = match (fault, stopped) {
            (
                Fault::CrashAfterReply
                | Fault::LoseListenerReply(_)
                | Fault::LoseLinkedVerdict
                | Fault::LoseVerdictFile,
                _,
            ) => {
                serde_json::json!({"state": "failed", "reason": "its driver ended without an outcome"})
            }
            (_, runtime::Stopped::Failed(reason)) => {
                serde_json::json!({"state": "failed", "reason": reason})
            }
            (_, runtime::Stopped::Interrupted(signal)) => {
                serde_json::json!({"state": "interrupted", "signal": signal})
            }
        };
        assert_eq!(saved, expected);
        assert!(
            !attempt
                .trace
                .iter()
                .any(|(_, event)| matches!(event, Observation::Published))
        );
    }
    attempt
}

fn peer_bytes(report: &Simulation, id: u64) -> Vec<u8> {
    report
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Read(peer, bytes) if *peer == id => Some(bytes.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect()
}

fn failed_reply(report: &Simulation, id: u64) -> String {
    let bytes = peer_bytes(report, id);
    let mut stream = bytes.as_slice();
    sandbox::read_hello(&mut stream).unwrap().unwrap();
    let mut failures = Vec::new();
    while let Some((message, _)) = schema::frame::read::<FromSandbox>(&mut stream).unwrap() {
        match message {
            FromSandbox::Failed { message, .. } => failures.push(message),
            FromSandbox::Op { .. } | FromSandbox::OpData { .. } => panic!("unexpected op"),
            _ => {}
        }
    }
    assert_eq!(failures.len(), 1);
    failures.pop().unwrap()
}

#[test]
fn failed_put_is_a_single_sandbox_reply() {
    let report = super::run(7, Setup::MissingWorkspace);
    assert!(failed_reply(&report, 0).contains("workspace/.codex"));
}

#[test]
fn target_failures_reach_the_interpreter_at_the_call_site() {
    for (call, expected) in [
        (r#"target.get("/missing")"#, "getting /missing failed"),
        (r#"target.run(["verify"])"#, "no command script"),
        (r#"target.capture(["verify"])"#, "no command script"),
    ] {
        let report = super::run(7, Setup::Target(call));
        let message = failed_reply(&report, 1);
        let Err(decision::Failure::Error(why)) = report.outcome.unwrap().result else {
            panic!("expected {call} to fail");
        };
        assert!(
            why.contains("verify.star:2:5") && why.contains(call),
            "{why}"
        );
        assert!(why.contains(expected) && why.contains(&message), "{why}");
    }
}

fn no_output(report: &Simulation) {
    let arrivals = report
        .events
        .iter()
        .filter(|(_, event, _)| matches!(event, Event::OpArrived { .. }))
        .count();
    assert_eq!(
        arrivals,
        0,
        "stored payload count = {}",
        report.payloads.len()
    );
    assert!(report.payloads.is_empty());
    assert_eq!(report.replies, []);
    assert!(report.outcome.as_ref().unwrap().agents[0].output.is_none());
}

fn failed_start(report: &Simulation) {
    assert_eq!(report.deleted, [0, 1]);
    failed_agent(report);
}

fn failed_agent(report: &Simulation) {
    no_output(report);
    let startup: Vec<_> = report
        .events
        .iter()
        .filter_map(|(_, event, _)| match event {
            Event::AgentFailed { .. } | Event::WorkStarted => Some(event),
            _ => None,
        })
        .collect();
    assert!(
        matches!(
            startup.as_slice(),
            [Event::AgentFailed { .. }, Event::WorkStarted]
        ),
        "{startup:?}"
    );
    let outcome = report.outcome.as_ref().unwrap();
    assert!(matches!(
        outcome.agents[0].work_end,
        WorkEnd::AgentFailed(_)
    ));
    assert_eq!(
        outcome.result.as_ref().unwrap().values(),
        [(Name::from_static("agent"), Value::Null)]
    );
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn an_op_before_release_fails_the_agent_without_reaching_the_core() {
    let report = inject(Fault::EarlyOutput);
    let bytes = peer_bytes(&report, 0);
    let mut stream = bytes.as_slice();
    sandbox::read_hello(&mut stream).unwrap().unwrap();
    let (message, body) = schema::frame::read::<FromSandbox>(&mut stream)
        .unwrap()
        .unwrap();
    assert!(
        matches!(message, FromSandbox::Op { op: 0, size, .. } if size == AGENT_OUTPUT.len() as u64)
    );
    assert_eq!(body, b"");
    let data =
        schema::frame::encode(&FromSandbox::OpData { op: 0 }, AGENT_OUTPUT.as_bytes()).unwrap();
    let overlap = data.len().min(stream.len());
    assert!(overlap > 0);
    assert_eq!(&stream[..overlap], &data[..overlap]);
    failed_start(&report);
}

#[test]
fn an_incompatible_peer_reads_the_whole_refusal_before_close() {
    let report = inject(Fault::IncompatibleHello);
    let by = report
        .trace
        .iter()
        .find_map(|(_, event)| match event {
            Observation::Create { id: 0, by, .. } => Some(*by),
            _ => None,
        })
        .unwrap();
    let mut closed = false;
    let mut bytes = Vec::new();
    for (at, event) in &report.trace {
        match event {
            Observation::Write(0, chunk) => {
                assert!(!closed);
                bytes.extend_from_slice(chunk);
            }
            Observation::Close(0) => {
                assert!(!closed && *at < by);
                closed = true;
            }
            _ => {}
        }
    }
    assert!(closed);
    let mut stream = bytes.as_slice();
    let reply = sandbox::read_hello_reply(&mut stream).unwrap();
    let Some(HelloReply::Refused { message }) = reply else {
        panic!("expected a protocol refusal, received {reply:?}");
    };
    assert!(message.contains(&format!("protocol {}", sandbox::PROTOCOL_VERSION + 1)));
    assert_eq!(stream, b"");
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Blocked(0, Interest::Write)))
    );
    failed_start(&report);
}

#[test]
fn a_partial_output_cannot_be_accepted() {
    for fault in [Fault::TruncateOutput, Fault::StallOutput] {
        let report = inject(fault);
        let bytes = AGENT_OUTPUT.as_bytes();
        assert!(peer_bytes(&report, 0).ends_with(&bytes[..bytes.len() - 1]));
        no_output(&report);
        let outcome = report.outcome.unwrap();
        let agent = &outcome.agents[0];
        match fault {
            Fault::TruncateOutput => assert!(
                matches!(&agent.work_end, WorkEnd::AgentFailed(why) if why.contains("in a frame"))
            ),
            Fault::StallOutput => assert_eq!(agent.work_end, WorkEnd::Deadline),
            _ => unreachable!("only the two partial output faults are injected here"),
        }
    }
}

fn drafts(first: OpCall, fault: Option<Fault>) -> Simulation {
    let steps = BTreeMap::from([(Name::from_static("agent"), vec![(Duration::ZERO, first)])]);
    let draft = runtime::SimulationCall {
        grant: Name::from_static("draft"),
        arguments: BTreeMap::new(),
        payload: AGENT_OUTPUT.into(),
    };
    fixture(Setup::SaveOnly, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&provider()),
            super::schedule(7, fault),
            vec![vec![draft]],
            SimulationScript::Ops(steps),
        )
        .unwrap()
    })
}

#[test]
fn a_call_that_outgrows_the_gateway_header_leaves_the_next_op_usable() {
    let call = |length| OpCall::Call {
        grant: Name::from_static("draft"),
        arguments: BTreeMap::from([(Name::from_static("arg"), "x".repeat(length))]),
    };
    let empty = FromSandbox::Op {
        op: 0,
        call: call(0),
        size: 0,
    };
    let overhead = serde_json::to_vec(&empty).unwrap().len();
    let limit = schema::frame::MAX_MESSAGE_BYTES;
    let report = drafts(call(limit - overhead + 1), None);
    let expected = format!(
        "the message is {} bytes: a frame's message holds at most {limit}",
        limit + 1
    );
    assert!(report.trace.iter().any(|(_, event)| matches!(
        event, Observation::LocalRefusal { slot: 0, message } if message == &expected
    )));
    assert_eq!(report.replies.len(), 1);
    assert_eq!(
        report.outcome.unwrap().result.unwrap().values(),
        [(Name::from_static("agent"), Value::from(AGENT_OUTPUT))]
    );
}

#[test]
fn cutting_the_last_output_preserves_an_earlier_op_on_the_same_grant() {
    for fault in [None, Some(Fault::TruncateOutput), Some(Fault::StallOutput)] {
        let save = OpCall::Call {
            grant: Name::from_static("draft"),
            arguments: BTreeMap::new(),
        };
        let report = drafts(save, fault);
        let expected = if fault.is_some() {
            let bytes = AGENT_OUTPUT.as_bytes();
            assert!(peer_bytes(&report, 0).ends_with(&bytes[..bytes.len() - 1]));
            assert_eq!(report.replies.len(), 1);
            ""
        } else {
            assert_eq!(report.replies.len(), 2);
            AGENT_OUTPUT
        };
        for reply in &report.replies {
            assert!(matches!(
                reply,
                OpReply::Call(CallReply::Output(OutputReply {
                    returned: Receipt::Stored,
                    ..
                }))
            ));
        }
        let result = report.outcome.unwrap().result.unwrap();
        assert_eq!(
            result.values(),
            [(Name::from_static("agent"), Value::from(expected))]
        );
    }
}

fn logged_reply(bytes: &[u8]) -> Option<OpReply> {
    #[derive(serde::Deserialize)]
    struct Line {
        #[serde(default)]
        actions: Vec<serde_json::Value>,
    }
    serde_json::Deserializer::from_slice(bytes)
        .into_iter::<Line>()
        .flat_map(|line| line.unwrap().actions)
        .find_map(|action| serde_json::from_value(action.get("reply")?.clone()).ok())
}

#[test]
fn an_unsynced_receipt_never_reaches_the_agent() {
    for fault in [Fault::Append, Fault::Sync] {
        let report = inject(fault);
        assert!(report.outcome.is_err());
        assert_eq!(report.replies, []);
        assert_eq!(
            report.payloads.values().next().unwrap().as_ref(),
            AGENT_OUTPUT.as_bytes()
        );
        let log = &report.files[Path::new("log.jsonl")];
        let failed = report
            .trace
            .iter()
            .position(|(_, event)| *event == Observation::Injected(fault))
            .unwrap();
        let batch = report.trace[..failed]
            .iter()
            .rev()
            .find_map(|(_, event)| match event {
                Observation::Append {
                    line,
                    durable: true,
                } => Some(line),
                _ => None,
            })
            .unwrap();
        assert!(log.ends_with(b"\n"));
        assert_eq!(report.durable, log.len());
        assert!(matches!(
            logged_reply(batch),
            Some(OpReply::Call(CallReply::Output(_)))
        ));
        if fault == Fault::Append {
            assert_eq!(logged_reply(log), None);
            assert!(!log.ends_with(batch));
            assert!(report.trace.iter().any(
                |(_, event)| matches!(event, Observation::Truncated { before, after }
                if *after == log.len() && before - after == batch.len() - 1)
            ));
        } else {
            let Observation::SyncFailed { durable } = report.trace[failed + 1].1 else {
                panic!("expected the receipt sync to fail")
            };
            assert_eq!(logged_reply(&log[..durable]), None);
            // The final sync covers the receipt and cleanup, after decisions have stopped.
            assert_eq!(logged_reply(log), logged_reply(batch));
            assert!(!log.ends_with(batch));
        }
    }
}

#[test]
fn the_log_records_an_interrupt_before_cleanup_and_a_failure_after_it() {
    for fault in [Fault::InterruptAppend, Fault::Sync] {
        let report = inject(fault);
        let log = &report.files[Path::new("log.jsonl")];
        assert_eq!(report.durable, log.len());
        assert_eq!(report.replies, []);
        let lines = serde_json::Deserializer::from_slice(log)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let [.., first, last] = lines.as_slice() else {
            panic!("missing the log's final entries")
        };
        let stopped = report.outcome.unwrap_err();
        let (note, deletion) = match (fault, &stopped) {
            (Fault::InterruptAppend, runtime::Stopped::Interrupted(_)) => (first, last),
            (Fault::Sync, runtime::Stopped::Failed(_)) => (last, first),
            _ => panic!("{fault:?} stopped the run with {stopped}"),
        };
        assert_eq!(note["note"], format!("the run {stopped}"));
        assert_eq!(deletion["event"]["kind"], "sandbox_deleted");
    }
}

#[test]
fn a_short_append_keeps_the_complete_line_before_the_failed_receipt() {
    fixture(Setup::Complete, 2, |placed, bodies| {
        let model = provider();
        let report = runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(32, Some(Fault::Append)),
            vec![super::submit("submit", "v"), super::submit("answer1", "v")],
            SimulationScript::Direct,
        )
        .unwrap();
        let failed = report
            .trace
            .iter()
            .position(|(_, e)| *e == Observation::Injected(Fault::Append))
            .unwrap();
        let batch = report.trace[..failed]
            .iter()
            .rev()
            .find_map(|(_, event)| match event {
                Observation::Append {
                    line,
                    durable: true,
                } => Some(line),
                _ => None,
            })
            .unwrap();
        let mut lines = batch.split_inclusive(|byte| *byte == b'\n');
        let retained = lines.next().unwrap();
        let torn = lines.next().unwrap();
        assert_eq!(lines.next(), None);
        assert!(matches!(
            logged_reply(torn),
            Some(OpReply::Call(CallReply::Output(_)))
        ));
        let log = &report.files[Path::new("log.jsonl")];
        assert!(log.ends_with(retained));
        assert_eq!(report.durable, log.len());
        assert_eq!(logged_reply(log), None);
        assert_eq!(report.replies, []);
        assert!(report.outcome.is_err());
        assert!(report.trace.iter().any(|(_, event)| matches!(event,
            Observation::Truncated { before, after } if *after == log.len() && before - after == torn.len() - 1)));
        assert_clean(&model.daemon.inventory());
    });
}

#[test]
fn failed_storage_and_a_lost_append_reply_leave_different_durable_prefixes() {
    for fault in [Fault::Payload, Fault::LoseAppendReply] {
        let report = inject(fault);
        assert!(report.outcome.is_err());
        assert_eq!(report.replies, []);
        assert_eq!(report.deleted, [0]);
        let log = &report.files[Path::new("log.jsonl")];
        assert_eq!(report.durable, log.len());
        let mut stored = report.trace.iter().filter_map(|(_, event)| match event {
            Observation::Stored(payload) => Some(payload),
            _ => None,
        });
        if fault == Fault::Payload {
            assert_eq!(stored.next(), None);
            assert!(report.payloads.is_empty());
            assert_eq!(logged_reply(log), None);
        } else {
            let payload = stored.next().unwrap();
            assert_eq!(stored.next(), None);
            assert_eq!(&*report.payloads[&payload.digest], AGENT_OUTPUT.as_bytes());
            assert!(matches!(
                logged_reply(log),
                Some(OpReply::Call(CallReply::Output(_)))
            ));
            assert!(
                !report
                    .trace
                    .iter()
                    .any(|(_, event)| matches!(event, Observation::Truncated { .. }))
            );
        }
    }
}

#[test]
fn a_payload_wait_keeps_the_other_gateway_readable_without_acknowledging_either_save() {
    let delay = Duration::from_millis(100);
    fixture(Setup::Complete, 2, |placed, bodies| {
        for fault in [Fault::DelayPayload(delay), Fault::DelayAppendReply(delay)] {
            let model = provider();
            let report = runtime::simulate(
                placed,
                bodies,
                &super::task::single(&model),
                super::schedule(7, Some(fault)),
                vec![
                    super::submit("submit", "one"),
                    super::submit("answer1", "b".repeat(16384)),
                ],
                SimulationScript::Direct,
            )
            .unwrap();
            let mut events = report.trace.iter();
            let &(began, _) = events
                .find(|(_, e)| *e == Observation::Injected(fault))
                .unwrap();
            let until = began + delay;
            let pending = events
                .take_while(|(at, _)| *at < until)
                .map(|(_, event)| event)
                .collect::<Vec<_>>();
            assert!(
                pending
                    .iter()
                    .any(|event| matches!(event, Observation::Read(1, bytes) if !bytes.is_empty()))
            );
            assert!(
                !pending
                    .iter()
                    .any(|event| matches!(event, Observation::OutputRead { .. }))
            );
            let first_save = report
                .trace
                .iter()
                .find_map(|(at, event)| matches!(event, Observation::Stored(_)).then_some(*at))
                .unwrap();
            if fault == Fault::DelayPayload(delay) {
                assert!(first_save >= until);
            } else {
                assert!(first_save <= began);
            }
            let accepted = report
                .trace
                .iter()
                .filter_map(|(at, event)| {
                    matches!(
                        event,
                        Observation::OutputRead {
                            receipt: Some(Receipt::Accepted),
                            ..
                        }
                    )
                    .then_some(*at)
                })
                .collect::<Vec<_>>();
            assert_eq!(accepted.len(), 2);
            assert!(accepted.iter().all(|at| *at >= until));
            assert_eq!(report.files[Path::new("jobs/0/got/1/agent")], b"one");
            assert_eq!(
                report.files[Path::new("jobs/0/got/2/alternate1")],
                vec![b'b'; 16384]
            );
            report.outcome.unwrap().result.unwrap();
            assert_clean(&model.daemon.inventory());
        }
    });
}

#[test]
fn a_failed_driver_holds_its_reservation_until_the_last_write_returns() {
    use containerd::simulation::Fault::Before;
    use containerd::simulation::Rpc::DeleteContainer;

    let delay = Duration::from_secs(6);
    fixture(Setup::Complete, 2, |placed, bodies| {
        for fault in [Fault::DelayPayload(delay), Fault::DelayAppendReply(delay)] {
            let model = provider();
            model.daemon.arm(Before(DeleteContainer), 0);
            let mut first = super::request(placed, bodies, "first", Duration::ZERO);
            first.outputs = vec![
                super::submit("unknown", ""),
                super::submit("answer1", vec![98; 4096]),
            ];
            first.schedule.fault = Some(fault);
            let next = |name, seconds| {
                let mut run = super::request(placed, bodies, name, Duration::from_secs(seconds));
                run.outputs.push(super::submit("answer1", "second"));
                run
            };
            let runs = vec![first, next("early", 1), next("later", 7)];
            let reports = runtime::simulate_runs(&super::task::single(&model), runs).unwrap();
            let report = reports[0].as_ref().unwrap();
            assert!(report.outcome.is_err());
            assert_eq!(model.daemon.inventory().pending_fault(), None);
            let at = |event: &Observation| report.trace.iter().find(|(_, e)| e == event).unwrap().0;
            let due = at(&Observation::Injected(fault)) + delay;
            assert!(at(&Observation::Delete(0)) < due);
            assert!(at(&Observation::Deleted(1)) < due);
            assert_eq!(report.deleted, [1]);
            assert!(report.trace.last().unwrap().0 >= due);
            let refused = reports[1].as_ref().unwrap_err();
            assert!(
                refused.to_string().contains("hold 16 of the 24"),
                "{refused}"
            );
            assert!(reports[2].as_ref().unwrap().outcome.is_ok());
            let live = model.daemon.inventory();
            assert_eq!(live.faulted_id.as_deref(), Some("first.agent-0"));
            assert!(
                live.containers
                    .keys()
                    .map(String::as_str)
                    .eq(["first.agent-0"])
            );
            drop(live);
            manual_cleanup(&model, report, "first", "first.agent-0");
        }
    });
}

#[test]
fn a_write_past_the_hard_end_waits_for_its_completion() {
    let delay = Duration::from_hours(365 * 24);
    for fault in [Fault::DelayPayload(delay), Fault::DelayAppendReply(delay)] {
        let report = inject(fault);
        assert!(
            matches!(report.outcome, Err(runtime::Stopped::Failed(ref why)) if why.contains("hard end"))
        );
        assert_eq!(report.replies, []);
        let log = &report.files[Path::new("log.jsonl")];
        assert!(logged_reply(log).is_some());
        assert_eq!(report.durable, log.len());
        assert!(
            report
                .trace
                .iter()
                .any(|(at, e)| *at >= delay && matches!(e, Observation::Deleted(_)))
        );
        let expired = job(7, b"saved".to_vec(), Some(fault), Duration::from_hours(12));
        assert!(expired.trace.iter().any(|(at, event)| matches!(
            event,
            Observation::WaitFailed { job: None, .. } if *at >= Duration::from_hours(12) && *at < delay
        )));
        assert!(expired.trace.last().unwrap().0 >= delay);
        assert!(
            matches!(expired.outcome, Err(runtime::Stopped::Failed(ref why)) if why.contains("hard end"))
        );
    }
}

#[test]
fn late_receipt_keeps_the_output_without_reopening_a_finished_agent() {
    let report = inject(Fault::DelayAppendReply(Duration::from_secs(61)));
    assert_eq!(report.replies, []);
    let outcome = report.outcome.unwrap();
    assert_eq!(outcome.agents[0].work_end, WorkEnd::Finalized);
    assert_eq!(
        outcome.result.unwrap().values(),
        [(Name::from_static("agent"), serde_json::json!(AGENT_OUTPUT))]
    );
    let log = &report.files[Path::new("log.jsonl")];
    assert_eq!(report.durable, log.len());
    assert!(matches!(
        logged_reply(log),
        Some(OpReply::Call(CallReply::Output(_)))
    ));
}

#[test]
fn another_run_finishes_while_a_file_or_socket_operation_is_outstanding() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let delay = Duration::from_secs(5);
        for fault in [
            Fault::DelayLoad(delay),
            Fault::DelayListenerReply(ListenerOperation::Bind, delay),
            Fault::DelayListenerReply(ListenerOperation::Unlink, delay),
        ] {
            let model = provider();
            let mut held = super::request(placed, bodies, "held", Duration::ZERO);
            held.schedule.fault = Some(fault);
            let start = Duration::from_secs(1);
            let other = super::request(placed, bodies, "other", start);
            let reports =
                runtime::simulate_runs(&super::task::single(&model), vec![held, other]).unwrap();
            let held = reports[0].as_ref().unwrap();
            let other = reports[1].as_ref().unwrap();
            let began = held
                .trace
                .iter()
                .find(|(_, e)| *e == Observation::Injected(fault))
                .unwrap()
                .0;
            let completed = held
                .trace
                .iter()
                .find(|(_, e)| {
                    matches!(
                        (fault, e),
                        (Fault::DelayLoad(_), Observation::Loaded(0))
                            | (
                                Fault::DelayListenerReply(ListenerOperation::Bind, _),
                                Observation::Checkpoint(0)
                            )
                            | (
                                Fault::DelayListenerReply(ListenerOperation::Unlink, _),
                                Observation::Read(0, _)
                            )
                    )
                })
                .unwrap()
                .0;
            assert!(began < start);
            assert!(start + other.trace.last().unwrap().0 < completed);
            assert!(began + delay <= completed);
            for (run, name) in [(held, "held"), (other, "other")] {
                assert_eq!(run.files[Path::new("jobs/0/got/1/agent")], name.as_bytes());
                assert_eq!(run.cleanup_error, None);
                assert!(run.outcome.as_ref().unwrap().result.is_ok());
            }
            assert_clean(&model.daemon.inventory());
        }
    });
}

#[test]
fn listener_failures_keep_the_agent_off_the_session() {
    use ListenerOperation::{Bind, Unlink};

    for op in [Bind, Unlink] {
        for fault in [
            Fault::FailListener(op),
            Fault::LoseListenerReply(op),
            Fault::DelayListenerReply(op, Duration::from_secs(15)),
        ] {
            let report = inject(fault);
            let observed = |expected| {
                report
                    .trace
                    .iter()
                    .filter(|(_, event)| *event == expected)
                    .count()
            };
            assert_eq!(observed(Observation::Listener(0, op)), 1);
            assert_eq!(observed(Observation::Checkpoint(0)) > 0, op == Unlink);
            assert!(
                !report
                    .trace
                    .iter()
                    .any(|(_, event)| matches!(event, Observation::Read(0, _)))
            );
            if fault == Fault::LoseListenerReply(op) {
                assert!(report.outcome.is_err());
                assert_eq!(observed(Observation::Reaped), 1);
            } else {
                failed_agent(&report);
                match op {
                    Bind => assert_eq!(report.deleted, [1]),
                    Unlink => {
                        assert_eq!(report.deleted, [0, 1]);
                        if let Fault::DelayListenerReply(_, delay) = fault {
                            let at =
                                |event| report.trace.iter().find(|(_, e)| *e == event).unwrap().0;
                            assert!(
                                at(Observation::Delete(0))
                                    < at(Observation::Injected(fault)) + delay
                            );
                        }
                    }
                }
                assert_eq!(
                    observed(Observation::Listener(0, Unlink)),
                    usize::from(fault != Fault::FailListener(Bind))
                );
            }
        }
    }
}

#[test]
fn a_failed_or_lost_payload_read_never_supplies_the_judge() {
    for fault in [Fault::Load, Fault::LoseLoadReply] {
        let report = inject(fault);
        assert_eq!(report.replies.len(), 1);
        assert_eq!(report.deleted, [0, 1]);
        assert!(!report.sandboxes[&1].contains_key(Path::new("/workspace/agent")));
        if fault == Fault::Load {
            assert!(matches!(
                report.outcome.unwrap().result,
                Err(decision::Failure::Error(_))
            ));
        } else {
            assert!(report.outcome.is_err());
        }
    }
}

#[test]
fn a_payload_read_at_the_judge_deadline_cannot_resume_the_body() {
    let baseline = super::run(7, Setup::Complete);
    let started = baseline
        .events
        .iter()
        .find_map(|(at, event, _)| matches!(event, Event::CallStarted { .. }).then_some(*at))
        .unwrap();
    let reading = baseline
        .trace
        .iter()
        .find_map(|(at, event)| matches!(event, Observation::Load { .. }).then_some(*at))
        .unwrap();
    let timeout = (started + Duration::from_secs(120))
        .checked_sub(reading)
        .unwrap();
    for delay in [timeout, timeout + Duration::from_secs(1)] {
        let report = inject(Fault::DelayLoad(delay));
        assert_eq!(report.replies.len(), 1);
        assert!(report.outcome.unwrap().result.is_err());
        assert!(!report.sandboxes[&1].contains_key(Path::new("/workspace/agent")));
        assert!(
            report
                .events
                .iter()
                .any(|(_, event, _)| matches!(event, Event::CallTimedOut { .. }))
        );
        // A completion returned with the timeout loses the tie. A later read is cancelled.
        assert_eq!(
            report
                .trace
                .iter()
                .any(|(_, event)| *event == Observation::Loaded(0)),
            delay == timeout
        );
    }
}

#[test]
fn hard_end_preserves_a_timely_final_return() {
    let baseline = super::run(7, Setup::Complete);
    let at = baseline
        .events
        .iter()
        .find_map(|(at, event, _)| matches!(event, Event::CallReturned { .. }).then_some(*at))
        .unwrap();
    let timely = inject(Fault::HardEndAfter(at));
    assert_eq!(timely.outcome, baseline.outcome);
    assert_eq!(timely.cleanup_error, None);
    let published = timely
        .trace
        .iter()
        .position(|(_, event)| *event == Observation::Published)
        .unwrap();
    let sequence = &timely.trace[published - 5..=published];
    let [
        (
            issued,
            Observation::Append {
                durable: true,
                line,
            },
        ),
        (jump, Observation::Injected(Fault::HardEndAfter(after))),
        (ack, Observation::Appended),
        (requested, Observation::Publishing),
        (linked, Observation::VerdictLinked),
        (published, Observation::Published),
    ] = sequence
    else {
        panic!("unexpected final decision trace: {sequence:?}");
    };
    assert_eq!(*issued, at);
    assert_eq!(*after, at);
    assert!(issued < jump && jump < ack);
    assert_eq!(ack, requested);
    assert!(requested < linked && linked < published);
    assert!(
        timely.files[Path::new("log.jsonl")][..timely.durable]
            .windows(line.len())
            .any(|bytes| bytes == line)
    );

    let before = at.checked_sub(Duration::from_nanos(1)).unwrap();
    let late = inject(Fault::HardEndAfter(before));
    assert!(late.outcome.is_err());
    assert!(late.events.iter().any(|(_, event, actions)| {
        matches!(event, Event::Tick) && matches!(actions.as_slice(), [Action::Abandon])
    }));
}

#[test]
fn hard_end_during_work_cleanup_prevents_the_final_sandbox() {
    let baseline = super::run(7, Setup::Complete);
    let at = baseline
        .trace
        .iter()
        .find_map(|(at, event)| matches!(event, Observation::FinishWork).then_some(*at))
        .unwrap();
    let late = inject(Fault::HardEndAfter(at));
    assert!(late.outcome.is_err());
    assert!(
        !late
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Create { id: 1, .. }))
    );
}

#[test]
fn failed_publication_stops_before_judge_deletion() {
    let report = inject(Fault::Publish);
    assert!(report.outcome.is_err());
    assert!(
        report
            .events
            .iter()
            .flat_map(|(_, _, actions)| actions)
            .any(|action| matches!(action, Action::Finish { .. }))
    );
    let cleanup: Vec<_> = report
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Injected(_) | Observation::Deleted(1) | Observation::Delete(1) => {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cleanup,
        [
            &Observation::Injected(Fault::Publish),
            &Observation::Deleted(1)
        ]
    );
}

#[test]
fn directory_sync_failure_keeps_the_linked_verdict() {
    let report = inject(Fault::FailVerdictDirectory);
    let baseline = super::run(7, Setup::Complete);
    assert_eq!(report.outcome, baseline.outcome);
    let saved: Value = serde_json::from_slice(&report.files[Path::new("outcome.json")]).unwrap();
    let expected: Value =
        serde_json::from_slice(&baseline.files[Path::new("outcome.json")]).unwrap();
    assert_eq!(saved["verdict"], expected["verdict"]);
    assert_eq!(saved["agents"], expected["agents"]);
    assert_eq!(saved["cleanup"], "pending");
    let Some(runtime::Stopped::Failed(why)) = report.cleanup_error else {
        panic!("missing directory sync failure");
    };
    assert!(why.contains("directory"));
    assert_eq!(saved["cleanup_error"], why);
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Delete(1) | Observation::Published))
    );
    assert_eq!(report.deleted, [0, 1]);
}

#[test]
fn recovery_preserves_the_verdict_if_its_link_survived() {
    for (fault, failure) in [
        (
            Fault::LoseVerdictFile,
            Some("the driver stopped before linking the verdict"),
        ),
        (
            Fault::LoseLinkedVerdict,
            Some("the machine stopped before syncing the directory"),
        ),
        (Fault::CrashBeforeVerdictSync, None),
        (Fault::LoseVerdictDirectory, None),
    ] {
        let report = inject(fault);
        let survived = failure.is_none();
        if let Some(reason) = failure {
            assert_eq!(
                report.outcome,
                Err(runtime::Stopped::Failed(reason.to_owned()))
            );
        }
        let path = Path::new("outcome.json");
        let before = report.before_reap.as_ref().unwrap();
        assert_eq!(before.contains_key(path), survived);
        assert_eq!(report.outcome.is_ok(), survived);
        assert_eq!(report.cleanup_error, None);
        let events: Vec<_> = report
            .trace
            .iter()
            .filter_map(|(_, event)| match event {
                Observation::Publishing
                | Observation::VerdictLinked
                | Observation::Published
                | Observation::Injected(_)
                | Observation::Recovered { .. }
                | Observation::Delete(1)
                | Observation::Deleted(1)
                | Observation::Reaped => Some(event),
                _ => None,
            })
            .collect();
        let mut expected = vec![Observation::Publishing];
        if fault != Fault::LoseVerdictFile {
            expected.push(Observation::VerdictLinked);
        }
        if fault == Fault::LoseVerdictDirectory {
            expected.push(Observation::Published);
        }
        if survived {
            let mut saved: Value = serde_json::from_slice(&before[path]).unwrap();
            assert_eq!(saved["cleanup"], "pending");
            saved.as_object_mut().unwrap().remove("cleanup");
            assert_eq!(
                saved,
                serde_json::from_slice::<Value>(&report.files[path]).unwrap()
            );
        }
        expected.extend([
            Observation::Injected(fault),
            Observation::Recovered {
                claims: 1,
                published: survived,
            },
            Observation::Deleted(1),
            Observation::Reaped,
        ]);
        assert_eq!(events, expected.iter().collect::<Vec<_>>());
    }
}

#[test]
fn an_interrupt_drains_each_submitted_verdict_before_the_sweep() {
    let baseline = super::run(7, Setup::Complete);
    for event in [Observation::Publishing, Observation::VerdictLinked] {
        let at = baseline.trace.iter().find(|(_, e)| *e == event).unwrap().0;
        let fault = Fault::InterruptAfter(at);
        let report = inject(fault);
        assert_eq!(report.outcome, baseline.outcome);
        assert_eq!(
            report.cleanup_error,
            Some(runtime::Stopped::Interrupted(runtime::Signal::Term))
        );
        let events = report
            .trace
            .iter()
            .map(|(_, event)| event)
            .collect::<Vec<_>>();
        let index = events.iter().position(|e| **e == event).unwrap();
        assert_eq!(*events[index + 1], Observation::Injected(fault));
        assert!(events[index + 2..].contains(&&Observation::Published));
        assert!(!events.contains(&&Observation::Delete(1)));
        assert_eq!(report.deleted, [0, 1]);
    }
}

#[test]
fn another_run_can_finish_during_either_verdict_sync() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        // The final return is timely even if the sync runs past the hard end.
        let delay = decision::lasts(placed);
        for fault in [
            Fault::DelayVerdictFile(delay),
            Fault::DelayVerdictDirectory(delay),
        ] {
            let model = provider();
            let mut held = super::request(placed, bodies, "held", Duration::ZERO);
            held.schedule.fault = Some(fault);
            let start = Duration::from_secs(1);
            let other = super::request(placed, bodies, "other", start);
            let runs =
                runtime::simulate_runs(&super::task::single(&model), vec![held, other]).unwrap();
            let held = runs[0].as_ref().unwrap();
            let other = runs[1].as_ref().unwrap();
            for (run, name) in [(held, "held"), (other, "other")] {
                let outcome = run.outcome.as_ref().unwrap();
                assert_eq!(
                    outcome.result.as_ref().unwrap().values(),
                    [(Name::from_static("agent"), serde_json::json!(name))]
                );
                assert_eq!(run.cleanup_error, None);
                assert_eq!(run.deleted, [0, 1]);
            }
            let time = |event| held.trace.iter().find(|(_, e)| *e == event).unwrap().0;
            let began = time(Observation::Injected(fault));
            let linked = time(Observation::VerdictLinked);
            let published = time(Observation::Published);
            let finished = start + other.trace.last().unwrap().0;
            assert!(began < start && finished < published);
            assert!(published > decision::lasts(placed));
            if fault == Fault::DelayVerdictFile(delay) {
                assert!(finished < linked && linked >= time(Observation::Publishing) + delay);
            } else {
                assert!(linked < began && published >= linked + delay);
            }
            let closed = time(Observation::Close(1));
            assert!(published <= closed && closed <= time(Observation::Delete(1)));
            assert_clean(&model.daemon.inventory());
        }
    });
}

#[test]
fn record_and_recovery_delays_must_fit_on_the_host_clock() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let day = Duration::from_hours(24);
        let late = Duration::from_secs(u64::MAX).checked_sub(5 * day).unwrap();
        for (start, delay) in [
            (late, 6 * day),
            (late, 5 * day + Duration::from_nanos(999_999_998)),
            (Duration::from_secs(1), Duration::MAX),
            (Duration::ZERO, Duration::MAX),
        ] {
            for fault in [
                Fault::CrashAfterReply,
                Fault::DelayVerdictDirectory(delay),
                Fault::DelayVerdictFile(delay),
                Fault::DelayProviderConnect(delay),
                Fault::FailInspectionConnect(delay),
                Fault::DelayProviderRead(delay),
                Fault::DelayProviderUnlink(delay),
                Fault::DelayCheckpoint(delay),
                Fault::DelayTree(runtime::TreeOperation::Stage, delay),
                Fault::DelayTreeReply(runtime::TreeOperation::Readback, delay),
                Fault::DelayPayload(delay),
                Fault::DelayAppendReply(delay),
                Fault::DelayLoad(delay),
            ] {
                let model = provider();
                let mut run = super::request(placed, bodies, "late", start);
                run.schedule.fault = Some(fault);
                if fault == Fault::CrashAfterReply {
                    run.recovery = runtime::SimulationRecovery::ReapAfter(delay);
                }
                let error =
                    runtime::simulate_runs(&super::task::single(&model), vec![run]).unwrap_err();
                assert!(
                    error.to_string().contains("overflows the host clock"),
                    "{error}"
                );
                assert!(model.daemon.inventory().reached.is_empty());
            }
        }
        let model = provider();
        let mut run = super::request(placed, bodies, "late", late);
        let fault = Fault::DelayVerdictDirectory(Duration::from_secs(20));
        run.schedule.fault = Some(fault);
        let runs = runtime::simulate_runs(&super::task::single(&model), vec![run]).unwrap();
        let report = runs[0].as_ref().unwrap();
        assert!(report.outcome.is_ok());
        assert_eq!(report.cleanup_error, None);
        assert!(
            report
                .trace
                .iter()
                .any(|(_, event)| *event == Observation::Injected(fault))
        );
        assert_clean(&model.daemon.inventory());
    });
}

pub(super) fn before_task_dispatch() -> Duration {
    // The third checkpoint authorizes Tasks/Create. Its predecessor proves
    // that the task cannot appear after teardown.
    super::run(7, Setup::Complete)
        .trace
        .iter()
        .filter_map(|(at, event)| matches!(event, Observation::Checkpoint(0)).then_some(*at))
        .nth(2)
        .unwrap()
}

#[test]
fn an_interrupt_before_task_dispatch_rolls_back_the_checkpoint() {
    let at = before_task_dispatch();
    let report = inject(Fault::InterruptAfter(at));
    assert_eq!(
        report.outcome.unwrap_err(),
        runtime::Stopped::Interrupted(runtime::Signal::Term)
    );
    assert!(report.trace.windows(5).any(|events| matches!(
        events,
        [
            (_, Observation::Checkpoint(0)),
            (_, Observation::Injected(Fault::InterruptAfter(_))),
            (_, Observation::CancelCreate(0)),
            (_, Observation::Listener(0, ListenerOperation::Unlink)),
            (_, Observation::Checkpoint(0))
        ]
    )));
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Accept(_)))
    );
}

#[test]
fn stopping_after_a_create_checkpoint_keeps_the_claim_for_recovery() {
    use containerd::simulation::Rpc;

    for fault in [Fault::CrashAfterCheckpoint, Fault::LoseCheckpoint] {
        let model = provider();
        let report = fixture(Setup::Complete, 1, |placed, bodies| {
            runtime::simulate(
                placed,
                bodies,
                &super::task::single(&model),
                super::schedule(7, Some(fault)),
                super::agent_calls(),
                runtime::SimulationScript::Direct,
            )
            .unwrap()
        });
        assert!(report.trace.windows(2).any(|events| matches!(
            events,
            [
                (_, Observation::Checkpoint(0)),
                (_, Observation::Injected(applied))
            ] if *applied == fault
        )));
        let live = model.daemon.inventory();
        assert!(!live.reached.contains_key(&Rpc::CreateLease));
        // One list discovers leftovers, another tries to confirm the pending lease.
        assert_eq!(live.reached[&Rpc::ListLeases], 2);
        assert_clean(&live);
        let why = report.outcome.unwrap_err().to_string();
        assert!(why.contains("simulation.agent-0 is still pending"), "{why}");
        let saved: Value =
            serde_json::from_slice(&report.files[Path::new("outcome.json")]).unwrap();
        assert_eq!(saved["state"], "failed");
        assert_eq!(saved["cleanup"], "pending");
    }
}

#[test]
fn a_slow_checkpoint_does_not_postpone_the_startup_deadline() {
    let delay = Duration::from_secs(12);
    let report = inject(Fault::DelayCheckpoint(delay));
    let at = |check: fn(&Observation) -> bool| {
        report
            .trace
            .iter()
            .find_map(|(at, event)| check(event).then_some(*at))
            .unwrap()
    };
    let cancelled =
        at(|event| matches!(event, Observation::Close(0) | Observation::CancelCreate(0)));
    let saved = at(|event| matches!(event, Observation::Checkpoint(0)));
    assert!(
        cancelled < delay && saved >= delay,
        "{cancelled:?} {saved:?}"
    );
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Accept(0)))
    );
}

#[test]
fn stopping_after_the_receipt_preserves_the_synced_prefix() {
    let report = inject(Fault::CrashAfterReply);
    assert!(report.outcome.is_err());
    assert!(matches!(
        report.replies.as_slice(),
        [OpReply::Call(CallReply::Output(OutputReply {
            returned: Receipt::Accepted,
            ..
        }))]
    ));
    assert_eq!(
        report.payloads.values().next().unwrap().as_ref(),
        AGENT_OUTPUT.as_bytes()
    );
    let log = &report.files[Path::new("log.jsonl")];
    assert_eq!(log.len(), report.durable);
    assert_eq!(logged_reply(log).as_ref(), report.replies.first());
    assert_eq!(report.deleted, [0]);
    assert_eq!(report, inject(Fault::CrashAfterReply));
}

fn manual_cleanup(
    model: &containerd_provider::Simulated,
    report: &Simulation,
    run: &str,
    id: &str,
) {
    use provider::{RunTag, SandboxId, Sweep};

    let bytes = &report.files[Path::new(ownership::FILE)];
    let snapshot = ownership::Snapshot::read(run, bytes.as_slice()).unwrap();
    let mut claims = snapshot
        .slots
        .values()
        .filter(|slot| slot.deleted() != Some(true));
    assert!(matches!(claims.next(), Some(ownership::Receipt::Created {
        id: held, delete: Some(ownership::Deletion::Failed), ..
    }) if held == id));
    assert!(claims.next().is_none());
    let run = RunTag::try_from(run.to_owned()).unwrap();
    model
        .delete(&run, &[SandboxId::from(id.to_owned())])
        .unwrap();
    assert_clean(&model.daemon.inventory());
}

#[test]
fn a_failed_delete_lets_the_other_delete_finish_before_the_sweep() {
    use std::num::NonZeroUsize;

    use containerd::simulation::{Daemon, Fault as Failure, Rpc};
    use containerd_provider::Simulated;

    let model = Simulated::new(Daemon::new(NonZeroUsize::new(127).unwrap()));
    model.daemon.arm(Failure::Before(Rpc::RemoveSnapshot), 0);
    let report = fixture(Setup::Complete, 2, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(10_447_205_928_597_635_436, None),
            vec![
                super::submit("submit", vec![1; 5]),
                super::submit("answer1", vec![2; 4]),
            ],
            runtime::SimulationScript::Direct,
        )
        .unwrap()
    });
    assert!(report.outcome.is_err());
    let live = model.daemon.inventory();
    assert_eq!(live.pending_fault(), None);
    let held = live.faulted_id.clone().unwrap();
    assert!(live.containers.keys().eq([&held]));
    assert!(live.snapshots.keys().eq([&held]));
    assert!(live.tasks.is_empty());
    assert_eq!(live.logs.len(), 1);
    assert_eq!(live.reached[&Rpc::DeleteTask], 2);
    assert_eq!(live.reached[&Rpc::RemoveSnapshot], 2);
    assert_eq!(live.reached[&Rpc::DeleteContainer], 1);
    assert_eq!(report.deleted.len(), 1);
    assert_ne!(held, format!("simulation.agent-{}", report.deleted[0]));
    drop(live);
    manual_cleanup(&model, &report, "simulation", &held);
}

#[test]
fn a_lost_judge_delete_reply_preserves_the_published_verdict() {
    use containerd::simulation::Fault::After;
    use containerd::simulation::Rpc;

    let model = provider();
    model.daemon.arm(After(Rpc::DeleteContainer), 1);
    let report = fixture(Setup::Complete, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(&model),
            super::schedule(7, None),
            super::agent_calls(),
            runtime::SimulationScript::Direct,
        )
        .unwrap()
    });
    let inventory = model.daemon.inventory();
    assert_eq!(inventory.pending_fault(), None);
    assert_eq!(inventory.faulted_id.as_deref(), Some(super::JUDGE));
    assert_eq!(inventory.lost_replies, [Rpc::DeleteContainer]);
    assert_clean(&inventory);
    assert_eq!(inventory.reached[&Rpc::GetContainer], 2);
    drop(inventory);
    let Some(runtime::Stopped::Failed(error)) = &report.cleanup_error else {
        panic!("the judge deletion failed after publication")
    };
    assert!(error.contains(super::JUDGE), "{error}");
    let bytes = &report.files[Path::new("outcome.json")];
    let verdict: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(verdict["verdict"]["kind"], "returned");
    assert_eq!(verdict["cleanup"], "pending");
    assert_eq!(verdict["cleanup_error"], error.as_str());
    manual_cleanup(&model, &report, "simulation", super::JUDGE);
    assert_eq!(
        report.outcome.unwrap().result.unwrap().values(),
        [(Name::from_static("agent"), serde_json::json!(AGENT_OUTPUT))]
    );
}

#[test]
fn a_finalized_output_before_launch_confirmation_still_gets_a_receipt() {
    use schema::sandbox::ToSandbox;
    let report = inject(Fault::DelayedLaunch);
    let outcome = report.outcome.unwrap();
    assert!(outcome.agents[0].output.as_ref().unwrap().finalized);
    assert_eq!(outcome.agents[0].work_end, WorkEnd::Finalized);
    assert_eq!(
        outcome.result.unwrap().values(),
        [(Name::from_static("agent"), serde_json::json!(AGENT_OUTPUT))]
    );
    assert_eq!(
        report.sandboxes[&1][Path::new("/workspace/agent")],
        AGENT_OUTPUT.as_bytes()
    );
    assert!(matches!(
        report.replies.as_slice(),
        [OpReply::Call(CallReply::Output(OutputReply {
            returned: Receipt::Accepted,
            remaining_seconds: 0,
        }))]
    ));
    let mut written = Vec::new();
    for (_, observation) in &report.trace {
        if let Observation::Write(0, data) = observation {
            written.extend_from_slice(data);
        }
    }
    let mut bytes = written.as_slice();
    sandbox::read_hello_reply(&mut bytes).unwrap().unwrap();
    let mut commands = Vec::new();
    while let Some((message, _)) = schema::frame::read::<ToSandbox>(&mut bytes).unwrap() {
        commands.push(message);
    }
    let [
        ..,
        ToSandbox::OpReply { .. },
        ToSandbox::Freeze { .. },
        ToSandbox::Collect { path: out, .. },
        ToSandbox::Collect { path: log, .. },
    ] = commands.as_slice()
    else {
        panic!("the receipt must precede freeze and collection");
    };
    assert_eq!(out.as_str(), "/pumpkin/out");
    assert_eq!(log.as_str(), "/pumpkin/log");
}

fn paused_starts(
    slot: u64,
    resume_seconds: u64,
    deadline: u64,
    args: &[&str],
    script: impl Fn() -> SimulationScript<'static>,
) -> [Simulation; 2] {
    use super::task;
    let work = task::Workload {
        profile: task::Profile::FrontierCs,
        agents: 1,
        missing_workspace: false,
        limit: 1024,
        deadline,
        grace: 0,
    };
    let args = lang::Args::parse(args.iter().copied()).unwrap();
    let task = work.prepare(
        super::builder::Competition::draw(7),
        &args,
        task::Offer::local(),
        |_, _, _| {},
    );
    let bodies = runtime::task::Bodies::new(&task.sources, &args).unwrap();
    // First block the entire frame until after expiry. Replay with the socket
    // ready for the last byte at the exact deadline the owner observed.
    let mut until = Duration::from_secs(resume_seconds);
    [false, true].map(|partial| {
        let fault = Fault::PauseStart {
            slot,
            partial,
            until,
        };
        let model = provider();
        let report = runtime::simulate(
            &task.placed,
            &bodies,
            &super::task::single(&model),
            super::schedule(2, Some(fault)),
            vec![super::submit("final", AGENT_OUTPUT)],
            script(),
        )
        .unwrap();
        assert_clean(&model.daemon.inventory());
        let paused = report
            .trace
            .iter()
            .position(|(_, event)| *event == Observation::Injected(fault))
            .unwrap();
        let expired = report
            .events
            .iter()
            .find(|(_, event, _)| matches!(event, Event::Tick | Event::CallTimedOut { .. }))
            .unwrap()
            .0;
        until = expired;
        let written = report.trace[paused..]
            .iter()
            .filter_map(|(at, event)| match event {
                Observation::Write(id, bytes) if *id == slot => Some((*at, bytes.len())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            written.len(),
            usize::from(partial),
            "{written:?} expiry {expired:?}"
        );
        assert!(written.iter().all(|(at, _)| *at < expired));
        report
    })
}

#[test]
fn a_shared_command_cannot_start_after_its_job_times_out() {
    let post = || super::job_script("solver", "post", AGENT_OUTPUT, Duration::from_secs(60));
    for report in paused_starts(1, 11, 300, &["shared=true"], post) {
        assert!(report.outcome.unwrap().result.is_ok());
        assert!(report.events.iter().any(|(_, event, _)| matches!(
            event,
            Event::CallTimedOut {
                job: decision::JobId(0)
            }
        )));
    }
}

#[test]
fn an_agent_cannot_start_after_the_work_deadline() {
    for report in paused_starts(0, 2, 1, &[], || SimulationScript::Direct) {
        let outcome = report.outcome.unwrap();
        assert_eq!(outcome.agents[0].work_end, WorkEnd::Deadline);
        assert!(outcome.result.is_ok());
    }
}

#[test]
fn a_runner_command_cannot_start_after_its_lease_expires() {
    let args = ["leased=true", "timed=true"];
    for report in paused_starts(2, 61, 300, &args, || SimulationScript::Direct) {
        assert!(report.outcome.unwrap().result.is_err());
        assert!(
            report
                .events
                .iter()
                .any(|(_, event, _)| matches!(event, Event::LeaseEnded { .. }))
        );
    }
}

fn job(seed: u64, payload: Vec<u8>, fault: Option<Fault>, wait: Duration) -> Simulation {
    fixture(Setup::Job("return {}"), 1, |placed, bodies| {
        let provider = provider();
        let report = runtime::simulate(
            placed,
            bodies,
            &super::task::single(&provider),
            super::schedule(seed, fault),
            vec![super::submit("submit", payload.clone())],
            super::job_script("agent", "train", payload, wait),
        )
        .unwrap();
        assert_clean(&provider.daemon.inventory());
        assert!(report.live.is_empty());
        report
    })
}

fn completed_job(seed: u64, payload: Vec<u8>, fault: Option<Fault>) -> Simulation {
    let report = job(seed, payload, fault, Duration::from_secs(60));
    assert!(report.replies.iter().any(|reply| matches!(
        reply,
        OpReply::Status(sandbox::op::StatusReply {
            job: 0,
            state: sandbox::op::JobState::Completed { .. },
            ..
        })
    )));
    report
}

#[test]
fn a_lost_command_log_is_reported_without_changing_the_job_result() {
    let body = "target.run([\"cat\"])\n    return {}";
    fixture(Setup::Job(body), 1, |placed, bodies| {
        // At the short deadline the caller stops waiting after the command
        // has exited but before the shared target has collected its logs.
        let cancelled = Duration::from_micros(64);
        for wait in [Duration::from_secs(60), cancelled] {
            for fault in [None, Some(Fault::FailTree(runtime::TreeOperation::Open))] {
                let model = provider();
                let report = runtime::simulate(
                    placed,
                    bodies,
                    &super::task::single(&model),
                    super::schedule(7, fault),
                    super::agent_calls(),
                    super::job_script("agent", "train", "payload", wait),
                )
                .unwrap();
                assert_clean(&model.daemon.inventory());
                if wait == cancelled {
                    assert!(report.events.iter().any(|(_, event, _)| matches!(event,
                    Event::CallFailed { job: decision::JobId(0), reason, .. } if reason == "the call was stopped"
                )));
                } else {
                    assert!(report.events.iter().any(|(_, event, _)| matches!(
                        event,
                        Event::CallReturned {
                            job: decision::JobId(0),
                            ..
                        }
                    )));
                }
                let log = std::str::from_utf8(&report.files[Path::new("log.jsonl")]).unwrap();
                assert_eq!(
                    log.matches("job 0's command 0 log is incomplete").count(),
                    usize::from(fault.is_some())
                );
                assert_eq!(
                    log.contains("the tree storage operation failed"),
                    fault.is_some()
                );
                for stream in ["stdout", "stderr"] {
                    let file = format!("jobs/0/log/0/command.{stream}");
                    assert_eq!(report.files.contains_key(Path::new(&file)), fault.is_none());
                }
            }
        }
    });
}

#[test]
fn a_missing_reply_never_reissues_a_job() {
    use Event::{AgentExited, CallStarted, OpArrived};
    use decision::Request::Call;
    // With 600 ms per reply, only the original deadline cuts the second exchange.
    // With a minute to wait, the daemon closes a stalled connection first.
    for (millis, seconds, admitted, code) in [
        (2000, 1, false, 124),
        (600, 1, true, 124),
        (45_000, 60, false, 1),
    ] {
        let fault = Fault::PauseJobReply(Duration::from_millis(millis));
        let limit = Duration::from_secs(seconds);
        let report = job(5, vec![], Some(fault), limit);
        let trace = &report.trace;
        let started = trace
            .iter()
            .find(|(_, e)| *e == Observation::Injected(fault))
            .unwrap()
            .0;
        let (failed, known, message) = trace
            .iter()
            .find_map(|(at, e)| match e {
                Observation::WaitFailed { job, message } => Some((*at, *job, message)),
                _ => None,
            })
            .unwrap();
        assert_eq!(known, admitted.then_some(0));
        assert!(message.contains(if admitted {
            "sandboxctl status 0"
        } else {
            "may have started"
        }));
        let deadline = started + limit;
        if code == 124 {
            let (turn, _) = trace
                .iter()
                .find(|(at, e)| *at >= deadline && *e == Observation::SandboxTurn(0))
                .unwrap();
            assert_eq!(failed, *turn);
        } else {
            assert!(failed < deadline);
        }
        let mut events = report.events.iter().map(|(_, event, _)| event);
        let requests = events.clone().filter(|e| {
            matches!(
                e,
                OpArrived {
                    request: Call { .. },
                    ..
                }
            )
        });
        assert_eq!(requests.count(), 1);
        assert!(events.any(|e| matches!(
            e,
            CallStarted {
                job: decision::JobId(0)
            }
        )));
        assert!(events.any(
            |e| matches!(e, AgentExited {status: sandbox::ExitStatus::Code(n), ..} if *n == code)
        ));
        let received = report
            .replies
            .iter()
            .filter(|reply| matches!(reply, OpReply::Call(CallReply::Job(_))));
        assert_eq!(received.count(), usize::from(admitted));
    }
}

#[test]
fn job_completion_can_beat_a_partial_admission_reply() {
    use Observation::{InspectorRead, JobEnded, JobRead, JobWait};
    for (seed, order) in [
        (
            3,
            [
                InspectorRead(0),
                JobEnded(0),
                JobRead(0),
                JobWait {
                    job: 0,
                    pending: false,
                },
            ],
        ),
        (
            5,
            [
                JobRead(0),
                JobWait {
                    job: 0,
                    pending: true,
                },
                JobEnded(0),
                InspectorRead(0),
            ],
        ),
    ] {
        let report = completed_job(seed, vec![], None);
        let events = report.trace.iter().map(|(_, event)| event).filter(|event| {
            matches!(
                event,
                JobWait { .. } | JobRead(_) | JobEnded(_) | InspectorRead(_)
            )
        });
        assert!(events.eq(&order));
        assert!(
            report.outcome.unwrap().agents[0]
                .output
                .as_ref()
                .unwrap()
                .finalized
        );
    }
}

#[test]
fn a_stalled_output_after_a_job_drops_only_the_last_output_byte() {
    check_partial_output_after_job(Fault::StallOutput);
}

#[test]
fn a_truncated_output_after_a_job_drops_only_the_last_output_byte() {
    check_partial_output_after_job(Fault::TruncateOutput);
}

fn check_partial_output_after_job(fault: Fault) {
    use schema::frame::{self, MAX_BODY_BYTES};
    let payload = vec![b'x'; MAX_BODY_BYTES + 17];
    let report = completed_job(7, payload.clone(), Some(fault));
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::Injected(fault))
    );
    let agent = &report.outcome.as_ref().unwrap().agents[0];
    assert!(agent.output.is_none());
    let wire = peer_bytes(&report, 0);
    let mut bytes = wire.as_slice();
    sandbox::read_hello(&mut bytes).unwrap().unwrap();
    let op = loop {
        let (message, _) = frame::read::<FromSandbox>(&mut bytes).unwrap().unwrap();
        if let FromSandbox::Op {
            op,
            call: sandbox::op::OpCall::Call { grant, .. },
            size,
        } = message
            && grant == Name::from_static("submit")
        {
            assert_eq!(size, payload.len() as u64);
            break op;
        }
    };
    let mut expected = Vec::new();
    for chunk in payload.chunks(MAX_BODY_BYTES) {
        frame::write(&mut expected, &FromSandbox::OpData { op }, chunk).unwrap();
    }
    expected.pop();
    assert_eq!(bytes.len(), expected.len());
    assert!(bytes.iter().eq(&expected));
}

fn local_io(model: &containerd_provider::Simulated, fault: Fault) -> Simulation {
    fixture(Setup::Complete, 1, |placed, bodies| {
        runtime::simulate(
            placed,
            bodies,
            &super::task::single(model),
            super::schedule(7, Some(fault)),
            super::agent_calls(),
            SimulationScript::Direct,
        )
        .unwrap()
    })
}

#[test]
fn a_failed_inspection_connection_cannot_answer_the_console_in_the_same_slot() {
    use containerd::simulation::{Fault as Failure, Rpc};
    let model = provider();
    model.daemon.arm(Failure::ExitAfterStart, 0);
    let delay = Duration::from_secs(12);
    let fault = Fault::FailInspectionConnect(delay);
    let report = local_io(&model, fault);
    let at = |event| report.trace.iter().find(|(_, e)| *e == event).unwrap().0;
    let began = at(Observation::Injected(fault));
    assert!(at(Observation::Inspect(0)) <= began);
    let console = at(Observation::Console(0));
    assert!(began < console && console < began + delay);
    assert!(at(Observation::Deleted(0)) >= began + delay);
    let inventory = model.daemon.inventory();
    // Only the two deletions inspect the task. The console and both sweeps list containers.
    assert_eq!(inventory.reached[&Rpc::GetTask], 2);
    assert_eq!(inventory.reached[&Rpc::ListContainers], 3);
    assert_clean(&inventory);
}

#[test]
fn a_late_provider_connection_cannot_resume_a_cancelled_launch() {
    use containerd::simulation::Rpc;
    let model = provider();
    let delay = Duration::from_secs(12);
    let fault = Fault::DelayProviderConnect(delay);
    let report = local_io(&model, fault);
    let held = report
        .trace
        .iter()
        .find(|(_, event)| *event == Observation::Injected(fault))
        .unwrap()
        .0;
    let cancelled = report
        .trace
        .iter()
        .find(|(_, event)| matches!(event, Observation::Close(0) | Observation::CancelCreate(0)))
        .unwrap()
        .0;
    assert!(held < cancelled && cancelled < held + delay);
    assert!(model.daemon.clock.now() >= held + delay);
    assert!(
        !report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Checkpoint(0) | Observation::Accept(0)))
    );
    let inventory = model.daemon.inventory();
    assert!(!inventory.lifecycle.contains_key(super::AGENT));
    assert_eq!(inventory.reached[&Rpc::CreateLease], 1);
    assert!(
        inventory
            .live_at_lease
            .keys()
            .map(String::as_str)
            .eq([super::JUDGE])
    );
    assert_clean(&inventory);
}

#[test]
fn another_run_finishes_during_provider_io() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let delay = Duration::from_secs(3);
        for fault in [
            Fault::DelayProviderConnect(delay),
            Fault::DelayProviderRead(delay),
            Fault::DelayProviderUnlink(delay),
        ] {
            let model = provider();
            if fault == Fault::DelayProviderRead(delay) {
                model
                    .daemon
                    .arm(containerd::simulation::Fault::ExitAfterStart, 0);
            }
            let mut held = super::request(placed, bodies, "held", Duration::ZERO);
            held.schedule.fault = Some(fault);
            let start = Duration::from_secs(1);
            let other = super::request(placed, bodies, "other", start);
            let runs =
                runtime::simulate_runs(&super::task::single(&model), vec![held, other]).unwrap();
            let held = runs[0].as_ref().unwrap();
            let other = runs[1].as_ref().unwrap();
            let at = |event| held.trace.iter().find(|(_, e)| *e == event).unwrap().0;
            let began = at(Observation::Injected(fault));
            let finished = start + other.trace.last().unwrap().0;
            assert!(
                began < start && finished < began + delay,
                "{fault:?} {began:?} {finished:?}"
            );
            assert_eq!(
                other
                    .outcome
                    .as_ref()
                    .unwrap()
                    .result
                    .as_ref()
                    .unwrap()
                    .values(),
                [(Name::from_static("agent"), serde_json::json!("other"))]
            );
            assert_eq!(other.deleted, [0, 1]);
            assert_eq!(other.cleanup_error, None);
            assert_eq!(held.cleanup_error, None);
            assert!(at(Observation::Deleted(0)) >= began + delay);
            match fault {
                Fault::DelayProviderRead(_) => {
                    assert!(at(Observation::Console(0)) < began);
                    assert!(model.daemon.inventory().pending_fault().is_none());
                }
                Fault::DelayProviderUnlink(_) => {
                    assert!(at(Observation::Delete(0)) < began);
                    assert!(at(Observation::Deleted(0)) < at(Observation::Accept(1)));
                }
                Fault::DelayProviderConnect(_) => {
                    assert!(at(Observation::Checkpoint(0)) >= began + delay);
                }
                _ => unreachable!("this test only delays provider connections, reads and unlinks"),
            }
            assert_clean(&model.daemon.inventory());
        }
    });
}

#[test]
fn a_failed_provider_unlink_keeps_the_container_for_manual_cleanup() {
    use containerd::simulation::Rpc;
    let model = provider();
    let fault = Fault::FailProviderUnlink;
    let report = local_io(&model, fault);
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::Injected(fault))
    );
    let why = report.outcome.as_ref().unwrap_err().to_string();
    assert!(
        why.contains("log removal failed") && why.contains("simulation.agent-0.log"),
        "{why}"
    );
    let inventory = model.daemon.inventory();
    assert_eq!(inventory.logs.len(), 1);
    assert!(inventory.containers.contains_key(super::AGENT));
    assert!(!inventory.reached.contains_key(&Rpc::DeleteContainer));
    drop(inventory);
    manual_cleanup(&model, &report, "simulation", super::AGENT);
}

#[test]
fn a_lost_provider_unlink_completion_recovers_the_container_from_its_claim() {
    use containerd::simulation::Rpc;
    let model = provider();
    let fault = Fault::LoseProviderUnlinkReply;
    let report = local_io(&model, fault);
    let index = report
        .trace
        .iter()
        .position(|(_, event)| *event == Observation::Injected(fault))
        .unwrap();
    assert!(report.outcome.is_err());
    assert!(
        !report.trace[..index]
            .iter()
            .any(|(_, event)| matches!(event, Observation::Deleted(_)))
    );
    assert!(report.trace[index..].iter().any(|(_, event)| matches!(
        event,
        Observation::Recovered {
            claims: 1,
            published: false
        }
    )));
    assert_eq!(report.deleted, [0]);
    let inventory = model.daemon.inventory();
    assert_eq!(inventory.reached[&Rpc::DeleteContainer], 1);
    assert_clean(&inventory);
}
