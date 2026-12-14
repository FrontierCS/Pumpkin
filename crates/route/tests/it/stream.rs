use std::num::NonZeroU32;
use std::time::Duration;

use gateway::ModelRequest;
use route::stream::{Action, Transfer};
use route::{Admission, Answer, Bar, Cut, Key, ReadIdle, Route, Upstream, UpstreamUrl, Usage};
use schema::ir::Api;
use test_support::http::read_request;

use super::kept::{GENERATE_CONTENT_REQUEST, GENERATE_CONTENT_STREAM};
use super::{KEY, Kept, generate_content_headers, listed, models, upload};

const STREAM_HEAD: &str = "content-type: text/event-stream\r\nopenai-model: m-large\r\n\
                           x-request-id: req_1\r\nrequest-id: req_1\r\n\
                           x-codex-primary-used-percent: 5\r\n\
                           openai-organization: org-1\r\nopenai-project: proj_1\r\n\
                           x-ratelimit-remaining-requests: 499\r\nset-cookie: s=1\r\n\
                           transfer-encoding: chunked\r\nconnection: close\r\n\r\n";

const GENERATE_CONTENT_KEY_INVALID: &str = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com","metadata":{"service":"generativelanguage.googleapis.com"}},{"@type":"type.googleapis.com/google.rpc.LocalizedMessage","locale":"en-US","message":"API key not valid. Please pass a valid API key."}]}}"#;
const GENERATE_CONTENT_INVALID: &str = r#"{"error":{"code":400,"message":"* GenerateContentRequest.contents: contents is not specified","status":"INVALID_ARGUMENT"}}"#;

const THOUGHT: &str = r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"I should check the hostname."}]}}],"usageMetadata":{"promptTokenCount":118,"thoughtsTokenCount":25}}

"#;
const INITIAL: Usage = Usage {
    input_tokens: 118,
    output_tokens: 25,
    reasoning_tokens: Some(25),
    cached_tokens: None,
    cache_write_tokens: None,
};
const FINAL: Usage = Usage {
    output_tokens: 61,
    ..INITIAL
};

fn entries(idle: u32) -> [(Route, Upstream); 2] {
    let api = Api::GenerateContent;
    let key = Key::try_from(KEY.as_bytes()).unwrap();
    let url = UpstreamUrl::try_from("https://example.org/v1beta/models".to_owned()).unwrap();
    ["m-small", "m-large=gemini"].map(|allowed| {
        let route = Route::new(api, models(&[allowed]), &listed(api));
        let idle = ReadIdle(NonZeroU32::new(idle).unwrap());
        (route, Upstream::new(api, &url, &key, idle))
    })
}

fn request() -> ModelRequest {
    ModelRequest {
        method: "POST".into(),
        path: "/v1beta/models/m-large:streamGenerateContent?alt=sse".into(),
        headers: generate_content_headers(),
        body: GENERATE_CONTENT_REQUEST.as_bytes().to_vec(),
    }
}

fn sent<'a>(entries: &'a [(Route, Upstream)], by: Duration, kept: &mut Kept) -> Transfer<'a> {
    let admission = |index| {
        assert_eq!(index, 1);
        Admission::Open
    };
    let mut transfer = Transfer::start(entries, request(), admission, by, kept)
        .unwrap_or_else(|refused| panic!("{:?}", refused.answer));
    let wire = upload(&mut transfer, kept);
    let (line, headers, body) = read_request(&mut wire.as_slice());
    assert_eq!(
        line,
        "POST /v1beta/models/gemini:streamGenerateContent?alt=sse HTTP/1.1"
    );
    let keys = headers.iter().filter(|(key, _)| key == "x-goog-api-key");
    assert!(keys.map(|(_, v)| v.as_str()).eq([KEY.trim()]));
    assert_eq!(body, kept.request);
    transfer
}

fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}

fn thought<'a>(entries: &'a [(Route, Upstream)], by: Duration, kept: &mut Kept) -> Transfer<'a> {
    let mut transfer = sent(entries, by, kept);
    let now = Duration::from_secs(4);
    let head = format!("HTTP/1.1 200 OK\r\n{STREAM_HEAD}{}", chunk(THOUGHT));
    transfer.received(now, head.as_bytes());
    let Action::Head(head, prefix) = transfer.step(now, kept) else {
        panic!("expected the response head")
    };
    assert_eq!(head.status, 200);
    assert_eq!(
        head.headers,
        [("content-type".into(), "text/event-stream".into())]
    );
    assert_eq!(prefix, b"");
    assert!(matches!(transfer.step(now, kept), Action::Data(data) if data == THOUGHT.as_bytes()));
    assert_eq!(kept.first_output, Some(THOUGHT.len()));
    assert_eq!(transfer.deadline(), by);
    transfer
}

