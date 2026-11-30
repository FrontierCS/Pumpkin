//! How many sandboxes of each role a run runs at once.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::errors::Errors;
use super::{JobFunctionId, ParseErrors, RoleId, SessionId, Workflow};
use crate::ir::TargetLifetime;

/// The simultaneous instances of each role in each phase. Each function owns one slot of its
/// target; each session owns a range of runner slots for every instance of its holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capacity {
    work: BTreeMap<RoleId, NonZeroU32>,
    final_phase: BTreeMap<RoleId, NonZeroU32>,
    functions: BTreeMap<JobFunctionId, u32>,
    sessions: BTreeMap<SessionId, u32>,
}

impl Capacity {
    /// What a workflow holds until its parsing has counted.
    pub(super) const fn uncounted() -> Self {
        Self {
            work: BTreeMap::new(),
            final_phase: BTreeMap::new(),
            functions: BTreeMap::new(),
            sessions: BTreeMap::new(),
        }
    }

    pub(super) fn of(workflow: &Workflow) -> Result<Self, ParseErrors> {
        let mut errors = Errors::default();
        let counted = Self::count(workflow).map_err(|role| {
            let sandbox = workflow.sandbox(role);
            errors.report(
                sandbox.at.clone(),
                format!(
                    "role `{}` needs more than {} simultaneous sandboxes: reduce its grants",
                    sandbox.name,
                    u32::MAX
                ),
            )
        });
        errors.finish(counted)
    }

    /// Fails with the role whose count overflows.
    fn count(workflow: &Workflow) -> Result<Self, RoleId> {
        let mut work = BTreeMap::new();
        let mut final_phase = BTreeMap::new();
        let final_role = workflow.final_call().target.role();
        final_phase.insert(final_role, NonZeroU32::MIN);
        for agent in workflow.agents() {
            work.insert(agent.id.role(), NonZeroU32::MIN);
        }
        for target in workflow.work_targets() {
            work.insert(target.role(), NonZeroU32::MIN);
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
        let mut functions = BTreeMap::new();
        for (id, function) in workflow.job_functions() {
            if workflow.target(function.target).lifetime == TargetLifetime::PerCall {
                functions.insert(id, reserve(&mut work, function.target.role(), 1)?);
            }
        }
        let mut sessions = BTreeMap::new();
        for (id, grant) in workflow.sessions() {
            let holder = grant.holder.role();
            let runner = grant.runner.role();
            let phase = if holder == final_role {
                &mut final_phase
            } else {
                &mut work
            };
            let count = phase[&holder]
                .get()
                .checked_mul(grant.instances.get())
                .ok_or(runner)?;
            sessions.insert(id, reserve(phase, runner, count)?);
        }
        Ok(Self {
            work,
            final_phase,
            functions,
            sessions,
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
