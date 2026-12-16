#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::BTreeMap;
use std::io::ErrorKind;

use gateway::Complete;
use gateway::channel::{Channel, Notice};
use schema::frame;
use schema::ir::{AbsolutePath, Argv, Env, Name};
use schema::sandbox::op::{JobState, OpCall, OpReply, Remaining, StatusReply};
use schema::sandbox::{
    ExitStatus, FromSandbox, Hello, HelloReply, Launch, OpPayloadLimit, PROTOCOL_VERSION, Root,
    ToSandbox,
};
use serde_json::json;

#[test]
fn channel_refuses_invalid_hellos_before_closing() {
    let other = json!({ "version": PROTOCOL_VERSION + 1 });
    for raw in [
        frame::encode(&other, &[]).unwrap(),
        frame::encode(&Hello { gpus: None }, b"unexpected").unwrap(),
    ] {
        let mut channel = Channel::new(0);
        let (prefix, rest) = raw.split_at(3);
        assert!(channel.receive(&mut &prefix[..]).unwrap().is_none());
        let Some(Notice::RefusedHello { frame, reason }) = channel.receive(&mut &rest[..]).unwrap()
        else {
            panic!("expected the gateway to refuse the hello");
        };
        let HelloReply::Refused { message } =
            schema::sandbox::read_hello_reply(&mut frame.as_slice())
                .unwrap()
                .unwrap()
        else {
            panic!("the peer must receive the reason");
        };
        assert_eq!(
            reason,
            format!("the gateway refused the session: {message}")
        );
        assert!(channel.freeze().is_err());
    }
}

fn greeted(mut channel: Channel) -> Channel {
    let hello = frame::encode(&Hello { gpus: None }, &[]).unwrap();
    assert!(matches!(
        channel.receive(&mut &hello[..]),
        Ok(Some(Notice::Hello(_)))
    ));
    channel
}

fn launch() -> Launch {
    Launch {
        argv: Argv::try_from(vec!["agent".into()]).unwrap(),
        env: Env::default(),
        cwd: AbsolutePath::root(),
        stdin: None,
        stdout: AbsolutePath::from_static("/stdout"),
        stderr: AbsolutePath::from_static("/stderr"),
    }
}

fn launching(channel: Channel) -> Channel {
    let mut channel = greeted(channel);
    channel.start(launch(), Some(OpPayloadLimit::NONE)).unwrap();
    channel
}

