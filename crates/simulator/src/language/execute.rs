use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use containerd::simulation::Daemon;
use containerd_provider::Simulated;
use decision::{Action, Event, Failure, JobId};
use lang::{Args, Bounds};
use runtime::{
    Observation, Schedule, Simulation, SimulationCall, SimulationFault, SimulationScript, task,
};
use schema::ir::{Name, OutputMode};
use schema::sandbox::op::{
    CallReply, FailureCode, Grant, JobReply, JobState, OpReply, OpsReply, OutputReply, Receipt,
    Remaining,
};
use serde::Serialize;
use serde_json::json;

use super::{Batch, Example, Files, builder};
use crate::task::single;

const OUTPUT_LIMIT: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Case {
    Success,
    OversizedFile,
    OversizedOutput,
    MaxDepth,
    MissingArgument,
    PayloadResult,
    FinalCaller,
    ResultDepth,
}

impl Case {
    pub(super) fn draw(n: u64) -> Self {
        match n % 16 {
            8 => Self::OversizedFile,
            9 => Self::OversizedOutput,
            3 | 11 => Self::MaxDepth,
            4 | 12 => Self::MissingArgument,
            5 | 13 => Self::PayloadResult,
            6 | 14 => Self::FinalCaller,
            7 | 15 => Self::ResultDepth,
            _ => Self::Success,
        }
    }

    pub(super) fn source(self, module: &str, annotated: bool) -> String {
        let (handle, payload) = if annotated {
            ("t: Target", "p: Payload")
        } else {
            ("t", "p")
        };
        let default = if self == Self::MissingArgument {
            ""
        } else {
            " = EDGE"
        };
        let result = if self == Self::PayloadResult {
            "p"
        } else {
            "echo"
        };
        let verdict = match self {
            Self::FinalCaller => "t.caller()".to_owned(),
            Self::MaxDepth | Self::ResultDepth => {
                let n = if self == Self::MaxDepth { 119 } else { 120 };
                format!("json.decode(\"{}0{}\")", "[".repeat(n), "]".repeat(n))
            }
            _ => r#"t.get("/workspace/result")"#.to_owned(),
        };
        format!(
            r#"load("//options.star", "EDGE", "WORD", "FLIP")
load("{module}", "series")

def compute({handle}, {payload}, edge: int{default}, flip: bool = FLIP, word: str = WORD, *, table: dict[str, list[int]]):
    echo = t.capture(["cat"], stdin = p)
    label, suffix = (word.replace("=", "-"), "left:right".split(":")[-1])
    return {{
        "caller": t.caller(),
        "echo": {result},
        "fields": [edge, flip, "{{0}}:{{end}}".format(label, end = suffix)],
        "match": table["rows"] == series(),
    }}

def judge({handle}, outputs, *, role: str):
    if outputs[role] == None:
        return {{"missing": role}}
    t.put("/workspace/result", outputs[role])
    return {{"answer": {verdict}, "values": series()}}
"#
        )
    }

    pub(super) fn run(
        self,
        seed: u64,
        example: &Example,
        loaded: task::Task<Files, placement::Placed>,
        args: &Args,
        batch: &mut Batch,
    ) {
        let peer = example.args(Some("variant=alternate")).unwrap();
        let built = builder::check(
            crate::competition(seed),
            loaded.workflow,
            loaded.plan,
            |same| {
                lang::evaluate(
                    &example.entry,
                    &mut &loaded.sources,
                    if same { args } else { &peer },
                    Bounds::WORKFLOW,
                )
                .unwrap()
            },
            |_, _| {},
        );
        batch.record(
            "language-build",
            (&built.trace, built.placed.workflow().ir()),
        );
        let provider = Simulated::new(Daemon::new(NonZeroUsize::new(127).unwrap()));
        let bodies = task::Bodies::new(&loaded.sources, args).unwrap();
        let text = format!("{}\n{}={seed}", example.agent, example.text);
        let answer = |bytes| SimulationCall::submit(Name::from_static("answer"), bytes, true);
        let mut calls = Vec::new();
        if self == Self::OversizedOutput {
            calls.push(answer(vec![0; OUTPUT_LIMIT + 1]));
        }
        calls.push(answer(text.as_bytes().to_vec()));
        let report = runtime::simulate(
            &built.placed,
            &bodies,
            &single(&provider),
            Schedule {
                seed,
                fault: (self == Self::OversizedFile).then_some(SimulationFault::OversizedFile),
                reap: None,
            },
            vec![calls],
            SimulationScript::Work {
                agents: BTreeMap::from([(
                    Name::try_from(example.agent.clone()).unwrap(),
                    runtime::AgentWork {
                        jobs: vec![SimulationCall {
                            grant: Name::from_static("sample"),
                            arguments: BTreeMap::new(),
                            payload: text.as_bytes().to_vec(),
                        }],
                        session: None,
                    },
                )]),
                wait: Duration::from_secs(60),
            },
        )
        .unwrap();
        assert!(report.live.is_empty() && report.cleanup_error.is_none());
        self.check_job(example, &text, &report);
        self.check_final(example, &text, &report);
        batch.additional_run(Duration::ZERO, &report);
    }

