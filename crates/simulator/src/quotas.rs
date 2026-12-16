//! Send another operation after refusal, expiry or timeout and check what
//! the holder can still spend.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use containerd::simulation::Daemon;
use containerd_provider::Simulated;
use decision::{Action, Caller, Event, LeaseId, PayloadRef, Request, WorkEnd};
use lang::{Args, Bounds, Label, Loader};
use runtime::{Observation, Schedule, Simulation, SimulationScript, TreeOperation, task as bodies};
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{OpCall, OpReply, TransferEnd};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use self::Scenario::{
    CloseDuringTransfer, HardEnd, JobCalls, JobTime, JobWithLease, Reopen, SharedFailure, Split,
    TransferExpired, TransferLimit, TransferStopped, TransferTimedOut,
};
use super::{Batch, Fault, builder, record, shrink, task};

mod jobs;
mod leases;

// A tenth-second stagger leaves room for launch, teardown and cross-agent
// requests within one whole second of the reported quota.
const STEP: Duration = Duration::from_millis(100);
const NOW: Duration = Duration::ZERO;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    runs: u64,
    scenarios: BTreeMap<Scenario, u64>,
    refusals: u64,
    busy: u64,
    leases_expired_together: u64,
    retries_during_teardown: u64,
    retries_with_runner: u64,
    exact_timeout_reductions: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    Split,
    Reopen,
    CloseDuringTransfer,
    JobTime,
    JobCalls,
    JobWithLease,
    SharedFailure,
    HardEnd,
    TransferStopped,
    TransferTimedOut,
    TransferExpired,
    TransferLimit,
}

struct Case {
    seed: u64,
    scenario: Scenario,
    seconds: u64,
    transfer_bytes: usize,
    shared: bool,
    instances: u32,
    fault: Option<Fault>,
}

fn draw(seed: u64, draw: [u8; 32]) -> Case {
    let scenarios = [
        Split,
        Reopen,
        CloseDuringTransfer,
        JobTime,
        JobCalls,
        SharedFailure,
        HardEnd,
        TransferStopped,
        TransferTimedOut,
        TransferExpired,
        TransferLimit,
    ];
    let scenario = match scenarios[usize::from(draw[0]) % scenarios.len()] {
        JobCalls if !draw[6].is_multiple_of(2) => JobWithLease,
        scenario => scenario,
    };
    let seconds = 2 + u64::from(draw[1] % 5);
    let first = draw[2].is_multiple_of(2);
    let fault = match scenario {
        Split | JobCalls | JobWithLease | JobTime | TransferLimit => None,
        Reopen => Some(Fault::DelayTree(TreeOperation::LeaseLog, STEP * 5)),
        CloseDuringTransfer => Some(Fault::DelayTreeReply(
            TreeOperation::ReadStaged,
            Duration::from_secs(1),
        )),
        HardEnd => Some(Fault::HardEndAfter(STEP / 2)),
        // The shared target follows the two agent slots.
        SharedFailure => Some(Fault::PauseStart {
            slot: 2,
            partial: first,
            until: Duration::MAX,
        }),
        TransferStopped | TransferTimedOut | TransferExpired => {
            let op = if first {
                TreeOperation::Stage
            } else {
                TreeOperation::ReadStaged
            };
            Some(Fault::DelayTreeReply(op, Duration::from_secs(seconds + 1)))
        }
    };
    Case {
        seed,
        scenario,
        seconds,
        transfer_bytes: 1 + usize::from(draw[5]),
        fault,
        shared: match scenario {
            JobCalls | JobWithLease => false,
            SharedFailure => true,
            _ => draw[3].is_multiple_of(2),
        },
        instances: if scenario == Split {
            2 + u32::from(draw[4] % 2)
        } else {
            1
        },
    }
}

pub(super) fn run(seed: u64, batch: &mut Batch, choices: Option<&[u8]>) {
    let case = draw(seed, shrink::bytes(seed, choices));
    shrink::context((case.scenario, case.shared, case.fault));
    match case.scenario {
        Split => case.split(batch),
        Reopen => case.reopen(batch),
        CloseDuringTransfer => case.close_during_transfer(batch),
        JobTime => case.job_time(batch),
        JobCalls | JobWithLease => case.job_calls(batch),
        SharedFailure => case.shared_failure(batch),
        HardEnd => case.hard_end(batch),
        TransferStopped | TransferTimedOut | TransferExpired | TransferLimit => {
            case.transfer(batch);
        }
    }
    batch.quotas.runs += 1;
    *batch.quotas.scenarios.entry(case.scenario).or_default() += 1;
}

impl Case {
    fn budget(&self) -> u64 {
        u64::from(self.instances) * (self.seconds + 1) - 1
    }