#[test]
fn staged_files_use_the_same_frames_and_must_have_their_declared_bytes() {
    use std::io::Read as _;

    let mut channel = greeted(Channel::new(0));
    channel.put(AbsolutePath::root(), Root::New).unwrap();
    let writer = channel.put_frames().unwrap();
    let mut bytes = vec![42; frame::MAX_BODY_BYTES];
    bytes.extend_from_slice(b"last");
    let mut file = bytes.as_slice().take(bytes.len() as u64);
    for chunk in bytes.chunks(frame::MAX_BODY_BYTES) {
        assert_eq!(
            writer.data_from(&mut file).unwrap(),
            frame::encode(&ToSandbox::Data { stream: 1 }, chunk).unwrap()
        );
    }
    assert_eq!(file.limit(), 0);
    let mut short = b"abc".as_slice().take(4);
    assert_eq!(
        writer.data_from(&mut short).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}

#[test]
fn a_cancelled_tree_cannot_answer_a_later_request() {
    let mut channel = greeted(Channel::new(0));
    channel.collect(AbsolutePath::root()).unwrap();
    let cancel = channel.cancel_tree().unwrap().unwrap();
    assert_eq!(
        frame::read::<ToSandbox>(&mut cancel.as_slice())
            .unwrap()
            .unwrap(),
        (ToSandbox::CancelCollect { stream: 1 }, vec![])
    );
    channel.put(AbsolutePath::root(), Root::New).unwrap();
    let end = channel.cancel_tree().unwrap().unwrap();
    assert_eq!(
        frame::read::<ToSandbox>(&mut end.as_slice())
            .unwrap()
            .unwrap(),
        (ToSandbox::End { stream: 2 }, vec![])
    );
    channel.put(AbsolutePath::root(), Root::Replaced).unwrap();
    channel.end().unwrap();
    assert!(channel.cancel_tree().unwrap().is_none());
    channel.freeze().unwrap();
    assert!(channel.cancel_tree().is_err());
    assert!(receive(&mut channel, &FromSandbox::Data { stream: 1 }, b"late").is_none());
    for late in [
        FromSandbox::End { stream: 1 },
        FromSandbox::Failed {
            stream: 2,
            message: "cut short".into(),
        },
        FromSandbox::Done { stream: 3 },
    ] {
        assert!(receive(&mut channel, &late, &[]).is_none());
    }
    assert!(matches!(
        receive(&mut channel, &FromSandbox::Done { stream: 4 }, &[]),
        Some(Notice::Done)
    ));
}

#[test]
fn a_killed_command_and_its_acknowledgement_can_finish_in_either_order() {
    for exit_first in [true, false] {
        let mut channel = launching(Channel::new(0));
        assert!(channel.kill().is_err());
        assert!(matches!(
            receive(&mut channel, &FromSandbox::Done { stream: 1 }, &[]),
            Some(Notice::Done)
        ));
        let kill = channel.kill().unwrap();
        assert_eq!(
            frame::read::<ToSandbox>(&mut kill.as_slice())
                .unwrap()
                .unwrap(),
            (
                ToSandbox::Kill {
                    stream: 2,
                    command: 1
                },
                vec![]
            )
        );
        for exit in [exit_first, !exit_first] {
            assert!(channel.start(launch(), None).is_err());
            let reply = if exit {
                FromSandbox::Exited {
                    stream: 1,
                    status: ExitStatus::Signal(9),
                }
            } else {
                FromSandbox::Done { stream: 2 }
            };
            assert!(matches!(
                (exit, receive(&mut channel, &reply, &[])),
                (true, Some(Notice::Exited(ExitStatus::Signal(9)))) | (false, Some(Notice::Done))
            ));
        }
        assert!(channel.kill().is_err());
        channel.start(launch(), None).unwrap();
    }
}

#[test]
fn a_call_cannot_open_during_setup_even_if_its_body_will_arrive_later() {
    let call = OpCall::Call {
        grant: Name::from_static("submit"),
        arguments: BTreeMap::new(),
    };
    let request = frame::encode(
        &FromSandbox::Op {
            op: 0,
            call,
            size: 1,
        },
        &[],
    )
    .unwrap();
    let mut channel = greeted(Channel::new(0));
    assert!(channel.receive(&mut request.as_slice()).is_err());
}

#[test]
fn an_oversized_status_reports_why_the_wire_answer_is_a_refusal() {
    let mut channel = launching(Channel::new(0));
    let op = FromSandbox::Op {
        op: 9,
        call: OpCall::Status { job: 4 },
        size: 0,
    };
    let request = frame::encode(&op, &[]).unwrap();
    let Some(Notice::Op(Complete::Op(incoming))) =
        channel.receive(&mut request.as_slice()).unwrap()
    else {
        panic!("expected a status request before the start confirmation");
    };
    let one_over = frame::MAX_BODY_BYTES - r#"{"text":""}"#.len() + 1;
    let reply = OpReply::Status(StatusReply {
        job: 4,
        state: JobState::Completed {
            returned: [("text".into(), json!("x".repeat(one_over)))]
                .into_iter()
                .collect(),
            model_requests_over_budget: None,
        },
        remaining: Remaining {
            calls: None,
            seconds: None,
        },
    });
    let answer = channel.reply(incoming.reply, reply).unwrap();
    let error = answer.too_long.unwrap();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    let (wire, _) = frame::read::<ToSandbox>(&mut answer.frame.as_slice())
        .unwrap()
        .unwrap();
    assert_eq!(
        wire,
        ToSandbox::OpReply {
            op: 9,
            reply: OpReply::refused(format!("the reply was too long to send: {error}"))
        }
    );
    channel.reply_sent();
    assert!(matches!(
        channel.receive(&mut request.as_slice()),
        Ok(Some(Notice::Op(_)))
    ));
}

#[test]
fn an_op_stays_in_flight_until_its_reply_is_written() {
    let op = FromSandbox::Op {
        op: 7,
        call: OpCall::Ops,
        size: 0,
    };
    let request = frame::encode(&op, &[]).unwrap();
    for sent in [false, true] {
        let mut channel = launching(Channel::new(0));
        let Some(Notice::Op(Complete::Op(incoming))) = channel.receive(&mut &request[..]).unwrap()
        else {
            panic!("expected an op");
        };
        let mut other = launching(Channel::new(1));
        let Some(Notice::Op(Complete::Op(wrong))) = other.receive(&mut &request[..]).unwrap()
        else {
            panic!("expected the same op number on the other channel");
        };
        assert!(
            channel
                .reply(wrong.reply, OpReply::refused("wrong session".into()))
                .is_err()
        );
        let reply = OpReply::refused("unavailable".to_owned());
        let answer = channel.reply(incoming.reply, reply).unwrap();
        assert!(answer.too_long.is_none());
        let encoded = answer.frame;
        if sent {
            assert!(matches!(
                frame::read(&mut &encoded[..]),
                Ok(Some((ToSandbox::OpReply { op: 7, .. }, _)))
            ));
            channel.reply_sent();
        }
        let next = channel.receive(&mut &request[..]);
        if sent {
            assert!(matches!(next, Ok(Some(Notice::Op(Complete::Op(_))))));
        } else {
            assert!(next.is_err());
        }
    }
}

fn model_request(request: u32, size: u64) -> FromSandbox {
    FromSandbox::ModelRequest {
        request,
        method: "POST".into(),
        path: "/responses".into(),
        headers: vec![("content-type".into(), "application/json".into())],
        size,
    }
}

fn receive(channel: &mut Channel, message: &FromSandbox, body: &[u8]) -> Option<Notice> {
    let frame = frame::encode(message, body).unwrap();
    channel.receive(&mut frame.as_slice()).unwrap()
}

#[test]
fn model_requests_interleave_with_ops_during_launch() {
    let mut channel = launching(Channel::with_models(0));
    let data = FromSandbox::ModelData { request: 7 };
    assert!(receive(&mut channel, &model_request(7, 2), &[]).is_none());
    assert!(receive(&mut channel, &data, b"{").is_none());
    assert!(receive(&mut channel, &model_request(8, 3), &[]).is_none());
    assert!(receive(&mut channel, &data, &[]).is_none());
    assert!(channel.model_response(7, 200, vec![]).is_err());
    assert!(channel.model_end(7, true).is_err());
    let op = FromSandbox::Op {
        op: 7,
        call: OpCall::Ops,
        size: 0,
    };
    assert!(matches!(
        receive(&mut channel, &op, &[]),
        Some(Notice::Op(_))
    ));
    let Some(Notice::Model { number: 8, request }) =
        receive(&mut channel, &FromSandbox::ModelData { request: 8 }, b"abc")
    else {
        panic!("expected the second request to finish first");
    };
    assert_eq!(request.body, b"abc");
    let headers = vec![("retry-after".into(), "3".into())];
    let wire = |frame: Vec<u8>| {
        frame::read::<ToSandbox>(&mut frame.as_slice())
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        wire(channel.model_response(8, 429, headers.clone()).unwrap()),
        (
            ToSandbox::ModelResponse {
                request: 8,
                status: 429,
                headers
            },
            vec![]
        )
    );
    assert!(matches!(
        receive(&mut channel, &FromSandbox::Done { stream: 1 }, &[]),
        Some(Notice::Done)
    ));
    let Some(Notice::Model { number: 7, request }) = receive(&mut channel, &data, b"}") else {
        panic!("expected the whole request");
    };
    assert_eq!(
        request,
        gateway::ModelRequest {
            method: "POST".into(),
            path: "/responses".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: b"{}".to_vec(),
        }
    );
    channel.model_response(7, 200, vec![]).unwrap();
    assert_eq!(
        wire(channel.model_data(8, b"retry").unwrap()),
        (ToSandbox::ModelData { request: 8 }, b"retry".to_vec())
    );
    for (request, cut) in [(7, true), (8, false)] {
        assert_eq!(
            wire(channel.model_end(request, cut).unwrap()),
            (ToSandbox::ModelEnd { request, cut }, vec![])
        );
        channel.model_end_sent(request).unwrap();
    }
}

#[test]
fn full_model_slots_still_leave_room_for_control() {
    let mut channel = launching(Channel::with_models(0));
    let limit = u32::try_from(schema::sandbox::MAX_MODEL_REQUESTS_IN_FLIGHT).unwrap();
    for number in 0..limit {
        assert!(receive(&mut channel, &model_request(number, 1), &[]).is_none());
    }
    let op = FromSandbox::Op {
        op: 1,
        call: OpCall::Ops,
        size: 0,
    };
    assert!(matches!(
        receive(&mut channel, &op, &[]),
        Some(Notice::Op(_))
    ));
    let extra = frame::encode(&model_request(limit, 0), &[]).unwrap();
    assert!(channel.receive(&mut extra.as_slice()).is_err());
}

#[test]
fn model_numbers_stay_in_flight_until_the_end_is_written() {
    for sent in [false, true] {
        let mut channel = greeted(Channel::with_models(0));
        let request = frame::encode(&model_request(4, 0), &[]).unwrap();
        assert!(matches!(
            channel.receive(&mut request.as_slice()),
            Ok(Some(Notice::Model { number: 4, request })) if request.body.is_empty()
        ));
        assert!(channel.model_data(4, b"early").is_err());
        assert!(channel.model_end(4, false).is_err());
        assert!(channel.model_end_sent(4).is_err());
        for status in [0, 199, 1000] {
            assert!(channel.model_response(4, status, vec![]).is_err());
        }
        channel.model_response(4, 999, vec![]).unwrap();
        assert!(channel.model_response(4, 200, vec![]).is_err());
        assert!(
            channel
                .model_data(4, &vec![0; frame::MAX_BODY_BYTES + 1])
                .is_err()
        );
        channel.model_end(4, false).unwrap();
        assert!(channel.model_data(4, b"late").is_err());
        assert!(channel.model_end(4, true).is_err());
        if sent {
            channel.model_end_sent(4).unwrap();
            assert!(channel.model_end_sent(4).is_err());
        }
        let reused = channel.receive(&mut request.as_slice());
        if sent {
            assert!(matches!(reused, Ok(Some(Notice::Model { number: 4, .. }))));
        } else {
            assert!(reused.is_err());
        }
    }
}

#[test]
fn oversized_response_headers_can_still_be_cut() {
    let mut channel = greeted(Channel::with_models(0));
    assert!(receive(&mut channel, &model_request(1, 0), &[]).is_some());
    let headers = vec![("x-long".into(), "x".repeat(frame::MAX_MESSAGE_BYTES))];
    assert_eq!(
        channel.model_response(1, 200, headers).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert!(channel.model_data(1, b"orphan").is_err());
    let end = channel.model_end(1, true).unwrap();
    assert_eq!(
        frame::read::<ToSandbox>(&mut end.as_slice())
            .unwrap()
            .unwrap(),
        (
            ToSandbox::ModelEnd {
                request: 1,
                cut: true
            },
            vec![]
        )
    );
    channel.model_end_sent(1).unwrap();
}

fn call(op: u32, size: u64) -> FromSandbox {
    FromSandbox::Op {
        op,
        call: OpCall::Call {
            grant: Name::from_static("answer"),
            arguments: BTreeMap::new(),
        },
        size,
    }
}

#[test]
fn a_refusal_drains_the_declared_payload_before_the_next_call() {
    let mut channel = greeted(Channel::new(0));
    let limit = OpPayloadLimit::try_from(3).unwrap();
    channel.start(launch(), Some(limit)).unwrap();
    let data = FromSandbox::OpData { op: 0 };
    assert!(receive(&mut channel, &call(0, 4), &[]).is_none());
    assert!(receive(&mut channel, &data, b"abc").is_none());
    let Some(Notice::Op(Complete::Refused(refusal))) = receive(&mut channel, &data, b"d") else {
        panic!("the extra byte must refuse the complete call");
    };
    assert_eq!(refusal.size(), 4);
    assert_eq!(refusal.payload_limit(), limit);
    channel.refuse(refusal).unwrap();
    channel.reply_sent();
    assert!(receive(&mut channel, &call(1, 3), &[]).is_none());
    let Some(Notice::Op(Complete::Op(op))) =
        receive(&mut channel, &FromSandbox::OpData { op: 1 }, b"xyz")
    else {
        panic!("the next call fits exactly");
    };
    assert_eq!(op.payload, b"xyz");
}

#[test]
fn a_false_size_or_a_size_beyond_the_protocol_breaks_the_channel() {
    use schema::sandbox::MAX_OP_PAYLOAD_BYTES;
    let mut channel = launching(Channel::new(0));
    assert!(receive(&mut channel, &call(0, MAX_OP_PAYLOAD_BYTES), &[]).is_none());
    let mut channel = launching(Channel::new(0));
    let header = frame::encode(&call(0, MAX_OP_PAYLOAD_BYTES + 1), &[]).unwrap();
    let error = channel.receive(&mut header.as_slice()).unwrap_err();
    assert!(error.contains("more than the protocol"), "{error}");
    let mut channel = launching(Channel::new(0));
    assert!(receive(&mut channel, &call(0, 1), &[]).is_none());
    let data = frame::encode(&FromSandbox::OpData { op: 0 }, b"xy").unwrap();
    let error = channel.receive(&mut data.as_slice()).unwrap_err();
    assert!(error.contains("past its size"), "{error}");
}
