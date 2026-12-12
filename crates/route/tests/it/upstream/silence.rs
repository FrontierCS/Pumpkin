use std::num::NonZeroU32;
use std::time::Duration;

use expect_test::expect;
use route::{Admission, Answer as Told, BodyStep, Cut, ReadIdle, Route};
use schema::ir::Api;
use test_support::HUNG;

use super::{Answer, At, Kept, PARTS, Until, case, check, listed, models, request};

#[test]
fn a_quiet_response_wakes_on_route_shutdown() {
    check(
        &[case("cancel", Answer::Silent(At::Body, Until::Shutdown))],
        &expect![[
            r#"cancel: the stand-in got POST /v1/responses HTTP/1.1 [("accept-encoding", "identity"), ("content-length", "552"), ("host", "<stand-in>"), ("content-type", "application/json"), ("accept", "text/event-stream"), ("originator", "codex_exec"), ("user-agent", "codex_exec/0.167.0"), ("session-id", "s-1"), ("thread-id", "t-1"), ("x-codex-beta-features", "remote_compaction_v2"), ("x-codex-window-id", "w-1"), ("x-codex-turn-metadata", "{\"turn_id\":\"u-1\"}"), ("x-openai-internal-codex-responses-lite", "true"), ("authorization", "Bearer sk-test-0123")] with the body as sent; the sandbox heard 200 [("content-type", "text/event-stream"), ("openai-model", "m-large"), ("x-request-id", "req_1"), ("x-codex-primary-used-percent", "5")] event: response.created\ndata: {"type":"response.created"}\n\n, cut short; told: Some(Cut { reason: Cancelled, model: ModelName("m-large"), stream: true, status: 200, request_id: Some("req_1"), usage: None, failed: None }); kept: request 552 bytes, response 59 bytes; key refused: false"#
        ]],
    );
}

#[test]
fn shutdown_while_reading_a_refusal() {
    check(
        &[case("cancel", Answer::Silent(At::Refusal, Until::Shutdown))],
        &expect![[
            r#"cancel: the stand-in got POST /v1/responses HTTP/1.1 [("accept-encoding", "identity"), ("content-length", "552"), ("host", "<stand-in>"), ("content-type", "application/json"), ("accept", "text/event-stream"), ("originator", "codex_exec"), ("user-agent", "codex_exec/0.167.0"), ("session-id", "s-1"), ("thread-id", "t-1"), ("x-codex-beta-features", "remote_compaction_v2"), ("x-codex-window-id", "w-1"), ("x-codex-turn-metadata", "{\"turn_id\":\"u-1\"}"), ("x-openai-internal-codex-responses-lite", "true"), ("authorization", "Bearer sk-test-0123")] with the body as sent; the sandbox heard 400 [("content-type", "application/json")] {"error":{"code":null,"message":"the model provider refused the request, with a 403 (forbidden…): send only requests that it allows","param":null,"type":"invalid_request_error"}}; told: Some(Refused { cut: Some(Cancelled), model: ModelName("m-large"), stream: true, upstream_status: Some(403), request_id: Some("req_1"), status: 400, message: "the model provider refused the request, with a 403 (forbidden…): send only requests that it allows" }); kept: request 552 bytes, response 9 bytes; key refused: false"#
        ]],
    );
}

#[test]
fn silent_before_headers() {
    check(
        &[case("headers", Answer::Silent(At::Headers, Until::Timeout))],
        &expect![[
            r#"headers: the stand-in got POST /v1/responses HTTP/1.1 [("accept-encoding", "identity"), ("content-length", "552"), ("host", "<stand-in>"), ("content-type", "application/json"), ("accept", "text/event-stream"), ("originator", "codex_exec"), ("user-agent", "codex_exec/0.167.0"), ("session-id", "s-1"), ("thread-id", "t-1"), ("x-codex-beta-features", "remote_compaction_v2"), ("x-codex-window-id", "w-1"), ("x-codex-turn-metadata", "{\"turn_id\":\"u-1\"}"), ("x-openai-internal-codex-responses-lite", "true"), ("authorization", "Bearer sk-test-0123")] with the body as sent; the sandbox heard 504 [("content-type", "application/json")] {"error":{"code":null,"message":"the model provider gave no answer in time: try again","param":null,"type":"server_error"}}; told: Some(Refused { cut: Some(IdleRead { seconds: 1 }), model: ModelName("m-large"), stream: true, upstream_status: None, request_id: None, status: 504, message: "the model provider gave no answer in time: try again" }); kept: request 552 bytes, response 123 bytes; key refused: false"#
        ]],
    );
}

#[test]
fn silent_in_refused_body() {
    check(
        &[case("refusal", Answer::Silent(At::Refusal, Until::Timeout))],
        &expect![[
            r#"refusal: the stand-in got POST /v1/responses HTTP/1.1 [("accept-encoding", "identity"), ("content-length", "552"), ("host", "<stand-in>"), ("content-type", "application/json"), ("accept", "text/event-stream"), ("originator", "codex_exec"), ("user-agent", "codex_exec/0.167.0"), ("session-id", "s-1"), ("thread-id", "t-1"), ("x-codex-beta-features", "remote_compaction_v2"), ("x-codex-window-id", "w-1"), ("x-codex-turn-metadata", "{\"turn_id\":\"u-1\"}"), ("x-openai-internal-codex-responses-lite", "true"), ("authorization", "Bearer sk-test-0123")] with the body as sent; the sandbox heard 400 [("content-type", "application/json")] {"error":{"code":null,"message":"the model provider refused the request, with a 403 (forbidden…): send only requests that it allows","param":null,"type":"invalid_request_error"}}; told: Some(Refused { cut: Some(IdleRead { seconds: 1 }), model: ModelName("m-large"), stream: true, upstream_status: Some(403), request_id: Some("req_1"), status: 400, message: "the model provider refused the request, with a 403 (forbidden…): send only requests that it allows" }); kept: request 552 bytes, response 9 bytes; key refused: false"#
        ]],
    );
}

