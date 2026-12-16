use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, LeaseId};
use runtime::{Observation, Simulation, SimulationCall, SimulationScript};
use schema::ir::Name;
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{CallReply, FailureCode, JobReply, JobState, OpCall, OpReply, Remaining};
use serde_json::json;

use super::{Batch, Case, NOW, Replies, STEP, Scenario};

fn call(block: bool) -> OpCall {
    with_argument("block", block.to_string())
}

fn with_argument(argument: &'static str, value: impl Into<String>) -> OpCall {
    OpCall::Call {
        grant: Name::from_static("check"),
        arguments: BTreeMap::from([(Name::from_static(argument), value.into())]),
    }
}

fn status(job: u64) -> OpCall {
    OpCall::Status { job }
}

fn left(calls: u64, seconds: u64) -> Remaining {
    Remaining {
        calls: Some(calls),
        seconds: Some(seconds),
    }
}

impl<'a> Replies<'a> {
    fn admitted(&mut self, job: u64, remaining: Remaining) {
        assert_eq!(
            self.next(),
            &OpReply::Call(CallReply::Job(JobReply { job, remaining }))
        );
    }

    fn job(&mut self, job: u64, remaining: Remaining) -> &'a JobState {
        let reply = self.next();
        let OpReply::Status(status) = reply else {
            unreachable!("missing status for {job}: {reply:?}")
        };
        assert_eq!(status.job, job);
        assert_eq!(status.remaining, remaining);
        &status.state
    }

    fn completed(&mut self, job: u64, remaining: Remaining, caller: &str) {
        let state = self.job(job, remaining);
        let JobState::Completed {
            returned,
            model_requests_over_budget: None,
        } = state
        else {
            unreachable!("expected a successful call: {state:?}")
        };
        assert_eq!(json!(returned), json!({"caller":caller,"echo":""}));
    }

    fn busy(&mut self, shared: bool) {
        let why = if shared {
            "shared sandbox is busy"
        } else {
            "runs one call at a time"
        };
        assert!(
            matches!(self.next(), OpReply::Refused { busy: true, message } if message.contains(why))
        );
    }

    fn failed(&mut self, job: u64, remaining: Remaining, code: FailureCode) {
        let state = self.job(job, remaining);
        assert!(
            matches!(state, JobState::Errored { failure, model_requests_over_budget: None } if failure.code == code),
            "{state:?}"
        );
    }
}

fn observed(report: &Simulation, expected: &Event) -> Duration {
    report
        .events
        .iter()
        .find(|(_, event, _)| event == expected)
        .unwrap()
        .0
}

fn completed_after(report: &Simulation, job: JobId) -> Duration {
    let start = observed(report, &Event::CallStarted { job });
    let end = observed(
        report,
        &Event::CallReturned {
            job,
            model_requests_over_budget: None,
        },
    );
    end.checked_sub(start).unwrap()
}

fn failure(report: &Simulation, id: u64, why: &str) {
    let reason = report
        .events
        .iter()
        .find_map(|(_, event, _)| match event {
            Event::CallFailed { job, reason, .. } if job.0 == id => Some(reason),
            _ => None,
        })
        .unwrap();
    assert!(reason.contains(why), "job {id}: {reason}");
}

fn timeout(report: &Simulation, job: JobId, expected: Duration) -> Duration {
    let start = observed(report, &Event::CallStarted { job });
    let end = observed(report, &Event::CallTimedOut { job });
    let elapsed = end.checked_sub(start).unwrap();
    // A virtual poll may observe the deadline late, but the owner must
    // already have stopped this call before another scripted step.
    assert!(
        (expected..expected + STEP).contains(&elapsed),
        "job {job:?} used {elapsed:?}, expected {expected:?}"
    );
    elapsed
}

fn wait_timeout(report: &Simulation, wait: Duration) {
    let started = observed(report, &Event::WorkStarted);
    let mut trace = report.trace.iter();
    let (sent, _) = trace
        .find(|(_, event)| {
            matches!(
                event,
                Observation::JobWait {
                    job: 0,
                    pending: true
                }
            )
        })
        .unwrap();
    let (expired, _) = trace
        .find(|(_, event)| matches!(event, Observation::WaitFailed { job: Some(0), .. }))
        .unwrap();
    // The client starts its timer after work starts and before sending its wait.
    assert!(
        (started + wait..=*sent + wait).contains(expired),
        "wait ended at {expired:?}"
    );
}

