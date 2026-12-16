use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, LeaseId};
use runtime::{Observation, Simulation};
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{CommandEnd, Last, LeaseState, OpReply, TransferEnd};
use schema::workflow::{ContainerId, Workflow};

use super::{Call, Graph, Stats};

struct Lease {
    member: usize,
    events: VecDeque<Event>,
}

impl Graph {
    pub(super) fn leases(
        &self,
        workflow: &Workflow,
        report: &Simulation,
        calls: &BTreeMap<JobId, Call>,
        stats: &mut Stats,
    ) {
        let mut agents = BTreeMap::new();
        for (i, agent) in self.agents.iter().enumerate() {
            if let Some(index) = agent.lease {
                agents.insert(format!("member{i}"), index);
            }
        }
        let mut jobs: BTreeMap<_, _> = calls
            .iter()
            .filter_map(|(&job, call)| self.targets[call.target].lease.map(|index| (job, index)))
            .collect();
        let mut leases = BTreeMap::new();
        for (_, _, actions) in &report.events {
            for action in actions {
                let Action::StartLease {
                    lease,
                    holder,
                    grant,
                    life,
                    instance,
                    ..
                } = action
                else {
                    continue;
                };
                let (index, call) = match holder {
                    Caller::Agent(id) => {
                        stats.agent_leases += 1;
                        let name = &workflow.sandbox(id.role()).name;
                        (agents.remove(name.as_str()).unwrap(), None)
                    }
                    Caller::Job(job) => {
                        stats.body_leases += 1;
                        stats.copies += 2;
                        (jobs.remove(job).unwrap(), Some(&calls[job]))
                    }
                };
                let runner = &self.runners[index];
                let session = workflow.session(*grant);
                let name = &workflow.sandbox(session.runner.role()).name;
                assert_eq!(name.as_str(), format!("room{index}"));
                assert_eq!(*instance, 0);
                assert_eq!(*life, Duration::from_secs(30));
                assert_eq!(
                    session.commands.unwrap().get(),
                    if call.is_some() { 3 } else { 1 }
                );
                let count = workflow.runner(session.runner).companions().len();
                assert_eq!(count, runner.companions);
                stats.companions += count as u64;
                let expected = self.lease(*lease, runner, call, report);
                assert!(leases.insert(*lease, expected).is_none());
            }
        }
        assert!(agents.is_empty() && jobs.is_empty());
        check(report, leases);
    }

    fn lease(
        &self,
        lease: LeaseId,
        runner: &super::super::Runner,
        call: Option<&Call>,
        report: &Simulation,
    ) -> Lease {
        let member = runner.select;
        let name = format!("lease-{}", lease.0);
        let slot = report
            .trace
            .iter()
            .find_map(|(_, event)| match event {
                Observation::Create { id, sandbox, .. } if sandbox.as_str() == name => Some(*id),
                _ => None,
            })
            .unwrap();
        let sequence = u64::from(call.is_some());
        for output in ["stdout", "stderr"] {
            let path = format!("/pumpkin/log/{sequence}/command.{output}");
            for index in 0..=runner.companions {
                let files = &report.sandboxes[&(slot + index as u64)];
                assert_eq!(files.contains_key(Path::new(&path)), index == member);
            }
        }
        let mut events = VecDeque::from([Event::LeaseReady { lease }]);
        let command = Event::CommandEnded {
            lease,
            command: sequence,
            end: CommandEnd::Exited(ExitStatus::Code(0)),
            stdout: String::new(),
            stderr: String::new(),
        };
        if let Some(call) = call {
            let bytes = call.first(self);
            let transfer = |n| Event::TransferEnded {
                lease,
                transfer: n,
                end: TransferEnd::Moved {
                    entries: 1,
                    bytes: bytes.len() as u64,
                },
            };
            events.extend([transfer(0), command, transfer(2)]);
            let path = format!("/work/input/member{}-k{}", call.author, call.key);
            for index in 0..=runner.companions {
                let files = &report.sandboxes[&(slot + index as u64)];
                let got = files.get(Path::new(&path)).map(Vec::as_slice);
                assert_eq!(got, (index == member).then_some(bytes.as_bytes()));
            }
        } else {
            let mut closed = report.replies.iter().filter_map(|reply| match reply {
                OpReply::LeaseStatus(status)
                    if status.lease == lease.0 && status.state == LeaseState::Closed =>
                {
                    Some(status)
                }
                _ => None,
            });
            let last = closed.next().unwrap();
            assert!(closed.next().is_none());
            assert_eq!(last.remaining.instances, 1);
            assert_eq!(last.remaining.commands, Some(0));
            assert!(matches!(&last.last, Some(Last::Command(c))
                if c.command == 0 && c.end == Some(CommandEnd::Exited(ExitStatus::Code(0)))));
            events.push_back(command);
        }
        events.push_back(Event::LeaseEnded { lease });
        Lease { member, events }
    }
}

fn check(report: &Simulation, mut expected: BTreeMap<LeaseId, Lease>) {
    for (_, event, actions) in &report.events {
        match event {
            Event::LeaseReady { lease }
            | Event::CommandEnded { lease, .. }
            | Event::TransferEnded { lease, .. }
            | Event::LeaseEnded { lease } => {
                let history = &mut expected.get_mut(lease).unwrap().events;
                assert_eq!(history.pop_front().as_ref(), Some(event));
            }
            _ => {}
        }
        for action in actions {
            if let Action::RunCommand {
                lease, container, ..
            }
            | Action::Transfer {
                lease, container, ..
            } = action
            {
                let index = match container {
                    ContainerId::Main => 0,
                    ContainerId::Companion(id) => id.index() + 1,
                };
                assert_eq!(expected[lease].member, index);
            }
        }
    }
    assert!(expected.values().all(|lease| lease.events.is_empty()));
}