    fn source(&self) -> String {
        let n = self.seconds;
        let lifetime = if self.shared {
            "work_phase"
        } else {
            "per_call"
        };
        let (calls, total, timeout, life) = match self.scenario {
            JobCalls | JobWithLease => (2, 3 * n, n, 3 * n),
            JobTime => (3, n, 2 * n, 3 * n),
            SharedFailure | TransferTimedOut => (3, 3 * n, n, 3 * n),
            TransferExpired => (3, 3 * n, 2 * n, n),
            _ => (3, 3 * n, 2 * n, 3 * n),
        };
        format!(
            r#"load("//quotas.star", "task")
task("{lifetime}", {calls}, {total}, {timeout}, {life}, {}, {}, {})
"#,
            self.instances,
            self.budget(),
            self.transfer_bytes,
        )
    }

    fn ops(
        &self,
        batch: &mut Batch,
        owner: Vec<(Duration, OpCall)>,
        peer: Vec<(Duration, OpCall)>,
    ) -> Simulation {
        let agents = BTreeMap::from([
            (Name::from_static("owner"), owner.clone()),
            (Name::from_static("peer"), peer.clone()),
        ]);
        let report = self.execute(batch, SimulationScript::Ops(agents));
        let mut sent = owner;
        // The hard end cancels the owner's second op before the caller can send it.
        if self.scenario == HardEnd {
            assert_eq!(sent.pop(), Some((STEP, OpCall::Status { job: 0 })));
        }
        agent_requests(&report, 0, sent);
        agent_requests(&report, 1, peer);
        report
    }

    fn execute(&self, batch: &mut Batch, script: SimulationScript<'_>) -> Simulation {
        let args = Args::parse([]).unwrap();
        let entry = Label::parse("//tasks/entry.star").unwrap();
        let task = bodies::load(Files(self.source()), &entry, &args, |_, r, c| {
            builder::recipe(r, c)
        })
        .unwrap()
        .unwrap();
        batch.record("quotas-source", task.sources.texts());
        let (task, selected) = task
            .place(task::Offer::local(), |o| placement::Offer {
                classes: &o.classes,
                policy: o.policy,
            })
            .unwrap();
        bodies::capacity(&task.workflow, &selected, Vec::new(), |o, phases| {
            o.capacity.map_or(Ok(()), |fits| fits(phases))
        })
        .unwrap();
        let replay = lang::evaluate(&entry, &mut &task.sources, &args, Bounds::WORKFLOW).unwrap();
        let built = builder::graph(task.workflow, task.plan, replay, NonZeroUsize::MIN, 2);
        let workflow = built.placed.workflow();
        batch.record("quotas-build", (&built.trace, workflow.ir()));
        let bodies = bodies::Bodies::new(&task.sources, &args).unwrap();
        let model = Simulated::new(Daemon::new(NonZeroUsize::new(127).unwrap()));
        if matches!(self.scenario, JobCalls | JobWithLease) {
            model
                .daemon
                .fault
                .set(Some(containerd::simulation::Fault::ExitAfterStart));
            model.daemon.skip.set(workflow.agents().len() as u64);
        }
        let schedule = Schedule {
            seed: self.seed,
            fault: self.fault,
            reap: None,
        };
        let outputs = vec![Vec::new(); workflow.agents().len()];
        let report = runtime::simulate(
            &built.placed,
            &bodies,
            &task::single(&model),
            schedule,
            outputs,
            script,
        )
        .unwrap();
        assert_eq!(model.daemon.fault.get(), None);
        let inventory = model.daemon.inventory();
        assert!(inventory.tasks.is_empty() && inventory.containers.is_empty());
        assert!(inventory.leases.is_empty() && inventory.snapshots.is_empty());
        self.check(&report, &mut batch.quotas);
        self.runners(&report);
        batch.additional_run(Duration::ZERO, &report);
        report
    }

    fn runners(&self, report: &Simulation) {
        let count = match self.scenario {
            Split => self.instances + 1,
            Reopen => 2,
            JobCalls | SharedFailure => 0,
            _ => 1,
        };
        for lease in 0..count {
            let slot = sandbox_slot(report, &format!("lease-{lease}"));
            let sleeping = match self.scenario {
                Split => lease == 0 || lease == self.instances,
                Reopen | JobTime | JobWithLease | HardEnd => lease == 0,
                _ => false,
            };
            for stream in ["stdout", "stderr"] {
                let path = format!("/pumpkin/log/0/command.{stream}");
                let found = report.sandboxes[&slot].contains_key(Path::new(&path));
                assert_eq!(found, sleeping, "lease {lease} command {stream}");
            }
        }
    }

