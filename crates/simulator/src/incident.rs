//! Scripted HTTP responses and the evidence they leave in the run record.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use gateway::ModelRequest;
use placement::Placed;
use route::{Cut, Headers, Key, ReadIdle, Serving, UpstreamUrl};
use runtime::{ModelRoutes, Observation, Schedule, Simulation, SimulationFault, SimulationScript};
use schema::frame;
use schema::ir::{Api, ModelName, Name};
use schema::sandbox::op::{CallReply, OpReply, Receipt};
use schema::sandbox::{HelloReply, ToSandbox};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

pub(super) const REQUEST: &[u8] =
    br#"{"contents":[{"role":"user","parts":[{"text":"Check the host."}]}]}"#;
pub(super) const THOUGHT: &str = r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"Check the hostname."}]}}],"usageMetadata":{"promptTokenCount":118,"thoughtsTokenCount":25}}

"#;

fn function_call(size: usize) -> String {
    let event = json!({
        "candidates":[{"content":{"role":"model","parts":[{
            "functionCall":{"name":"exec","args":{"command":"x".repeat(size)}}
        }]}}],
        "usageMetadata":{"promptTokenCount":118, "thoughtsTokenCount":25, "candidatesTokenCount":36}
    });
    format!("data: {event}\n\n")
}

fn response(pause: u64, size: usize) -> Vec<(Duration, Vec<u8>)> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n\
         {:x}\r\n{THOUGHT}\r\n",
        THOUGHT.len()
    );
    let call = function_call(size);
    let tail = format!("{:x}\r\n{call}\r\n0\r\n\r\n", call.len());
    vec![
        (Duration::ZERO, head.into_bytes()),
        (Duration::from_secs(pause), tail.into_bytes()),
    ]
}

pub(super) struct Script {
    idle: u32,
    pub(super) method: &'static str,
    pub(super) responses: Vec<Vec<(Duration, Vec<u8>)>>,
    pub(super) body: Vec<u8>,
}

impl Script {
    pub(super) fn streaming(idle: u32, pauses: &[u64], size: usize) -> Self {
        Self {
            method: "POST",
            idle,
            responses: pauses.iter().map(|&pause| response(pause, size)).collect(),
            body: REQUEST.to_vec(),
        }
    }

    pub(super) fn concurrent(size: usize) -> Self {
        Self {
            method: "POST",
            idle: 300,
            responses: vec![response(1, size), response(2, size + 1)],
            body: REQUEST.to_vec(),
        }
    }

    pub(super) fn run(
        self,
        placed: &Placed,
        bodies: &runtime::task::Bodies<'_>,
        providers: &provider::simulation::Providers<'_>,
        schedule: Schedule,
        calls: Vec<Vec<runtime::SimulationCall>>,
    ) -> Simulation {
        let Self {
            method,
            idle,
            responses,
            body,
        } = self;
        let workflow = placed.workflow();
        let Ok(servings) = workflow.by_role(|(role, _)| {
            let entries = workflow.model(role).map(|_| {
                let model = ModelName::try_from("gemini".to_owned()).unwrap();
                Serving {
                    api: Api::GenerateContent,
                    name: Name::from_static("test"),
                    url: UpstreamUrl::try_from("https://example.org/v1beta/models".to_owned())
                        .unwrap(),
                    key: Key::try_from(b"test".as_slice()).unwrap(),
                    models: BTreeMap::from([(
                        model,
                        ModelName::try_from("remote".to_owned()).unwrap(),
                    )]),
                    headers: Headers::default(),
                    read_idle: ReadIdle(NonZeroU32::new(idle).unwrap()),
                }
            });
            Ok::<_, Infallible>(entries.into_iter().collect())
        });
        let canonical = if body.is_empty() {
            String::new()
        } else {
            serde_json::from_slice::<Value>(&body).unwrap().to_string()
        };
        let script = SimulationScript::Model {
            routes: ModelRoutes {
                servings: &servings,
                budgets: runtime::budgets(workflow, &BTreeMap::new()).unwrap(),
            },
            request: ModelRequest {
                method: method.to_owned(),
                path: "/v1beta/models/gemini:streamGenerateContent?alt=sse".to_owned(),
                headers: vec![("content-type".into(), "application/json".into())],
                body,
            },
            upstream_path: "/v1beta/models/remote:streamGenerateContent?alt=sse".to_owned(),
            upstream_body_sha256: Sha256::digest(canonical).into(),
            responses,
        };
        runtime::simulate(placed, bodies, providers, schedule, calls, script).unwrap()
    }
}

