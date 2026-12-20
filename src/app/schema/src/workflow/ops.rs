use super::{RoleId, Session, SessionId, Workflow};
use crate::sandbox::op::{self, Grant, LeaseRemaining, OpsReply};

impl Workflow {
    /// The calling role's public interface, with its current time and session quotas.
    pub fn ops(
        &self,
        role: RoleId,
        remaining_seconds: u64,
        remaining: impl Fn(SessionId, &Session) -> LeaseRemaining,
    ) -> OpsReply {
        let jobs = self.job_functions_of(role).map(|(_, function)| {
            Grant::Job(op::JobFunction {
                help: function.help.clone(),
                name: function.name.clone(),
                payload_max_bytes: function.payload_max_bytes(),
                calls: function.calls,
                cumulative_seconds: function.cumulative_seconds,
                call_timeout_seconds: function.call_timeout_seconds,
                arguments: function.body.arguments.clone(),
            })
        });
        let leases = (self.sessions()).filter(|(_, grant)| grant.holder.role() == role);
        let leases = leases.map(|(id, grant)| {
            let Session {
                name,
                help,
                holder: _,
                runner,
                instances,
                instance_seconds,
                cumulative_seconds,
                commands,
                transfer_bytes,
            } = grant;
            Grant::Session(op::SessionGrant {
                name: name.clone(),
                help: help.clone(),
                instances: *instances,
                instance_seconds: *instance_seconds,
                cumulative_seconds: *cumulative_seconds,
                commands: *commands,
                transfer_bytes: *transfer_bytes,
                companions: (self.runner(*runner).companions.iter())
                    .map(|companion| companion.name.clone())
                    .collect(),
                remaining: remaining(id, grant),
            })
        });
        let outputs = self.output_grants(role).map(|grant| {
            Grant::Output(op::OutputGrant {
                name: grant.name.clone(),
                help: grant.help.to_owned(),
                mode: grant.mode,
                payload_max_bytes: self.final_call().output_limit(grant.mode).bytes(),
            })
        });
        let sandbox = self.sandbox(role);
        OpsReply {
            role: sandbox.name.clone(),
            remaining_seconds,
            resources: sandbox.needs.resources().into(),
            grants: jobs.chain(leases).chain(outputs).collect(),
        }
    }
}