#[test]
fn a_large_function_call_can_follow_a_quiet_thought() {
    let s = Duration::from_secs;
    let tail = GENERATE_CONTENT_STREAM.split_once("\n\n").unwrap().1;
    let (before, after) = tail.split_once("\"hostname\"").unwrap();
    let command = "x".repeat(schema::frame::MAX_BODY_BYTES);
    let body = format!("{before}\"{command}\"{after}");
    let mut wire = chunk(&body);
    wire.push_str("0\r\n\r\n");

    // One client accepts the thought immediately. The other stalls for 401 seconds.
    for (idle, resumed, arrival) in [(600, 4, 305), (300, 405, 604)] {
        let entries = entries(idle);
        let mut kept = Kept::default();
        let mut transfer = thought(&entries, s(1000), &mut kept);
        assert!(matches!(
            transfer.step(s(resumed), &mut kept),
            Action::Read(_)
        ));
        assert_eq!(transfer.deadline(), s(resumed + u64::from(idle)));
        let now = s(arrival);
        let mut input = wire.as_bytes();
        let mut remaining = body.as_bytes();
        let answer = loop {
            match transfer.step(now, &mut kept) {
                Action::Read(limit) => {
                    assert_ne!(input, b"");
                    let n = input.len().min(limit);
                    transfer.received(now, input.split_off(..n).unwrap());
                }
                Action::Data(bytes) => {
                    remaining = remaining.strip_prefix(bytes).unwrap();
                }
                Action::End(answer) => break answer,
                _ => panic!("expected the remainder of a forwarded response"),
            }
        };
        assert_eq!(input.len(), 0, "{answer:?}");
        assert_eq!(remaining.len(), 0);
        assert_eq!(
            kept.response.strip_prefix(THOUGHT.as_bytes()),
            Some(body.as_bytes())
        );
        let Answer::Forwarded {
            cut: None,
            status,
            stream,
            usage,
            failed,
            ..
        } = answer
        else {
            panic!("{answer:?}")
        };
        assert_eq!(
            (status, stream, usage, failed),
            (200, true, Some(FINAL), None)
        );
    }
}

#[test]
fn a_cut_counts_usage_already_read_but_not_delivered() {
    let entries = entries(600);
    let by = Duration::from_secs(10);
    let now = Duration::from_secs(9);
    let tail = GENERATE_CONTENT_STREAM.split_once("\n\n").unwrap().1;
    let (first, last) = tail.split_at(tail.len() / 2);
    let wire = format!(
        "HTTP/1.1 200 OK\r\n{STREAM_HEAD}{}{}{}",
        chunk(THOUGHT),
        chunk(first),
        chunk(last),
    );
    for reason in [Cut::Cancelled, Cut::Deadline, Cut::Downstream] {
        let mut kept = Kept::default();
        let mut transfer = sent(&entries, by, &mut kept);
        transfer.received(now, wire.as_bytes());
        if reason != Cut::Cancelled {
            assert!(matches!(transfer.step(now, &mut kept), Action::Head(..)));
        }
        let end = if reason == Cut::Deadline {
            let next = transfer.step(now, &mut kept);
            assert!(matches!(next, Action::Data(data) if data == THOUGHT.as_bytes()));
            transfer.step(by, &mut kept)
        } else {
            transfer.stop(reason, &mut kept)
        };
        let Action::End(Answer::Forwarded {
            cut: Some(cause),
            usage,
            ..
        }) = end
        else {
            panic!("a cut must end the response without another read or delivery");
        };
        assert_eq!((cause, usage), (reason, Some(FINAL)));
        assert_eq!(kept.response, format!("{THOUGHT}{tail}").as_bytes());
    }
}

#[test]
fn a_quiet_cut_keeps_only_the_usage_seen_so_far() {
    let s = Duration::from_secs;
    let idle = Cut::IdleRead {
        seconds: NonZeroU32::new(300).unwrap(),
    };
    for (limit, by, expected) in [
        (300, 1000, idle),
        (600, 304, Cut::Deadline),
        (300, 304, Cut::Deadline),
        (600, 1000, Cut::Cancelled),
        (300, 304, Cut::Cancelled),
    ] {
        let entries = entries(limit);
        let mut kept = Kept::default();
        let mut transfer = thought(&entries, s(by), &mut kept);
        for at in [4, 100, 299, 303] {
            assert!(matches!(transfer.step(s(at), &mut kept), Action::Read(_)));
            assert_eq!(transfer.deadline(), s(by.min(4 + u64::from(limit))));
        }
        let end = if expected == Cut::Cancelled {
            transfer.stop(Cut::Cancelled, &mut kept)
        } else {
            transfer.received(s(304), chunk(GENERATE_CONTENT_STREAM).as_bytes());
            transfer.step(s(304), &mut kept)
        };
        let Action::End(answer) = end else {
            panic!("the expired read must end the response");
        };
        assert!(
            matches!(answer, Answer::Forwarded { cut: Some(reason), usage: Some(INITIAL), .. } if reason == expected),
            "{answer:?}"
        );
        assert_eq!(kept.response, THOUGHT.as_bytes());
    }
}

