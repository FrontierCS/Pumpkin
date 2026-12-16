use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, Request, WorkEnd};
use runtime::{Observation, Simulation};
use schema::ir::{ArgumentValue, Name, TargetLifetime};
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{CallReply, JobState, OpReply};
use schema::workflow::Workflow;
use serde_json::{Value, json};

use super::{Agent, Graph, Output, Platform, Stats, task};
use crate::record;

mod interface;
mod leases;

fn contention(workflow: &Workflow, report: &Simulation) -> u64 {
    let mut jobs = BTreeMap::new();
    let mut returned = BTreeSet::new();
    let mut torn_down = BTreeSet::new();
    let mut leases = BTreeMap::new();
    let mut blocked = 0;
    for (_, event, actions) in &report.events {
        match *event {
            Event::CallReturned { job, .. } => {
                assert!(returned.insert(job));
            }
            Event::CallTornDown { job } => {
                assert!(returned.contains(&job) && torn_down.insert(job));
            }
            Event::LeaseEnded { lease } => {
                leases.remove(&lease);
            }
            Event::OpArrived {
                op,
                caller: Caller::Agent(agent),
                request: Request::Call { ref function, .. },
            } if let Some((id, grant)) = workflow
                .job_functions_of(agent.role())
                .find(|(_, job)| job.name == *function) =>
            {
                let shared = workflow.target(grant.target).lifetime == TargetLifetime::WorkPhase;
                let occupied = jobs.iter().any(|(job, &other)| {
                    let held = leases.values().any(|owner| owner == job);
                    (other == id && (!torn_down.contains(job) || held))
                        || (shared
                            && workflow.job_function(other).target == grant.target
                            && (!returned.contains(job) || held))
                });
                let reply = actions
                    .iter()
                    .find_map(|a| match a {
                        Action::Reply { op: n, reply } if *n == op => Some(reply),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    matches!(reply, OpReply::Refused { busy: true, .. }),
                    occupied,
                    "{agent:?} {function} {reply:?}"
                );
                blocked += u64::from(occupied);
            }
            _ => {}
        }
        for action in actions {
            match *action {
                Action::StartCall { job, function, .. } => {
                    jobs.insert(job, function);
                }
                Action::StartLease {
                    holder: Caller::Job(job),
                    lease,
                    ..
                } => {
                    leases.insert(lease, job);
                }
                _ => {}
            }
        }
    }
    blocked
}

struct Call {
    author: usize,
    target: usize,
    key: usize,
    step: usize,
    remaining: usize,
}

impl Call {
    fn input(&self, step: usize) -> String {
        format!("member{}/ask{}/{step} 🌱\n", self.author, self.key)
    }

    fn first(&self, graph: &Graph) -> String {
        self.input(if graph.targets[self.target].shared {
            0
        } else {
            self.step
        })
    }

    fn returned(&self, graph: &Graph) -> Value {
        json!({
            "author": format!("member{}", self.author),
            "target": format!("site{}", self.target),
            "step": self.step,
            "key": format!("k{}", self.key),
            "echo": self.input(self.step),
            "first": self.first(graph),
            "flip": self.step != 0,
        })
    }

    fn arguments(&self) -> BTreeMap<Name, ArgumentValue> {
        BTreeMap::from([
            (
                Name::from_static("key"),
                ArgumentValue::Str(format!("k{}", self.key)),
            ),
            (
                Name::from_static("step"),
                ArgumentValue::Int(self.step.try_into().unwrap()),
            ),
            (
                Name::from_static("flip"),
                ArgumentValue::Bool(self.step != 0),
            ),
        ])
    }
}

impl Graph {
    pub(super) fn check(&self, task: &task::Task, report: &Simulation, stats: &mut Stats) {
        let workflow = task.placed.workflow();
        let inventory = record::inventory(&report.files, "simulation");
        assert!(record::released(report, &inventory));
        assert!(record::settled(&report.files, "simulation", || inventory));
        self.placement(task);
        let calls = self.calls(workflow, report, stats);
        let blocked = contention(workflow, report);
        self.replies(report, &calls, blocked);
        stats.busy += blocked;
        self.leases(workflow, report, &calls, stats);
        self.outputs(workflow, report, stats);
        self.release(report, &calls);
        stats.runs += 1;
        *stats.agents.entry(self.agents.len()).or_default() += 1;
        *stats.targets.entry(self.targets.len()).or_default() += 1;
        *stats.platforms.entry(self.platform).or_default() += 1;
        for i in 0..self.targets.len() {
            let authors: BTreeSet<_> = calls
                .values()
                .filter(|c| c.target == i)
                .map(|c| c.author)
                .collect();
            assert!(!authors.is_empty());
            *stats.callers.entry(authors.len()).or_default() += 1;
        }
    }

    fn placement(&self, task: &task::Task) {
        let workflow = task.placed.workflow();
        let mut providers = BTreeSet::new();
        for (id, role) in workflow.roles() {
            let remote = role.needs.memory_bytes.get() > 1 << 30 || workflow.companions(id) > 0;
            let selected = task.placed.placement(id);
            assert_eq!(
                selected.provider.as_str(),
                if self.platform == Platform::Mixed && remote {
                    "modal"
                } else {
                    "sim"
                }
            );
            providers.insert(&selected.provider);
        }
        assert_eq!(
            providers.len(),
            1 + usize::from(self.platform == Platform::Mixed)
        );
    }

    fn calls(
        &self,
        workflow: &Workflow,
        report: &Simulation,
        stats: &mut Stats,
    ) -> BTreeMap<JobId, Call> {
        let mut queued = BTreeMap::new();
        for (i, agent) in self.agents.iter().enumerate() {
            let mut requests = VecDeque::new();
            for (key, grant) in agent.grants.iter().enumerate() {
                requests.extend((0..grant.calls).map(|step| Call {
                    author: i,
                    target: grant.target,
                    key,
                    step,
                    remaining: grant.calls - step - 1,
                }));
            }
            queued.insert(format!("member{i}"), requests);
        }
        let mut calls = BTreeMap::new();
        let mut active = BTreeMap::new();
        let mut returned = BTreeSet::new();
        for (_, event, actions) in &report.events {
            if let Event::CallReturned { job, .. } = event {
                assert!(returned.insert(*job));
                active.retain(|_, running| running != job);
            }
            for action in actions {
                let Action::StartCall {
                    job,
                    function,
                    payload,
                    arguments,
                    timeout,
                } = action
                else {
                    continue;
                };
                let grant = workflow.job_function(*function);
                let author = &workflow.sandbox(grant.holder.role()).name;
                let queue = queued.get_mut(author.as_str()).unwrap();
                let call = queue.pop_front().unwrap();
                assert_eq!(grant.name.as_str(), format!("ask{}", call.key), "{author}");
                let role = workflow.sandbox(grant.target.role());
                assert_eq!(
                    role.name.as_str(),
                    format!("site{}", call.target),
                    "{author}"
                );
                assert_eq!(arguments, &call.arguments(), "{author} {}", grant.name);
                assert_eq!(*timeout, Duration::from_secs(45));
                let bytes = call.input(call.step);
                assert_eq!(payload.size, bytes.len() as u64);
                assert_eq!(report.payloads[&payload.digest].as_ref(), bytes.as_bytes());
                let path = format!("jobs/{}/log/0/command.stdout", job.0);
                assert_eq!(report.files[Path::new(&path)], bytes.as_bytes());
                if self.targets[call.target].shared {
                    assert!(active.insert(call.target, *job).is_none());
                    stats.shared += 1;
                    stats.revisited += u64::from(call.step != 0);
                } else {
                    stats.per_call += 1;
                }
                assert!(calls.insert(*job, call).is_none());
            }
        }
        assert!(active.is_empty() && queued.values().all(VecDeque::is_empty));
        assert!(calls.keys().all(|id| returned.contains(id)));
        assert_eq!(returned.len(), calls.len() + 1);
        calls
    }

    fn replies(&self, report: &Simulation, calls: &BTreeMap<JobId, Call>, blocked: u64) {
        let mut admitted = BTreeSet::new();
        let mut answered = BTreeSet::new();
        let mut refused = 0;
        for reply in &report.replies {
            match reply {
                OpReply::Call(CallReply::Job(job)) => {
                    assert!(admitted.insert(JobId(job.job)));
                    let call = &calls[&JobId(job.job)];
                    assert_eq!(job.remaining.calls, Some(call.remaining as u64));
                    assert_eq!(job.remaining.seconds, None);
                }
                OpReply::Status(result) => {
                    assert!(admitted.contains(&JobId(result.job)));
                    assert!(answered.insert(JobId(result.job)));
                    let call = &calls[&JobId(result.job)];
                    let JobState::Completed { returned, .. } = &result.state else {
                        unreachable!("a successful job must return a value: {result:?}");
                    };
                    assert_eq!(json!(returned), call.returned(self));
                }
                OpReply::Refused { busy, .. } => {
                    assert!(*busy, "{reply:?}");
                    refused += 1;
                }
                _ => {}
            }
        }
        assert_eq!(refused, blocked);
        assert_eq!(admitted, answered);
        assert_eq!(admitted.len(), calls.len());
    }

    fn outputs(&self, workflow: &Workflow, report: &Simulation, stats: &mut Stats) {
        let outcome = report.outcome.as_ref().unwrap();
        let rows = outcome.result.as_ref().unwrap().values();
        let mut expected: BTreeMap<_, &Agent> = self
            .agents
            .iter()
            .enumerate()
            .map(|(i, agent)| (format!("member{i}"), agent))
            .collect();
        self.interfaces(workflow, report, &expected);
        assert_eq!(outcome.agents.len(), rows.len());
        for (agent, (name, value)) in outcome.agents.iter().zip(rows) {
            assert_eq!(workflow.sandbox(agent.agent.role()).name, *name);
            let mode = expected.remove(name.as_str()).unwrap().output;
            *stats.outputs.entry(mode).or_default() += 1;
            assert_eq!(
                agent.work_end,
                WorkEnd::AgentExited(ExitStatus::Code(0)),
                "{name}"
            );
            assert!(agent.route_failure.is_none(), "{name}");
            let answer = match mode {
                Output::Absent | Output::Finish => None,
                Output::Empty => Some(String::new()),
                _ => Some(format!("answer={name}\n")),
            };
            assert_eq!(*value, json!(answer), "{name} {mode:?}");
            assert_eq!(agent.output.is_some(), answer.is_some(), "{name} {mode:?}");
            if let Some(bytes) = answer {
                let output = agent.output.as_ref().unwrap();
                assert_eq!(output.finalized, mode != Output::Save, "{name} {mode:?}");
                assert_eq!(
                    report.payloads[&output.payload.digest].as_ref(),
                    bytes.as_bytes()
                );
            }
        }
        assert!(expected.is_empty());
    }

    fn release(&self, report: &Simulation, calls: &BTreeMap<JobId, Call>) {
        let mut live = BTreeSet::new();
        let mut unrecorded = BTreeSet::new();
        let mut work_done = false;
        let mut judge = false;
        for (_, event) in &report.trace {
            match event {
                Observation::Create { id, sandbox, .. } => {
                    if work_done {
                        assert!(!judge);
                        assert_eq!(sandbox.as_str(), format!("job-{}", calls.len()));
                        judge = true;
                    }
                    assert!(live.insert(*id));
                }
                Observation::Deleted(id) => {
                    assert!(live.remove(id));
                    assert!(unrecorded.insert(*id));
                }
                Observation::ReleaseRecorded(id) => assert!(unrecorded.remove(id)),
                Observation::FinishWork => {
                    assert!(!work_done && live.is_empty() && unrecorded.is_empty());
                    work_done = true;
                }
                _ => {}
            }
        }
        assert!(judge && live.is_empty() && unrecorded.is_empty());
        let shared = self.targets.iter().filter(|t| t.shared).count();
        let calls = calls
            .values()
            .filter(|c| !self.targets[c.target].shared)
            .count();
        let leases = report
            .events
            .iter()
            .filter(|(_, event, _)| matches!(event, Event::LeaseReady { .. }))
            .count();
        assert_eq!(
            report.deleted.len(),
            self.agents.len() + shared + calls + leases + 1
        );
    }
}
