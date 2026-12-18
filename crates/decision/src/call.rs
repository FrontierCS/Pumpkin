//! Calls of a grant that the caller's role holds. A job function's call starts a job. An output
//! grant's saves or locks the caller's output in the same turn that checks the call.

mod job;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use schema::ir::{Name, OutputCall};
use schema::sandbox::op::{CallReply, OpReply, OutputReply, Receipt};

use crate::ops::{Held, Working};
use crate::{Action, Core, PayloadRef, WorkEnd};

impl Core<'_> {
    pub(super) fn call(
        &mut self,
        working: &Working,
        function: &Name,
        payload: PayloadRef,
        arguments: &BTreeMap<Name, String>,
        then: &mut Vec<Action>,
    ) -> Result<OpReply, String> {
        let deadline = working.end();
        let (agent, mode) = match self.held(working, function)? {
            Held::Job(id) => return self.job(id, payload, arguments, deadline, then),
            held @ Held::Session(_) => return Err(held.misnamed(function, "a function")),
            Held::Output(agent, mode) => (agent, mode),
        };

        let call = mode.call(function, arguments)?;
        let Some(work) = self.agents.get_mut(&agent) else {
            unreachable!(
                "`held` names an output grant only for a `Working::Agent`, which `working` gives \
                 only for an agent whose work the core holds"
            )
        };
        let limit = self.workflow.final_call().output_limit(mode);
        fits(function, &payload, limit.bytes())?;
        if let OutputCall::Save | OutputCall::SaveAndLock = call {
            work.output = Some(payload);
        }
        let (returned, end) = match call {
            OutputCall::Save => (Receipt::Stored, deadline),
            OutputCall::SaveAndLock | OutputCall::Lock => {
                let grace = self.workflow.agent_by_id(agent).finalize_grace;
                let end = self.now.saturating_add(grace).min(deadline);
                work.grace_end = Some(end);
                if grace.is_zero() {
                    self.end_work(agent, WorkEnd::Finalized, then);
                }
                (Receipt::Accepted, end)
            }
        };
        Ok(OpReply::Call(CallReply::Output(OutputReply {
            returned,
            remaining_seconds: self.seconds_left(end),
        })))
    }
}

fn fits(name: &Name, payload: &PayloadRef, max_bytes: u64) -> Result<(), String> {
    if payload.size <= max_bytes {
        Ok(())
    } else if max_bytes == 0 {
        Err(format!("`{name}` takes no payload: omit the file"))
    } else {
        Err(format!(
            "the payload is {} bytes, over `{name}`'s limit of {max_bytes}: send a smaller one",
            payload.size
        ))
    }
}
