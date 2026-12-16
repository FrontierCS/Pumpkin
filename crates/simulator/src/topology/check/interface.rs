use std::collections::BTreeMap;
use std::num::NonZeroU64;

use runtime::{Observation, Simulation};
use schema::ir::{Argument, Name, OutputMode};
use schema::sandbox::op::{CallReply, Grant, LeaseRemaining, OpReply, OpsReply, Receipt};
use schema::workflow::{Sandbox, Workflow};

use super::super::{Agent, Graph, Output};

struct Caller<'a> {
    role: &'a Sandbox,
    agent: &'a Agent,
    inspections: usize,
    sent: usize,
    read: usize,
}

fn callers<'a>(
    workflow: &'a Workflow,
    report: &Simulation,
    agents: &BTreeMap<String, &'a Agent>,
) -> BTreeMap<u64, Caller<'a>> {
    let created: BTreeMap<_, _> = report
        .trace
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Create { id, sandbox, .. } => Some((sandbox.as_str(), *id)),
            _ => None,
        })
        .collect();
    let mut slots = BTreeMap::new();
    for entry in workflow.agents() {
        let role = workflow.sandbox(entry.id.role());
        let slot = created[format!("agent-{}", entry.id.role().index()).as_str()];
        let caller = Caller {
            role,
            agent: agents[role.name.as_str()],
            inspections: 0,
            sent: 0,
            read: 0,
        };
        assert!(slots.insert(slot, caller).is_none());
    }
    slots
}

impl Graph {
    pub(super) fn interfaces(
        &self,
        workflow: &Workflow,
        report: &Simulation,
        agents: &BTreeMap<String, &Agent>,
    ) {
        let mut slots = callers(workflow, report, agents);
        let mut replies = report
            .replies
            .iter()
            .filter(|r| matches!(r, OpReply::Ops(_) | OpReply::Call(CallReply::Output(_))));
        for (_, event) in &report.trace {
            match *event {
                Observation::InspectorRead(slot) => {
                    let caller = slots.get_mut(&slot).unwrap();
                    let Some(OpReply::Ops(ops)) = replies.next() else {
                        unreachable!("the inspector read the next ops reply on slot {slot}")
                    };
                    assert_eq!(ops.role, caller.role.name);
                    assert_eq!(ops.resources, caller.role.needs.resources().into());
                    assert!(
                        (1..=workflow.work_deadline().as_secs()).contains(&ops.remaining_seconds)
                    );
                    self.grants_for(caller.agent, ops);
                    caller.inspections += 1;
                }
                Observation::OutputSent { slot, index } => {
                    let caller = slots.get_mut(&slot).unwrap();
                    assert_eq!(index, caller.sent, "{}", caller.role.name);
                    assert_eq!(caller.read, caller.sent, "{}", caller.role.name);
                    caller.sent += 1;
                }
                Observation::OutputRead {
                    slot,
                    index,
                    receipt,
                } => {
                    let caller = slots.get_mut(&slot).unwrap();
                    assert_eq!(index, caller.read, "{}", caller.role.name);
                    assert_eq!(caller.sent, caller.read + 1, "{}", caller.role.name);
                    let expected = caller.agent.output.receipts()[index];
                    assert_eq!(receipt, Some(expected), "{} {index}", caller.role.name);
                    let Some(OpReply::Call(CallReply::Output(reply))) = replies.next() else {
                        unreachable!("slot {slot} read the reply to output {index}")
                    };
                    assert_eq!(reply.returned, expected, "{} {index}", caller.role.name);
                    caller.read += 1;
                }
                _ => {}
            }
        }
        assert!(replies.next().is_none());
        for caller in slots.values() {
            let name = &caller.role.name;
            assert_eq!(
                caller.inspections,
                caller.agent.grants.iter().map(|g| g.calls).sum::<usize>(),
                "{name}"
            );
            assert_eq!(caller.sent, caller.read, "{name}");
            assert_eq!(caller.read, caller.agent.output.receipts().len(), "{name}");
        }
    }

    fn grants_for(&self, agent: &Agent, ops: &OpsReply) {
        let mut grants = ops.grants.iter();
        for (i, expected) in agent.grants.iter().enumerate() {
            let Some(Grant::Job(job)) = grants.next() else {
                unreachable!("job {i} must be advertised to {}", ops.role)
            };
            assert_eq!(job.name.as_str(), format!("ask{i}"));
            assert_eq!(job.calls, NonZeroU64::new(expected.calls as u64));
            assert_eq!(job.cumulative_seconds, None);
            assert_eq!(job.call_timeout_seconds.get(), 45);
            assert_eq!(job.payload_max_bytes.get(), 8192);
            assert_eq!(
                job.arguments,
                BTreeMap::from([
                    (Name::from_static("step"), Argument::Int { default: None }),
                    (Name::from_static("key"), Argument::Str { default: None }),
                    (
                        Name::from_static("flip"),
                        Argument::Bool {
                            default: Some(false)
                        }
                    ),
                ])
            );
        }
        if let Some(index) = agent.lease {
            let Some(Grant::Session(lease)) = grants.next() else {
                unreachable!("the direct lease must be advertised to {}", ops.role)
            };
            assert_eq!(lease.name.as_str(), "direct");
            assert_eq!(lease.instances.get(), 1);
            assert_eq!(lease.instance_seconds.get(), 30);
            assert_eq!(lease.cumulative_seconds, None);
            assert_eq!(lease.commands, NonZeroU64::new(1));
            assert_eq!(lease.transfer_bytes.get(), 8192);
            assert_eq!(
                lease.remaining,
                LeaseRemaining {
                    instances: 1,
                    instance_seconds: 30,
                    cumulative_seconds: None,
                    commands: Some(1),
                }
            );
            assert_eq!(lease.companions.len(), self.runners[index].companions);
            for (i, name) in lease.companions.iter().enumerate() {
                assert_eq!(name.as_str(), format!("peer-{}", i + 1));
            }
        }
        for &(name, mode) in agent.output.modes() {
            let Some(Grant::Output(output)) = grants.next() else {
                unreachable!("output {name} must be advertised to {}", ops.role)
            };
            assert_eq!(output.name.as_str(), name);
            assert_eq!(output.mode, mode);
            assert_eq!(
                output.payload_max_bytes,
                if mode == OutputMode::Finish { 0 } else { 8192 }
            );
        }
        assert!(grants.next().is_none());
    }
}

impl Output {
    fn receipts(self) -> &'static [Receipt] {
        use Receipt::{Accepted, Stored};
        match self {
            Self::Absent => &[],
            Self::Save => &[Stored],
            Self::Submit | Self::Empty | Self::Finish => &[Accepted],
            Self::SaveFinish => &[Stored, Accepted],
        }
    }
}
