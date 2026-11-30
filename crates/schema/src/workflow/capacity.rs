//! How many sandboxes of each role a run runs at once.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::errors::Errors;
use super::{
    AgentId, Final, JobFunction, JobFunctionId, ParseErrors, RoleId, Sandbox, Session, SessionId,
    Target,
};
use crate::ir::TargetLifetime;

/// The simultaneous instances of each role in each phase. Each function whose target is per call
/// owns one slot of it; each session owns a range of runner slots for every instance of its
/// holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capacity {
    work: BTreeMap<RoleId, NonZeroU32>,
    final_phase: BTreeMap<RoleId, NonZeroU32>,
    functions: BTreeMap<JobFunctionId, u32>,
    sessions: BTreeMap<SessionId, u32>,
}

impl Capacity {
    /// Counts from a workflow's parsed parts, each indexed as the workflow holds it.
    pub(super) fn of(
        roles: &[Sandbox],
        agents: impl Iterator<Item = AgentId>,
        targets: &BTreeMap<RoleId, Target>,
        job_functions: &[JobFunction],
        sessions: &[Session],
        final_call: &Final,
    ) -> Result<Self, ParseErrors> {
        let mut errors = Errors::default();
        let counted = Self::count(agents, targets, job_functions, sessions, final_call);
        let counted = counted.map_err(|role| {
            let sandbox = &roles[role.0];
            errors.report(
                sandbox.at.clone(),
                format!(
                    "role `{}` needs more than {} simultaneous sandboxes: ask for fewer in the \
                     grants that name it",
                    sandbox.name,
                    u32::MAX
                ),
            )
        });
        errors.finish(counted)
    }

    /// Fails with the role whose count overflows.
    fn count(
        agents: impl Iterator<Item = AgentId>,
        targets: &BTreeMap<RoleId, Target>,
        job_functions: &[JobFunction],
        sessions: &[Session],
        final_call: &Final,
    ) -> Result<Self, RoleId> {
        let mut work = BTreeMap::new();
        let mut final_phase = BTreeMap::new();
        let final_role = final_call.target.role();
        final_phase.insert(final_role, NonZeroU32::MIN);
        for agent in agents {
            work.insert(agent.role(), NonZeroU32::MIN);
        }
        for (&role, target) in targets {
            if target.lifetime == TargetLifetime::WorkPhase {
                work.insert(role, NonZeroU32::MIN);
            }
        }
        let reserve = |phase: &mut BTreeMap<_, NonZeroU32>, role, count: u32| {
            let first = phase.get(&role).map_or(0, |count| count.get());
            let total = first
                .checked_add(count)
                .and_then(NonZeroU32::new)
                .ok_or(role)?;
            phase.insert(role, total);
            Ok::<_, RoleId>(first)
        };
        let mut function_slots = BTreeMap::new();
        for (index, function) in job_functions.iter().enumerate() {
            let target = function.target.role();
            if targets[&target].lifetime == TargetLifetime::PerCall {
                function_slots.insert(JobFunctionId(index), reserve(&mut work, target, 1)?);
            }
        }
        let mut session_slots = BTreeMap::new();
        for (index, session) in sessions.iter().enumerate() {
            let holder = session.holder.role();
            let runner = session.runner.role();
            let phase = if holder == final_role {
                &mut final_phase
            } else {
                &mut work
            };
            let Some(holders) = phase.get(&holder) else {
                unreachable!(
                    "parsing refuses a target that no job function or final call names, so a \
                     session's holder is counted before the session"
                );
            };
            let count = (holders.get())
                .checked_mul(session.instances.get())
                .ok_or(runner)?;
            session_slots.insert(SessionId(index), reserve(phase, runner, count)?);
        }
        Ok(Self {
            work,
            final_phase,
            functions: function_slots,
            sessions: session_slots,
        })
    }

    /// The roles of the work phase, then those of the final call's, each with its instances.
    pub fn phases(&self) -> [&BTreeMap<RoleId, NonZeroU32>; 2] {
        [&self.work, &self.final_phase]
    }

    /// The most instances of `role` in one phase.
    pub fn instances(&self, role: RoleId) -> NonZeroU32 {
        self.work
            .get(&role)
            .into_iter()
            .chain(self.final_phase.get(&role))
            .copied()
            .max()
            .unwrap_or(NonZeroU32::MIN)
    }

    /// The slot of its target that `function` owns, if each of its calls gets a fresh target.
    pub fn function(&self, function: JobFunctionId) -> Option<u32> {
        self.functions.get(&function).copied()
    }

    /// The first of the runner slots that `session` owns.
    pub fn session(&self, session: SessionId) -> u32 {
        self.sessions[&session]
    }
}
