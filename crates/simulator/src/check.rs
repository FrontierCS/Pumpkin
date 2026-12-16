use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use decision::{AgentOutput, Event, LeaseId, WorkEnd};
use runtime::{Observation, Simulation, Stopped};
use schema::ir::Name;
use schema::sandbox::op::TransferEnd;
use schema::workflow::Workflow;
use serde_json::json;

use super::{Answer, Batch, Case, Fault, ROLES, crashes, output, record, selected, task};

impl Case {
    pub(super) fn check_faults(
        &self,
        task: &task::Task,
        provider_fault: bool,
        report: &Simulation,
        batch: &mut Batch,
    ) -> Option<Answer> {
        let reached = report.trace.iter().filter_map(|(_, event)| match event {
            Observation::Injected(fault) => Some(*fault),
            _ => None,
        });
        assert!(reached.eq(self.fault));
        if let Some(fault) = self.fault {
            *batch.injected.entry(format!("{fault:?}")).or_default() += 1;
            batch.combined += u64::from(provider_fault);
            if crashes(fault) {
                self.check_recovery(report, fault, batch);
            }
        }
        if let Some(Fault::DelayAdmission(delay)) = self.fault {
            let reached = |expected| report.trace.iter().any(|(_, event)| *event == expected);
            assert!(reached(Observation::Inspect(0)));
            assert_eq!(reached(Observation::Console(0)), delay == Duration::MAX);
            assert_eq!(reached(Observation::Accept(0)), delay != Duration::MAX);
        }
        if self.shared() {
            record::shared(report, self.judge(), &self.answers[0].bytes(), batch);
        }
        let draft = self
            .model
            .and_then(|model| model.check(&task.builds, report, provider_fault, &mut batch.models));
        if let Some(
            fault @ (Fault::InterruptAppend | Fault::InterruptModel | Fault::InterruptTransfer),
        ) = self.fault
        {
            self.interrupted(report, fault);
        } else if self.rejects_companion() {
            let mut leases = report
                .events
                .iter()
                .filter_map(|(_, event, _)| match event {
                    Event::LeaseFailed { .. }
                    | Event::LeaseReady { .. }
                    | Event::LeaseEnded { .. } => Some(event),
                    _ => None,
                });
            assert!(
                matches!(leases.next(), Some(Event::LeaseFailed { lease: LeaseId(0), reason }) if reason.contains("last companion rejected admission"))
            );
            assert!(leases.next().is_none());
        } else if self.runners > 0 {
            self.check_runners(report, draft, batch);
        }
        draft
    }

    fn interrupted(&self, report: &Simulation, fault: Fault) {
        use Observation::{Appended, Close, Deleted, Injected, UpstreamClose};

        assert!(
            matches!(report.outcome, Err(Stopped::Interrupted(_))),
            "{:?}",
            report.outcome
        );
        assert!(report.live.is_empty());
        assert_eq!(report.durable, report.files[Path::new("log.jsonl")].len());
        let mut trace = report.trace.iter().map(|(_, event)| event);
        assert!(trace.any(|event| *event == Injected(fault)));
        match fault {
            Fault::InterruptAppend => {
                assert_eq!(report.replies, []);
                assert!(trace.any(|event| *event == Appended));
            }
            Fault::InterruptModel => assert!(trace.any(|event| *event == UpstreamClose(0))),
            Fault::InterruptTransfer => {
                use schema::frame;
                use schema::sandbox::{HelloReply, ToSandbox};

                assert_eq!(
                    report.sandboxes[&2][Path::new("/work/input/solver")],
                    self.answers[0].bytes()
                );
                assert!(
                    !report.sandboxes[&1]
                        .contains_key(Path::new("/workspace/returned-solver/solver"))
                );
                assert!(
                    report
                        .files
                        .keys()
                        .all(|path| !path.starts_with("leases/0/transfer"))
                );
                let mut wire = Vec::new();
                for (_, event) in &report.trace {
                    if let Observation::Write(2, bytes) = event {
                        wire.extend_from_slice(bytes);
                    }
                }
                let mut input = wire.as_slice();
                assert_eq!(
                    frame::read::<HelloReply>(&mut input).unwrap().unwrap().0,
                    HelloReply::Accepted
                );
                let mut commands =
                    std::iter::from_fn(|| frame::read::<ToSandbox>(&mut input).unwrap());
                assert!(commands.any(|(message, _)| matches!(message, ToSandbox::Freeze { .. })));
                assert!(matches!(
                    commands.next(),
                    Some((ToSandbox::Collect { .. }, _))
                ));
                assert!(trace.any(|event| *event == Close(2)));
                assert!(trace.any(|event| *event == Deleted(2)));
            }
            _ => unreachable!("only forced interrupts stop this case"),
        }
    }

