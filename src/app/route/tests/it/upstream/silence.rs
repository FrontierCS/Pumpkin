use expect_test::expect;

use super::{Answer, At, Until, case, check};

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