    fn check(&self, report: &Simulation, stats: &mut Stats) {
        assert!(report.live.is_empty() && report.cleanup_error.is_none());
        assert!(record::settled(&report.files, "simulation", || {
            record::inventory(&report.files, "simulation")
        }));
        let injections = report.trace.iter().filter_map(|(_, event)| match event {
            Observation::Injected(fault) => Some(*fault),
            _ => None,
        });
        assert!(injections.eq(self.fault));
        if self.scenario == HardEnd {
            assert!(
                matches!(&report.outcome, Err(runtime::Stopped::Failed(why)) if why.contains("reached its hard end"))
            );
            return;
        }
        let outcome = report.outcome.as_ref().unwrap();
        assert_eq!(outcome.agents.len(), 2);
        assert_eq!(
            outcome.result.as_ref().unwrap().values(),
            [
                (Name::from_static("owner"), Value::Null),
                (Name::from_static("peer"), Value::Null)
            ]
        );
        let code = match self.scenario {
            TransferStopped => 124,
            TransferTimedOut | TransferExpired | TransferLimit => 2,
            _ => 0,
        };
        for (agent, expected) in outcome.agents.iter().zip([code, 0]) {
            assert_eq!(
                agent.work_end,
                WorkEnd::AgentExited(ExitStatus::Code(expected))
            );
        }
        for (_, _, actions) in &report.events {
            for action in actions {
                if let Action::Reply {
                    reply: OpReply::Refused { busy, .. },
                    ..
                } = action
                {
                    assert_eq!(actions.len(), 1);
                    stats.refusals += 1;
                    stats.busy += u64::from(*busy);
                }
            }
        }
    }

    fn failed_transfer(&self, report: &Simulation, why: &str) {
        let mut ends = report
            .events
            .iter()
            .filter_map(|(at, event, _)| match event {
                Event::TransferEnded {
                    lease,
                    transfer,
                    end,
                } => {
                    assert_eq!((*lease, *transfer), (LeaseId(0), 0));
                    Some((at, end))
                }
                _ => None,
            });
        let Some((end, TransferEnd::Failed(reason))) = ends.next() else {
            unreachable!("one failed transfer")
        };
        assert!(reason.contains(why), "{reason}");
        assert_eq!(ends.next(), None);
        if let Some(Fault::DelayTreeReply(_, delay)) = self.fault {
            let paused = report
                .trace
                .iter()
                .find(|(_, event)| matches!(event, Observation::Injected(_)))
                .unwrap()
                .0;
            assert!(paused < *end && *end < paused + delay);
            assert!(report.trace.last().unwrap().0 >= paused + delay);
        }
        let path = Path::new("/work/input/source");
        assert!(
            report
                .sandboxes
                .values()
                .all(|files| !files.contains_key(path))
        );
        assert!(
            report
                .files
                .keys()
                .all(|path| !path.starts_with("leases/0/transfer"))
        );
    }
}

fn sandbox_slot(report: &Simulation, name: &str) -> u64 {
    report
        .trace
        .iter()
        .find_map(|(_, event)| match event {
            Observation::Create { id, sandbox, .. } if sandbox.as_str() == name => Some(*id),
            _ => None,
        })
        .unwrap()
}

fn agent_requests(report: &Simulation, role: usize, expected: Vec<(Duration, OpCall)>) {
    let mut arrived = report
        .events
        .iter()
        .filter_map(|(_, event, _)| match event {
            Event::OpArrived {
                caller: Caller::Agent(agent),
                request,
                ..
            } if agent.role().index() == role => Some(request),
            _ => None,
        });
    let empty = PayloadRef {
        size: 0,
        digest: Sha256Digest::from(<[u8; 32]>::from(Sha256::digest([]))),
    };
    for (_, call) in expected {
        let request = match call {
            OpCall::Ops => Request::Ops,
            OpCall::Status { job } => Request::Status { job },
            OpCall::Session { grant, op } => Request::Session { grant, op },
            OpCall::Call { grant, arguments } => Request::Call {
                function: grant,
                arguments,
                payload: empty.clone(),
            },
        };
        assert_eq!(arrived.next(), Some(&request), "agent {role}");
    }
    assert_eq!(arrived.next(), None);
}

struct Files(String);

impl Loader for Files {
    fn load(&mut self, file: &Label) -> Result<String, String> {
        if file == &Label::parse("//tasks/entry.star")? {
            return Ok(std::mem::take(&mut self.0));
        }
        if file == &Label::parse("//quotas.star")? {
            return Ok(include_str!("quotas/task.star").to_owned());
        }
        assert_eq!(file, &Label::parse("//calls.star")?);
        Ok(include_str!("topology/calls.star").to_owned())
    }
}

struct Replies<'a>(std::slice::Iter<'a, OpReply>);

impl<'a> Replies<'a> {
    fn next(&mut self) -> &'a OpReply {
        self.0.next().unwrap()
    }

    fn refused(&mut self, cause: &str) -> &'a str {
        let reply = self.next();
        let OpReply::Refused {
            busy: false,
            message,
        } = reply
        else {
            unreachable!("expected refusal for {cause}, got {reply:?}")
        };
        assert!(message.contains(cause), "{message}, expected {cause}");
        message
    }

    fn hidden(&mut self, kind: &str, foreign: &[u64]) {
        let absent = format!("no {kind} {}", u64::MAX);
        let unknown = self.refused(&absent);
        for id in foreign {
            let known = format!("no {kind} {id}");
            let denied = self.refused(&known);
            assert_eq!(denied.replace(&known, &absent), unknown);
        }
    }
}
