use std::borrow::Cow;
use std::collections::BTreeMap;

use lang::Args;
use schema::frame::MAX_MESSAGE_BYTES;
use schema::workflow::Workflow;

use crate::wire::{self, Context, Invocation, MESSAGE_BYTES};

/// Check each invocation before building images or reserving sandboxes.
pub fn check(workflow: &Workflow, args: &Args) -> Result<(), String> {
    let fits = |call: Invocation<'_>, reserve| {
        wire::write(std::io::sink(), &call, MESSAGE_BYTES - reserve)
            .map_err(|why| format!("calling `{}` in `{}`: {why}", call.function, call.file))
    };
    for (_, job) in workflow.job_functions() {
        let call = Invocation {
            args: Cow::Borrowed(args),
            file: job.body.file.clone(),
            function: job.body.def.clone(),
            keywords: Cow::Borrowed(&job.keywords),
            context: Context::Job {
                caller: workflow.sandbox(job.holder.role()).name.to_string(),
                arguments: Cow::Owned(BTreeMap::new()),
            },
        };
        // Argument names, types and defaults fit in the ops reply. Supplied values
        // fit in the call frame. The payload itself never enters the interpreter.
        fits(call, 2 * MAX_MESSAGE_BYTES)?;
    }
    let final_call = workflow.final_call();
    let submissions = workflow.agents().enumerate().map(|(index, agent)| {
        let role = workflow.sandbox(agent.id.role()).name.clone();
        // Null takes four bytes. The largest possible slot is the role's index.
        (role, (index >= 1000).then_some(index))
    });
    let call = Invocation {
        args: Cow::Borrowed(args),
        file: final_call.body.file.clone(),
        function: final_call.body.def.clone(),
        keywords: Cow::Borrowed(&final_call.keywords),
        context: Context::Final {
            submissions: Cow::Owned(submissions.collect()),
        },
    };
    fits(call, 0)
}