#[test]
fn cancelling_a_key_check_keeps_the_partial_error_private() {
    let entries = entries(600);
    let mut kept = Kept::default();
    let mut transfer = sent(&entries, Duration::from_secs(10), &mut kept);
    let now = Duration::ZERO;
    let wire = format!(
        "HTTP/1.1 400 Bad Request\r\n{STREAM_HEAD}{}{}",
        chunk("provider error: "),
        chunk("private"),
    );
    transfer.received(now, wire.as_bytes());
    assert!(matches!(transfer.step(now, &mut kept), Action::Again));
    assert!(matches!(transfer.step(now, &mut kept), Action::Again));
    let Action::Reject(rejected) = transfer.stop(Cut::Cancelled, &mut kept) else {
        panic!("the client must see a refusal");
    };
    assert_eq!(kept.response, b"provider error: private");
    assert!(
        !String::from_utf8(rejected.body)
            .unwrap()
            .contains("private")
    );
    assert!(matches!(
        rejected.answer,
        Answer::Refused {
            upstream_status: Some(400),
            cut: Some(Cut::Cancelled),
            ..
        }
    ));
}

#[test]
fn a_key_error_beyond_the_prefix_is_forwarded_at_any_read_boundary() {
    let entries = entries(600);
    let now = Duration::ZERO;
    let body = format!(
        "{GENERATE_CONTENT_KEY_INVALID:>width$}",
        width = 16 * 1024 + 1
    );
    let head = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    for split in [10 * 1024, 16 * 1024] {
        let mut kept = Kept::default();
        let mut transfer = sent(&entries, Duration::from_secs(1000), &mut kept);
        transfer.received(now, head.as_bytes());
        let mut input = body.as_bytes();
        let mut delivered = Vec::new();
        loop {
            match transfer.step(now, &mut kept) {
                Action::Read(limit) => {
                    let n = split.min(limit).min(input.len());
                    transfer.received(now, input.split_off(..n).unwrap());
                }
                Action::Again => {}
                Action::Head(head, prefix) => {
                    assert_eq!(head.status, 400);
                    delivered = prefix;
                }
                Action::Data(data) => delivered.extend_from_slice(data),
                Action::End(Answer::Forwarded {
                    cut: None,
                    status: 400,
                    ..
                }) => break,
                _ => panic!("the provider's entire error should reach the client"),
            }
        }
        assert_eq!(delivered, body.as_bytes());
        assert_eq!(kept.response, delivered);
    }
}

#[test]
fn only_a_key_refusal_closes_the_selected_entry() {
    let entries = entries(600);
    let now = Duration::ZERO;
    let by = Duration::from_secs(1000);
    for (body, refused) in [
        (GENERATE_CONTENT_INVALID, false),
        (GENERATE_CONTENT_KEY_INVALID, true),
    ] {
        let mut kept = Kept::default();
        let mut transfer = sent(&entries, by, &mut kept);
        let wire = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        transfer.received(now, wire.as_bytes());
        let mut action = transfer.step(now, &mut kept);
        let mut key_refused = false;
        while matches!(action, Action::Again | Action::KeyRefused) {
            key_refused |= matches!(action, Action::KeyRefused);
            action = transfer.step(now, &mut kept);
        }
        match action {
            Action::Head(head, data) if !refused => {
                assert_eq!(head.status, 400);
                assert_eq!(data, body.as_bytes());
                assert!(matches!(
                    transfer.step(now, &mut kept),
                    Action::End(Answer::Forwarded {
                        cut: None,
                        status: 400,
                        ..
                    })
                ));
            }
            Action::Reject(refusal) if refused => {
                let Answer::Refused {
                    upstream_status,
                    cut,
                    ..
                } = refusal.answer
                else {
                    panic!("{:?}", refusal.answer)
                };
                assert_eq!((upstream_status, cut), (Some(400), None));
                assert_ne!(refusal.body, body.as_bytes());
            }
            _ => panic!("expected only the key refusal to be replaced"),
        }
        assert_eq!(kept.response, body.as_bytes());
        assert_eq!(key_refused, refused);
    }
    let mut kept = Kept::default();
    let refused = |index| {
        assert_eq!(index, 1);
        Admission::KeyRefused
    };
    let Err(refusal) = Transfer::start(&entries, request(), refused, by, &mut kept) else {
        panic!("the refused key was sent again");
    };
    assert_eq!(refusal.entry, Some(1));
    assert!(matches!(
        refusal.answer,
        Answer::Barred {
            bar: Bar::Ended,
            ..
        }
    ));
    sent(&entries, by, &mut Kept::default());
}