    fn check_runners(&self, report: &Simulation, draft: Option<Answer>, batch: &mut Batch) {
        let judge = self.judge().slot;
        let mut expected = Vec::new();
        let mut runners = self.runner_ids();
        for (number, (role, answer)) in selected(self.workload, &self.answers).enumerate() {
            let lease = LeaseId(number as u64);
            let runner = runners.next().unwrap();
            let bytes = draft.filter(|_| role == ROLES[0]).unwrap_or(answer).bytes();
            let input = format!("/work/input/{role}");
            let returned = format!("/workspace/returned-{role}/{role}");
            let last = if self.relayed() {
                let via = format!("/work/via/{role}");
                let first = &report.sandboxes[&(runner + 1)];
                let second = &report.sandboxes[&(runner + 2)];
                assert_eq!(first.get(Path::new(&via)), Some(&bytes));
                assert!(!first.contains_key(Path::new(&input)));
                assert!(!second.contains_key(Path::new(&via)));
                assert!(report.sandboxes[&runner].is_empty());
                closed_together(report, runner);
                batch.companion_sessions += 2;
                runner + 2
            } else {
                runner
            };
            assert!(
                report.sandboxes[&last].get(Path::new(&input)) == Some(&bytes),
                "{input}: {:?}",
                report.outcome
            );
            assert!(
                report.sandboxes[&judge].get(Path::new(&returned)) == Some(&bytes),
                "{returned}: {:?}",
                report.outcome
            );
            expected.push(Event::LeaseReady { lease });
            if self.timed() {
                expected.push(record::timed_out(report, lease, runner));
                batch.timed_out_commands += 1;
            }
            for transfer in 0..if self.relayed() { 4 } else { 2 } {
                expected.push(Event::TransferEnded {
                    lease,
                    transfer: transfer + u64::from(self.timed()),
                    end: TransferEnd::Moved {
                        entries: 1,
                        bytes: bytes.len() as u64,
                    },
                });
                batch.transferred_bytes += bytes.len() as u64;
            }
            expected.push(Event::LeaseEnded { lease });
            let staging = format!("leases/{number}/transfer");
            assert!(report.files.keys().all(|path| !path.starts_with(&staging)));
            batch.runner_leases += 1;
        }
        let seen = report
            .events
            .iter()
            .filter_map(|(_, event, _)| match event {
                Event::LeaseReady { .. }
                | Event::CommandEnded { .. }
                | Event::TransferEnded { .. }
                | Event::LeaseEnded { .. }
                | Event::LeaseFailed { .. } => Some(event),
                _ => None,
            });
        assert!(seen.eq(&expected), "runner events differ from {expected:?}");
        let deleted = report.deleted.iter().copied().filter(|id| *id > judge);
        assert!(deleted.eq(self.runner_ids()));
        batch.routed_runner_runs += u64::from(self.model.is_some());
    }