fn release_race(report: &Simulation, batch: &mut Batch) -> usize {
    let events = &report.events;
    let start = events
        .iter()
        .position(|(_, _, actions)| {
            actions
                .iter()
                .any(|a| matches!(a, Action::StartCall { job: JobId(1), .. }))
        })
        .unwrap();
    let result = events
        .iter()
        .position(|(_, event, _)| {
            matches!(
                event,
                Event::CallReturned { job: JobId(1), .. } | Event::CallFailed { job: JobId(1), .. }
            )
        })
        .unwrap();
    let target = events
        .iter()
        .position(|(_, e, _)| *e == Event::CallTornDown { job: JobId(1) })
        .unwrap();
    let runner = events
        .iter()
        .position(|(_, e, _)| *e == Event::LeaseEnded { lease: LeaseId(0) })
        .unwrap_or(target);
    let attempts = |range: std::ops::Range<usize>| {
        events[range]
            .iter()
            .filter(|(_, event, _)| {
                matches!(
                    event,
                    Event::OpArrived {
                        caller: Caller::Agent(_),
                        ..
                    }
                )
            })
            .count()
    };
    batch.quotas.retries_during_teardown += attempts(result..target) as u64;
    batch.quotas.retries_with_runner += attempts(target..target.max(runner)) as u64;
    attempts(start + 1..target.max(runner))
}

impl Case {
    pub(super) fn job_time(&self, batch: &mut Batch) {
        let n = self.seconds;
        let owner = vec![
            (NOW, call(false)),
            (STEP, status(0)),
            (NOW, call(true)),
            (STEP, call(false)),
            (NOW, status(1)),
            (Duration::from_secs(n + 1), status(1)),
            (NOW, call(false)),
        ];
        let mut peer = vec![
            (STEP * 3, status(u64::MAX)),
            (NOW, status(0)),
            (NOW, status(1)),
            (NOW, call(false)),
        ];
        if self.shared {
            peer.push((Duration::from_secs(n), call(false)));
        }
        peer.push((STEP, status(2)));
        let report = self.ops(batch, owner, peer);
        let mut replies = Replies(report.replies.iter());
        replies.admitted(0, left(2, n));
        replies.completed(0, left(2, n - 1), "owner");
        let pending = left(1, n - 1);
        replies.admitted(1, pending);
        replies.busy(self.shared);
        assert_eq!(replies.job(1, pending), &JobState::Running);
        replies.hidden("job", &[0, 1]);
        if self.shared {
            replies.busy(true);
        }
        replies.admitted(2, left(2, n));
        replies.completed(2, left(2, n - 1), "peer");
        replies.failed(1, left(1, 0), FailureCode::CallTimeout);
        replies.refused("no call time left");
        assert_eq!(replies.0.next(), None);

        failure(&report, 1, "the call's timeout passed");
        let timeouts = report
            .events
            .iter()
            .flat_map(|(_, _, actions)| actions)
            .filter_map(|action| match action {
                Action::StartCall { timeout, .. } => Some(*timeout),
                _ => None,
            });
        let budget = Duration::from_secs(n);
        let used = completed_after(&report, JobId(0));
        let remaining = budget.checked_sub(used).unwrap();
        assert!(timeouts.eq([budget, remaining, budget]));
        let elapsed = timeout(&report, JobId(1), remaining);
        assert_eq!((used + elapsed).as_secs(), n);
    }