    fn check_inspection(self, example: &Example, report: &Simulation) {
        let mut inspections = report.replies.iter().filter_map(|reply| match reply {
            OpReply::Ops(ops) => Some(ops),
            _ => None,
        });
        // An error can end the agent before the concurrent inspector reads its reply.
        if let Some(ops) = inspections.next() {
            self.check_grants(example, ops);
            assert!(inspections.next().is_none());
        } else {
            assert!(matches!(
                self,
                Self::MissingArgument | Self::PayloadResult | Self::OversizedFile
            ));
        }
    }

    fn check_grants(self, example: &Example, ops: &OpsReply) {
        assert_eq!(ops.role.as_str(), example.agent);
        assert_eq!(ops.remaining_seconds, 119);
        assert_eq!(ops.resources.cpu_millis.get(), 23_000);
        assert_eq!(ops.resources.memory_bytes.get(), 1 << 20);
        let [Grant::Job(job), Grant::Output(output)] = ops.grants.as_slice() else {
            unreachable!("unexpected grants {:?}", ops.grants);
        };
        assert_eq!(job.name.as_str(), "sample");
        assert_eq!(job.calls.unwrap().get(), 1);
        assert_eq!(job.cumulative_seconds, None);
        assert_eq!(job.call_timeout_seconds.get(), 30);
        assert_eq!(
            job.payload_max_bytes.get(),
            schema::sandbox::MAX_OP_PAYLOAD_BYTES
        );
        assert_eq!(job.arguments, example.arguments(self));
        assert_eq!(output.name.as_str(), "answer");
        assert_eq!(output.mode, OutputMode::Submit);
        assert_eq!(output.payload_max_bytes, OUTPUT_LIMIT as u64);
    }

    fn check_job(self, example: &Example, text: &str, report: &Simulation) {
        self.check_inspection(example, report);
        let mut replies = report
            .replies
            .iter()
            .filter(|r| !matches!(r, OpReply::Ops(_)));
        let starts = report
            .events
            .iter()
            .flat_map(|(_, _, actions)| actions)
            .filter(|action| matches!(action, Action::StartCall { .. }))
            .count();
        if self == Self::OversizedFile {
            assert_eq!(starts, 0);
            assert_eq!(replies.next(), None);
            check_file_refusal(report);
            return;
        }
        if self == Self::MissingArgument {
            assert_eq!(starts, 0);
            assert!(
                matches!(replies.next(), Some(OpReply::Refused {message, busy: false})
                    if message.contains("`--arg edge` is required"))
            );
            assert_eq!(replies.next(), None);
            return;
        }
        assert_eq!(starts, 1);
        assert_eq!(
            report.files[Path::new("jobs/0/log/0/command.stdout")],
            text.as_bytes()
        );
        let remaining = Remaining {
            calls: Some(0),
            seconds: None,
        };
        assert_eq!(
            replies.next(),
            Some(&OpReply::Call(CallReply::Job(JobReply {
                job: 0,
                remaining,
            })))
        );
        let Some(OpReply::Status(status)) = replies.next() else {
            unreachable!("missing terminal status in {:?}", report.replies);
        };
        assert_eq!(status.job, 0);
        assert_eq!(status.remaining, remaining);
        if self == Self::OversizedOutput {
            check_output_refusal(report, replies.next().unwrap());
        }
        if self != Self::PayloadResult {
            assert_eq!(
                replies.next(),
                Some(&OpReply::Call(CallReply::Output(OutputReply {
                    returned: Receipt::Accepted,
                    remaining_seconds: 5,
                })))
            );
        }
        assert_eq!(replies.next(), None);
        self.check_result(example, text, &status.state, report);
    }