#[derive(Clone, Copy)]
pub(super) struct KeyRefusal {
    status: u16,
    body: &'static str,
}

pub(super) const UNAUTHORIZED: KeyRefusal = KeyRefusal {
    status: 401,
    body: "private provider detail",
};
pub(super) const INVALID_KEY: KeyRefusal = KeyRefusal {
    status: 400,
    body: r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com"}]}}"#,
};

impl KeyRefusal {
    pub(super) fn script(self, delay: Duration) -> Script {
        let wire = format!(
            "HTTP/1.1 {} Rejected\r\nContent-Length: {}\r\n\r\n{}",
            self.status,
            self.body.len(),
            self.body,
        );
        Script {
            method: "POST",
            idle: 600,
            responses: vec![vec![(delay, wire.into_bytes())]],
            body: REQUEST.to_vec(),
        }
    }

    pub(super) fn check(self, report: &Simulation, cut: Option<Cut>) {
        connections(report, 1);
        assert_eq!(
            report.files[Path::new("model/0.response")],
            self.body.as_bytes()
        );
        let mut replies = replies(report);
        let (_, reply) = replies.next().unwrap();
        assert!(replies.next().is_none());
        assert_eq!(reply.request, 0);
        assert_eq!(reply.upstream_status, self.status);
        let mut expected = json!({
            "kind":"refused",
            "status":400,
            "message":"the model provider refused the route's key, which ends the model route: make no more model requests"
        });
        if let Some(cut) = cut {
            expected["cut"] = json!(cut);
        }
        assert_eq!(reply.answer, expected);
        let agent = &report.outcome.as_ref().unwrap().agents[0];
        assert!(!agent.output.as_ref().unwrap().finalized);
        assert!(
            agent
                .route_failure
                .as_ref()
                .is_some_and(|why| why.contains("refused its key"))
        );
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Event {
        event: Event,
        observed_ns: Option<String>,
    },
    Note {
        #[serde(rename = "note")]
        _note: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    ModelAnswered(Reply),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Reply {
    request: u64,
    answer: Value,
    upstream_status: u16,
    usage: Option<Usage>,
    first_token_ns: Option<String>,
}

fn replies(report: &Simulation) -> impl Iterator<Item = (Duration, Reply)> + '_ {
    let log = &report.files[Path::new("log.jsonl")];
    serde_json::Deserializer::from_slice(log)
        .into_iter::<Line>()
        .filter_map(|line| match line.unwrap() {
            Line::Event {
                event: Event::ModelAnswered(reply),
                observed_ns,
            } => {
                let at = Duration::from_nanos(observed_ns.unwrap().parse().unwrap());
                Some((at, reply))
            }
            _ => None,
        })
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Usage {
    #[serde(rename = "input_tokens")]
    input: u64,
    #[serde(rename = "output_tokens")]
    output: u64,
    #[serde(rename = "reasoning_tokens")]
    reasoning: u64,
}

#[derive(Default)]
pub(super) struct Accounting {
    pub(super) ended: Vec<Duration>,
    pub(super) quiet: Duration,
    pub(super) input: u64,
    pub(super) output: u64,
}

pub(super) fn answers(report: &Simulation, expected: &[Value]) -> Accounting {
    connections(report, expected.len());
    accounting(report, expected)
}

fn accounting(report: &Simulation, expected: &[Value]) -> Accounting {
    let mut counted = Accounting::default();
    for (ended, reply) in replies(report) {
        let index = counted.ended.len();
        assert_eq!(reply.request, index as u64);
        assert_eq!(reply.upstream_status, 200);
        assert_eq!(reply.answer, expected[index]);
        let usage = reply.usage.unwrap();
        let forwarded = expected[index] == json!({"kind":"forwarded"});
        let tokens = if forwarded { 61 } else { 25 };
        assert_eq!(
            usage,
            Usage {
                input: 118,
                output: tokens,
                reasoning: 25
            }
        );
        let first = Duration::from_nanos(reply.first_token_ns.unwrap().parse().unwrap());
        counted.quiet = counted.quiet.max(ended.checked_sub(first).unwrap());
        counted.input += usage.input;
        counted.output += usage.output;
        counted.ended.push(ended);
    }
    assert_eq!(counted.ended.len(), expected.len());
    counted
}

pub(super) fn concurrent(report: &Simulation, size: usize, pause: Duration) -> Accounting {
    use Connection::{Close, Open};

    let counted = accounting(
        report,
        &[json!({"kind":"forwarded"}), json!({"kind":"forwarded"})],
    );
    let mut trace = report.trace.iter();
    let paused = trace
        .find_map(|(at, event)| {
            let fault = SimulationFault::PauseModel(pause);
            (*event == Observation::Injected(fault)).then_some(*at)
        })
        .unwrap();
    let mut readers = Vec::new();
    let mut inspected = Vec::new();
    for (at, event) in trace {
        match event {
            Observation::ModelRead {
                request,
                complete,
                bytes,
            } => readers.push((
                *request,
                *complete,
                *bytes,
                at.checked_sub(paused).unwrap().as_secs(),
            )),
            Observation::InspectorRead(0) => inspected.push(at.checked_sub(paused).unwrap()),
            _ => {}
        }
    }
    assert!(connection_events(report).eq([Open(0), Open(1), Close(0), Close(1)]));
    let sizes = [0, 1].map(|number| {
        let expected = format!("{THOUGHT}{}", function_call(size + number));
        assert_eq!(
            report.files[Path::new(&format!("model/{number}.response"))],
            expected.as_bytes()
        );
        expected.len() as u64
    });
    assert_eq!(inspected.len(), 1);
    assert!(inspected[0] < Duration::from_secs(1));
    let limit = Duration::from_secs(30);
    let resumed = pause < limit;
    let read = if resumed { sizes[0] } else { 0 };
    assert_eq!(
        readers,
        [
            (1, true, sizes[1], 2),
            (0, resumed, read, pause.min(limit).as_secs())
        ]
    );
    assert!(
        report.outcome.as_ref().unwrap().agents[0]
            .output
            .as_ref()
            .unwrap()
            .finalized
    );
    counted
}

#[derive(PartialEq, Eq)]
enum Connection {
    Open(u64),
    Close(u64),
}

fn connection_events(report: &Simulation) -> impl Iterator<Item = Connection> {
    report.trace.iter().filter_map(|(_, event)| match event {
        Observation::UpstreamOpen {
            id,
            host,
            port,
            secure,
        } => {
            assert_eq!((host.as_str(), *port, *secure), ("example.org", 443, true));
            Some(Connection::Open(*id))
        }
        Observation::UpstreamClose(id) => Some(Connection::Close(*id)),
        _ => None,
    })
}

fn connections(report: &Simulation, attempts: usize) {
    let expected =
        (0..attempts as u64).flat_map(|id| [Connection::Open(id), Connection::Close(id)]);
    assert!(connection_events(report).eq(expected));
}

fn writes(trace: &[(Duration, Observation)]) -> Vec<u8> {
    trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Write(0, bytes) => Some(bytes.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect()
}

fn accepted(mut bytes: &[u8]) -> &[u8] {
    assert_eq!(
        frame::read::<HelloReply>(&mut bytes).unwrap().unwrap().0,
        HelloReply::Accepted
    );
    bytes
}

// The guest pauses writes when it decodes the head. The host may already
// have written the whole first event and be waiting on the upstream again.
pub(super) fn buffered(report: &Simulation) -> bool {
    let pause = SimulationFault::PauseGateway(Duration::from_secs(401));
    let at = report
        .trace
        .iter()
        .position(|(_, event)| *event == Observation::Injected(pause))
        .unwrap();
    let (before, after) = report.trace.split_at(at);
    let paused = after[0].0;
    let resumed = after
        .iter()
        .find_map(|(at, event)| matches!(event, Observation::Write(0, _)).then_some(*at))
        .unwrap();
    assert_eq!(resumed.checked_sub(paused).unwrap().as_secs(), 401);
    let bytes = writes(before);
    let mut messages = accepted(&bytes);
    while let Some((msg, _)) = frame::read::<ToSandbox>(&mut messages).unwrap() {
        if matches!(msg, ToSandbox::ModelResponse { request: 0, .. }) {
            let data =
                frame::encode(&ToSandbox::ModelData { request: 0 }, THOUGHT.as_bytes()).unwrap();
            assert!(data.starts_with(messages));
            return messages == data;
        }
    }
    unreachable!("the guest can only pause after receiving the model head")
}

pub(super) fn delivered(report: &Simulation, cuts: &[bool], size: usize) {
    let bytes = writes(&report.trace);
    let mut messages = accepted(&bytes);
    let mut body = Vec::new();
    let mut index = 0;
    let mut receipts = Vec::new();
    let mut reads = report
        .trace
        .iter()
        .filter_map(|(_, event)| matches!(event, Observation::ModelRead { .. }).then_some(event));
    while let Some((msg, data)) = frame::read::<ToSandbox>(&mut messages).unwrap() {
        match msg {
            ToSandbox::ModelResponse {
                request, status, ..
            } => {
                assert_eq!(request as usize, index);
                assert_eq!(status, 200);
                assert_eq!(receipts, [Receipt::Stored]);
            }
            ToSandbox::ModelData { request } => {
                assert_eq!(request as usize, index);
                body.extend_from_slice(&data);
            }
            ToSandbox::ModelEnd { request, cut } => {
                assert_eq!(request as usize, index);
                assert_eq!(cut, cuts[index]);
                let expected = if cut {
                    THOUGHT.to_owned()
                } else {
                    format!("{THOUGHT}{}", function_call(size))
                };
                assert_eq!(body, expected.as_bytes());
                assert_eq!(
                    report.files[Path::new(&format!("model/{index}.response"))],
                    body
                );
                assert_eq!(
                    reads.next(),
                    Some(&Observation::ModelRead {
                        request,
                        complete: !cut,
                        bytes: body.len() as u64,
                    })
                );
                body.clear();
                index += 1;
            }
            ToSandbox::OpReply {
                reply: OpReply::Call(CallReply::Output(reply)),
                ..
            } => {
                receipts.push(reply.returned);
            }
            _ => {}
        }
    }
    assert_eq!(index, cuts.len());
    assert!(reads.next().is_none());
    if *cuts.last().unwrap() {
        assert_eq!(receipts, [Receipt::Stored]);
    } else {
        assert_eq!(receipts, [Receipt::Stored, Receipt::Accepted]);
    }
}

pub(super) fn connection_timeout(report: &Simulation) {
    connections(report, 0);
    let response = &report.files[Path::new("model/0.response")];
    assert!(
        std::str::from_utf8(response)
            .unwrap()
            .contains("gave no answer in time")
    );
    let log = std::str::from_utf8(&report.files[Path::new("log.jsonl")]).unwrap();
    assert!(log.contains(r#""status":504"#), "{log}");
}