    pub(super) fn job_calls(&self, batch: &mut Batch) {
        // A bounded burst races teardown. A paced retry also runs once
        // both the target and any runner have been released.
        const BURST: usize = 32;
        let n = self.seconds;
        let leased = self.scenario == Scenario::JobWithLease;
        let mut owner = vec![
            (NOW, with_argument("block", "1")),
            (NOW, with_argument("absent", "true")),
            (NOW, call(false)),
            (Duration::from_secs(1), status(0)),
            (NOW, call(leased)),
            (
                if leased { Duration::from_secs(n) } else { NOW },
                call(false),
            ),
        ];
        owner.extend((1..BURST).map(|_| (NOW, call(false))));
        owner.extend([
            (STEP, call(false)),
            (STEP, status(1)),
            (NOW, status(2)),
            (NOW, call(false)),
        ]);
        let report = self.ops(batch, owner, vec![]);
        failure(&report, 0, "ended before it met the gateway");
        let total = 3 * n;
        let mut replies = Replies(report.replies.iter());
        replies.refused("which is no bool");
        replies.refused("takes no such argument");
        replies.admitted(0, left(1, total));
        replies.failed(0, left(2, total), FailureCode::CallError);
        replies.admitted(1, left(1, total));
        let busy = release_race(&report, batch);
        for _ in 0..busy {
            replies.busy(false);
        }
        let used = if leased {
            failure(&report, 1, "the call's timeout passed");
            timeout(&report, JobId(1), Duration::from_secs(n))
        } else {
            completed_after(&report, JobId(1))
        };
        let available = Duration::from_secs(total).checked_sub(used).unwrap();
        replies.admitted(2, left(0, available.as_secs()));
        for _ in busy..BURST {
            replies.refused("no calls left");
        }
        let last = completed_after(&report, JobId(2));
        let remaining = left(0, available.checked_sub(last).unwrap().as_secs());
        if leased {
            replies.failed(1, remaining, FailureCode::CallTimeout);
        } else {
            replies.completed(1, remaining, "owner");
        }
        replies.completed(2, remaining, "owner");
        if leased && used == Duration::from_secs(n) {
            assert_eq!(remaining.seconds, Some(available.as_secs() - 1));
            batch.quotas.exact_timeout_reductions += 1;
        }
        replies.refused("no calls left");
        assert_eq!(replies.0.next(), None);
    }

    pub(super) fn shared_failure(&self, batch: &mut Batch) {
        let n = self.seconds;
        let owner = vec![
            (NOW, call(false)),
            (Duration::from_secs(n + 1), status(0)),
            (NOW, call(false)),
        ];
        let report = self.ops(batch, owner, vec![]);
        let active_failure = report.events.iter().any(|(_, event, actions)| {
            matches!(event, Event::SharedFailed { reason, .. }
                if reason.contains("stopped while sending its command"))
                && matches!(actions.as_slice(), [Action::StopCall { job: JobId(0) }])
        });
        assert!(active_failure);
        failure(&report, 0, "stopped while sending its command");
        let mut replies = Replies(report.replies.iter());
        replies.admitted(0, left(2, 3 * n));
        self.timed_out(&report, &mut replies);
        replies.refused("shared sandbox is unavailable");
        assert_eq!(replies.0.next(), None);
    }

    pub(super) fn hard_end(&self, batch: &mut Batch) {
        let report = self.ops(batch, vec![(NOW, call(true)), (STEP, status(0))], vec![]);
        let mut replies = Replies(report.replies.iter());
        replies.admitted(0, left(2, 3 * self.seconds));
        assert_eq!(replies.0.next(), None);
        let mut ticks = report
            .events
            .iter()
            .filter(|(_, event, _)| *event == Event::Tick);
        let close = &ticks.next().unwrap().2;
        assert_eq!(close, &[Action::CloseLease { lease: LeaseId(0) }]);
        let stop = &ticks.next().unwrap().2;
        assert!(matches!(
            stop.as_slice(),
            [
                Action::StopCall { job: JobId(0) },
                Action::TearDownAgent { .. }
            ]
        ));
        assert_eq!(ticks.next().unwrap().2, [Action::Abandon]);
        assert_eq!(ticks.next(), None);
        let mut actions = report.events.iter().flat_map(|(_, _, actions)| actions);
        assert!(actions.clone().any(|a| matches!(
            a,
            Action::RunCommand {
                lease: LeaseId(0),
                ..
            }
        )));
        assert!(!actions.any(|a| matches!(a, Action::StartFinalCall { .. })));
    }

    // A late observation can cost a fraction of another second.
    fn timed_out(&self, report: &Simulation, replies: &mut Replies<'_>) {
        let used = timeout(report, JobId(0), Duration::from_secs(self.seconds));
        let total = Duration::from_secs(3 * self.seconds);
        replies.failed(
            0,
            left(2, total.checked_sub(used).unwrap().as_secs()),
            FailureCode::CallTimeout,
        );
    }

