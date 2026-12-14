//! The core names the job whose output to return. Only the driver
//! holds that output and checks which caller asked for it.

use std::collections::BTreeMap;

use decision::{CallResult, JobId, OpId, Outcome};
use schema::sandbox::op::OpReply;
use schema::workflow::AgentId;

use crate::{Asked, Unanswered};

#[derive(Default)]
pub(super) struct Results(BTreeMap<JobId, Output>);

struct Output {
    owner: Option<AgentId>,
    value: CallResult,
}

impl Results {
    pub(super) fn store(
        &mut self,
        job: JobId,
        owner: Option<AgentId>,
        value: CallResult,
    ) -> Result<(), String> {
        let std::collections::btree_map::Entry::Vacant(slot) = self.0.entry(job) else {
            return Err(format!("job {} returned twice", job.0));
        };
        slot.insert(Output { owner, value });
        Ok(())
    }

    pub(super) fn get(&self, job: JobId) -> Option<&CallResult> {
        self.0.get(&job).map(|result| &result.value)
    }

    pub(super) fn finish(&mut self, outcome: Outcome<JobId>) -> Result<Outcome, String> {
        let result = match outcome.result {
            Ok(job) => {
                let output = self
                    .0
                    .remove(&job)
                    .filter(|output| output.owner.is_none())
                    .ok_or_else(|| format!("job {} has no final result", job.0))?;
                Ok(output.value)
            }
            Err(why) => Err(why),
        };
        Ok(Outcome {
            agents: outcome.agents,
            result,
        })
    }

    pub(super) fn resolve(
        &self,
        op: OpId,
        asked: &Asked,
        reply: OpReply<JobId>,
    ) -> Result<OpReply, String> {
        let status = match &reply {
            OpReply::Status(status) => Some(JobId(status.job)),
            _ => None,
        };
        reply.try_map_return(|job| {
            if let Asked::Channel(decision::Caller::Agent(id), Unanswered::Status(_, requested)) =
                asked
                && job == *requested
                && status == Some(job)
                && let Some(call) = self.0.get(&job)
                && call.owner == Some(*id)
            {
                return Ok(call.value.returned());
            }
            Err(format!("job {} has no result for op {}", job.0, op.0))
        })
    }
}