    fn check_result(self, example: &Example, text: &str, status: &JobState, report: &Simulation) {
        if self == Self::PayloadResult {
            assert!(
                matches!(status, JobState::Errored{failure,..} if failure.code == FailureCode::CallError)
            );
            let failed = report.events.iter().any(|(_, event, _)| {
                matches!(event, Event::CallFailed {job: JobId(0), reason, ..}
                    if reason.contains("can't encode the payload"))
            });
            assert!(failed, "{:?}", report.events);
            return;
        }
        let JobState::Completed { returned, .. } = status else {
            unreachable!("expected the generated job result, got {status:?}")
        };
        let label = format!("{}:right", example.text.replace('=', "-"));
        assert_eq!(
            json!(returned),
            json!({"caller":example.agent,"echo":text,"fields":[example.edge,example.flip,label],"match":true})
        );
    }

    fn check_final(self, example: &Example, text: &str, report: &Simulation) {
        let outcome = report.outcome.as_ref().unwrap();
        let result = &outcome.result;
        if !matches!(
            self,
            Self::MissingArgument | Self::PayloadResult | Self::OversizedFile
        ) {
            assert!(outcome.agents[0].output.as_ref().unwrap().finalized);
            assert_eq!(
                report.sandboxes[&2][Path::new("/workspace/result")],
                text.as_bytes()
            );
        }
        match self {
            Self::Success | Self::OversizedOutput | Self::MaxDepth => {
                let answer = if self == Self::MaxDepth {
                    (1..120).fold(json!(0), |v, _| serde_json::Value::Array(vec![v]))
                } else {
                    assert_eq!(
                        report.files[Path::new("jobs/1/got/1/result")],
                        text.as_bytes()
                    );
                    json!(text)
                };
                assert_eq!(
                    result.as_ref().unwrap().values(),
                    [
                        (Name::from_static("answer"), answer),
                        (Name::from_static("values"), json!(example.formula.values)),
                    ]
                );
            }
            Self::MissingArgument | Self::PayloadResult | Self::OversizedFile => {
                assert!(outcome.agents[0].output.is_none());
                assert_eq!(
                    result.as_ref().unwrap().values(),
                    [(Name::from_static("missing"), json!(example.agent))]
                );
            }
            Self::FinalCaller | Self::ResultDepth => {
                let wanted = if self == Self::FinalCaller {
                    "the final call has no agent caller"
                } else {
                    "more than 120 deep"
                };
                assert!(
                    matches!(result,Err(Failure::Error(reason)) if reason.contains(wanted)),
                    "{result:?}"
                );
            }
        }
    }
}

fn check_file_refusal(report: &Simulation) {
    let limit = schema::sandbox::MAX_OP_PAYLOAD_BYTES;
    let expected = format!("/workspace/output holds more than {limit} bytes: send at most that");
    assert!(report.trace.iter().any(|(_, event)| matches!(
        event, Observation::WaitFailed {job: None, message} if message == &expected
    )));
    assert!(!report.events.iter().any(|(_, event, _)| matches!(
        event,
        Event::OpArrived {
            request: decision::Request::Call { .. },
            ..
        }
    )));
    assert_eq!(
        report.outcome.as_ref().unwrap().agents[0].work_end,
        decision::WorkEnd::AgentExited(schema::sandbox::ExitStatus::Code(1))
    );
}

fn check_output_refusal(report: &Simulation, reply: &OpReply) {
    let size = (OUTPUT_LIMIT + 1) as u64;
    let expected = format!("{size} bytes, over `answer`'s limit of {OUTPUT_LIMIT}");
    assert!(matches!(reply, OpReply::Refused{message, busy:false} if message.contains(&expected)));
    let payload = report
        .events
        .iter()
        .find_map(|(_, event, _)| match event {
            Event::OpArrived {
                request:
                    decision::Request::Call {
                        function, payload, ..
                    },
                ..
            } if function.as_str() == "answer" => Some(payload),
            _ => None,
        })
        .unwrap();
    assert_eq!(payload.size, size);
    assert!(!report.payloads.contains_key(&payload.digest));
}