    fn waited<'a>(&self, report: &'a Simulation) -> Replies<'a> {
        let mut inspections = report
            .events
            .iter()
            .flat_map(|(_, _, actions)| actions)
            .filter_map(|action| match action {
                Action::Reply {
                    reply: OpReply::Ops(ops),
                    ..
                } => Some(ops),
                _ => None,
            });
        let grants = inspections.next().unwrap();
        assert_eq!(inspections.next(), None);
        assert_eq!(grants.role.as_str(), "owner");
        let read = report
            .trace
            .iter()
            .any(|(_, event)| *event == Observation::InspectorRead(0));
        let (job, rest) = match report.replies.as_slice() {
            [OpReply::Ops(ops), job, rest @ ..] | [job, OpReply::Ops(ops), rest @ ..] => {
                assert!(read);
                assert_eq!(ops, grants);
                (job, rest)
            }
            // A byte-limit error can end the agent while the inspector is reading.
            [job, rest @ ..] if self.scenario == Scenario::TransferLimit && !read => (job, rest),
            replies => unreachable!("missing admission or inspector reply: {replies:?}"),
        };
        let admitted = JobReply {
            job: 0,
            remaining: left(2, 3 * self.seconds),
        };
        assert_eq!(job, &OpReply::Call(CallReply::Job(admitted)));
        Replies(rest.iter())
    }

    pub(super) fn transfer(&self, batch: &mut Batch) {
        let n = self.seconds;
        let stop = self.scenario == Scenario::TransferStopped;
        let bytes = self.transfer_bytes + usize::from(self.scenario == Scenario::TransferLimit);
        let work = runtime::AgentWork {
            jobs: vec![SimulationCall {
                grant: Name::from_static("check"),
                arguments: BTreeMap::from([(Name::from_static("copy"), "true".into())]),
                payload: vec![b'a'; bytes],
            }],
            session: None,
        };
        let wait = Duration::from_secs(if stop { n } else { 3 * n });
        let script = SimulationScript::Work {
            agents: BTreeMap::from([(Name::from_static("owner"), work)]),
            wait,
        };
        let report = self.execute(batch, script);
        let at = super::sandbox_slot(&report, if self.shared { "shared-2" } else { "job-0" });
        assert_eq!(
            report.sandboxes[&at][Path::new("/workspace/source")],
            vec![b'a'; bytes]
        );
        let mut replies = self.waited(&report);
        let (closed, event, actions) = report
            .events
            .iter()
            .find(|(_, _, actions)| actions.contains(&Action::CloseLease { lease: LeaseId(0) }))
            .unwrap();
        let why = match self.scenario {
            Scenario::TransferStopped => {
                wait_timeout(&report, wait);
                assert!(matches!(
                    event,
                    Event::AgentExited {
                        status: ExitStatus::Code(124),
                        ..
                    }
                ));
                assert!(actions.contains(&Action::StopCall { job: JobId(0) }));
                "the call was stopped"
            }
            Scenario::TransferExpired => {
                replies.failed(0, left(2, 2 * n - 2), FailureCode::CallError);
                assert_eq!(*event, Event::Tick);
                let ready = observed(&report, &Event::LeaseReady { lease: LeaseId(0) });
                assert_eq!(*closed, ready + Duration::from_secs(n));
                "the lease's end cut the transfer short"
            }
            Scenario::TransferTimedOut => {
                self.timed_out(&report, &mut replies);
                assert_eq!(*event, Event::CallTimedOut { job: JobId(0) });
                "the call's timeout passed"
            }
            Scenario::TransferLimit => {
                replies.failed(0, left(2, 3 * n - 1), FailureCode::CallError);
                &format!(
                    "the tree's files hold more than {} bytes",
                    self.transfer_bytes
                )
            }
            _ => unreachable!("only transfer jobs call the copy body"),
        };
        assert_eq!(replies.0.next(), None);
        let cause = if self.scenario == Scenario::TransferExpired {
            "lease 0 ended (Expired)"
        } else {
            why
        };
        failure(&report, 0, cause);
        self.failed_transfer(&report, why);
    }
}
