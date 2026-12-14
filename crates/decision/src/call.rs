//! A job starts on its target. A submission changes the calling agent's state in this turn.

mod job;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZeroU64;

use schema::ir::{Name, Submission};
use schema::sandbox::op::{CallReply, OpReply, Receipt, SubmissionReply};

use crate::ops::{Held, Working};
use crate::{Action, Core, JobId, PayloadRef, WorkEnd};

impl Core<'_> {
    pub(super) fn call(
        &mut self,
        working: &Working,
        function: &Name,
        payload: &PayloadRef,
        arguments: &BTreeMap<Name, String>,
        then: &mut Vec<Action>,
    ) -> Result<OpReply<JobId>, String> {
        let deadline = working.end();
        let (agent, mode) = match self.held(working, function)? {
            Held::Job(id) => return self.job(id, payload, arguments, deadline, then),
            held @ Held::Session(_) => return Err(held.misnamed(function, "a function")),
            Held::Submission(agent, mode) => (agent, mode),
        };

        let lock = mode.locks(function, arguments)?;
        let work = self
            .agents
            .get_mut(&agent)
            .ok_or("this agent is outside the workflow: make no ops")?;
        match mode {
            Submission::Submit | Submission::Save => {
                fits(
                    function,
                    payload,
                    self.workflow.final_call().payload_max_bytes(),
                )?;
                work.submission = Some(payload.clone());
            }
            Submission::Finish => {
                if payload.size != 0 {
                    return Err(format!("`{function}` takes no payload: omit the file"));
                }
            }
        }
        let (returned, end) = if lock {
            let grace = self.workflow.agent_by_id(agent).finalize_grace;
            let end = self.now.saturating_add(grace).min(deadline);
            work.grace_end = Some(end);
            if grace.is_zero() {
                self.end_work(agent, WorkEnd::Finalized, then);
            }
            (Receipt::Accepted, end)
        } else {
            (Receipt::Stored, deadline)
        };
        Ok(OpReply::Call(CallReply::Submission(SubmissionReply {
            returned,
            remaining_seconds: self.seconds_left(end),
        })))
    }
}

fn fits(name: &Name, payload: &PayloadRef, max_bytes: NonZeroU64) -> Result<(), String> {
    if payload.size <= max_bytes.get() {
        Ok(())
    } else {
        Err(format!(
            "the payload is {} bytes, over `{name}`'s limit of {max_bytes}: send a smaller one",
            payload.size
        ))
    }
}