    fn submitted(&self, i: usize, failed: Option<usize>, end: &WorkEnd, batch: &mut Batch) -> bool {
        if self.fault == Some(Fault::DelayAdmission(Duration::MAX)) {
            assert!(matches!(end, WorkEnd::AgentFailed(_)), "{end:?}");
        } else if self.fault == Some(Fault::StallOutput) {
            assert_eq!(*end, WorkEnd::Deadline);
            return true;
        } else if self.fault == Some(Fault::TruncateOutput) {
            assert!(matches!(end, WorkEnd::AgentFailed(why) if why.contains("in a frame")));
            return true;
        } else if self.fault == Some(Fault::IncompatibleHello) {
            assert!(matches!(end, WorkEnd::AgentFailed(why) if why.contains("protocol")));
        } else if self.fault == Some(Fault::EarlyOutput) {
            assert!(
                matches!(end, WorkEnd::AgentFailed(why) if why.contains("takes no ops")),
                "{end:?}"
            );
        } else if Some(i) == failed {
            assert!(matches!(*end, WorkEnd::AgentFailed(_)));
        } else if self.workload.missing_workspace && i + 1 == self.workload.agents {
            assert!(
                matches!(end, WorkEnd::AgentFailed(why) if why.contains("workspace/.codex")),
                "{end:?}"
            );
            batch.missing_workspace += 1;
        } else {
            return true;
        }
        false
    }

    pub(super) fn verify(
        &self,
        report: &Simulation,
        workflow: &Workflow,
        failed: Option<usize>,
        draft_only: bool,
        batch: &mut Batch,
    ) -> output::Checked {
        let work = self.workload;
        let outcome = report.outcome.as_ref().unwrap();
        let judge = self.judge();
        assert_eq!(outcome.agents.len(), work.agents);
        let mut checked = output::Checked::default();
        let mut over_limit = false;
        let mut payloads = BTreeSet::new();
        let mut verdict = Vec::new();
        let mut scores = BTreeSet::new();
        let mut selected = 0;
        for (i, (agent, actual)) in workflow.agents().zip(&outcome.agents).enumerate() {
            let name = Name::from_static(ROLES[i]);
            assert_eq!(actual.agent, agent.id);
            let interrupted = i == 0 && draft_only;
            if !interrupted {
                assert_eq!(actual.route_failure, None, "{name}");
            }
            let mut score = None;
            if self.submitted(i, failed, &actual.work_end, batch) {
                over_limit |= self.answers[i].length > work.limit;
                let expected = checked.agent(self, report, i, &actual.work_end, interrupted, batch);
                if expected.locked && work.grace == 0 {
                    batch.finalized += 1;
                }
                if let Some(answer) = expected.selected {
                    selected += 1;
                    let payload = answer.check(report, &name, selected, self);
                    payloads.insert(payload.digest.clone());
                    assert_eq!(
                        actual.output,
                        Some(AgentOutput {
                            payload,
                            finalized: expected.locked
                        })
                    );
                    let points = answer.score();
                    score = Some(points);
                    scores.insert(points);
                    batch.wrong_answers += u64::from(points == 0);
                }
            }
            assert_eq!(actual.output.is_some(), score.is_some(), "{name}");
            verdict.push((name, json!(score)));
        }
        assert!(report.payloads.keys().eq(&checked.stored));
        if self.rejects_companion() {
            assert!(matches!(&outcome.result, Err(decision::Failure::Error(_))));
        } else {
            assert_eq!(outcome.result.as_ref().unwrap().values(), verdict);
        }
        *batch.selected_by_workload.entry(work.profile).or_default() += selected as u64;
        batch.distinct_outputs += u64::from(payloads.len() > 1);
        batch.duplicate_outputs += u64::from(selected > payloads.len());
        batch.mixed_scores += u64::from(scores.len() > 1);
        batch.mixed_limits += u64::from(selected > 0 && over_limit);
        let missing = failed.filter(|_| !self.assigned());
        record::lifecycle(report, judge.slot, self.runner_ids(), missing, self.fault);
        checked
    }
}

fn closed_together(report: &Simulation, main: u64) {
    let members = main..=main + 2;
    let end = report
        .trace
        .iter()
        .position(|(_, event)| *event == Observation::Delete(main))
        .unwrap();
    let mut closed: Vec<_> = report.trace[..end]
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Close(id) if members.contains(id) => Some(*id),
            _ => None,
        })
        .collect();
    closed.sort_unstable();
    assert!(closed.into_iter().eq(members));
}