#[test]
fn silent_after_first_part() {
    check(
        &[case("body", Answer::Silent(At::Body, Until::Timeout))],
        &expect![[
            r#"body: the stand-in got POST /v1/responses HTTP/1.1 [("accept-encoding", "identity"), ("content-length", "552"), ("host", "<stand-in>"), ("content-type", "application/json"), ("accept", "text/event-stream"), ("originator", "codex_exec"), ("user-agent", "codex_exec/0.167.0"), ("session-id", "s-1"), ("thread-id", "t-1"), ("x-codex-beta-features", "remote_compaction_v2"), ("x-codex-window-id", "w-1"), ("x-codex-turn-metadata", "{\"turn_id\":\"u-1\"}"), ("x-openai-internal-codex-responses-lite", "true"), ("authorization", "Bearer sk-test-0123")] with the body as sent; the sandbox heard 200 [("content-type", "text/event-stream"), ("openai-model", "m-large"), ("x-request-id", "req_1"), ("x-codex-primary-used-percent", "5")] event: response.created\ndata: {"type":"response.created"}\n\n, cut short; told: Some(Cut { reason: IdleRead { seconds: 1 }, model: ModelName("m-large"), stream: true, status: 200, request_id: Some("req_1"), usage: None, failed: None }); kept: request 552 bytes, response 59 bytes; key refused: false"#
        ]],
    );
}

#[test]
fn a_cancelled_stream_keeps_usage_already_read() {
    let api = Api::Responses;
    let route = Route::new(api, models(&["m-large"]), &listed(api));
    let (method, path, headers, body) = request(api);
    let request = gateway::ModelRequest {
        method: method.into(),
        path,
        headers,
        body,
    };
    let closed = route.prepare(&request, Admission::Open).unwrap();
    let mut stream = closed.response(200, None, ReadIdle::default(), HUNG);
    let kept = Kept::default();
    let usage = PARTS[1].as_bytes();
    let BodyStep::End(end) = stream.received(
        || Duration::ZERO,
        || !kept.response.borrow().is_empty(),
        Ok(usage),
        &kept,
    ) else {
        panic!("the route delivered data after shutdown");
    };
    assert_eq!(kept.response.into_inner(), usage);
    let answer = stream.finish(end);
    assert!(
        matches!(answer, Told::Cut { reason: Cut::Cancelled, usage: Some(used), .. }
        if used.input_tokens == 12 && used.output_tokens == 5),
        "{answer:?}"
    );
}

#[test]
fn quiet_read_deadlines() {
    let s = Duration::from_secs;
    let api = Api::GenerateContent;
    let route = Route::new(api, models(&["m-large"]), &listed(api));
    let (method, path, headers, body) = request(api);
    let request = gateway::ModelRequest {
        method: method.into(),
        path,
        headers,
        body,
    };
    let closed = route.prepare(&request, Admission::Open).unwrap();
    let default = ReadIdle::default();
    let long = ReadIdle(NonZeroU32::new(600).unwrap());
    let run = |idle, deadline, arrival, cancelled| {
        let mut body = closed.response(200, None, idle, s(deadline));
        let kept = Kept::default();
        let gap = body.waiting(s(4));
        let now = s(arrival);
        let read = gap.check(now).map(|()| b"final".as_slice());
        let mut delivered = Vec::new();
        let end = match body.received(|| now, || cancelled, read, &kept) {
            BodyStep::End(end) => end,
            BodyStep::Deliver(bytes) => {
                delivered.extend_from_slice(bytes);
                let BodyStep::End(end) = body.received(|| now, || cancelled, Ok(&[]), &kept) else {
                    panic!("an empty read should finish the response");
                };
                end
            }
            BodyStep::Wait => panic!("read made no progress"),
        };
        assert_eq!(kept.response.into_inner(), delivered);
        (delivered, body.finish(end))
    };
    for (idle, at) in [(long, 305), (default, 303)] {
        let (bytes, answer) = run(idle, 1000, at, false);
        assert_eq!(bytes, b"final");
        assert!(
            matches!(answer, Told::Forwarded { status: 200, .. }),
            "{answer:?}"
        );
    }
    for (idle, deadline, arrival, cancelled, expected) in [
        (
            default,
            1000,
            304,
            false,
            Cut::IdleRead { seconds: default.0 },
        ),
        (default, 304, 304, false, Cut::Deadline),
        (long, 300, 305, false, Cut::Deadline),
        (default, 304, 304, true, Cut::Cancelled),
    ] {
        let (bytes, answer) = run(idle, deadline, arrival, cancelled);
        assert_eq!(bytes, b"");
        assert!(
            matches!(answer, Told::Cut { reason, .. } if reason == expected),
            "{answer:?}"
        );
    }
}
