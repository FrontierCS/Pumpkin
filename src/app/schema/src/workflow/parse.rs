use std::collections::BTreeMap;
use std::iter;
use std::num::NonZeroU64;
use std::time::Duration;

use super::errors::{Errors, Reported};
use super::{
    Agent, AgentId, Final, Holder, JobFunction, MAX_RUN_SECONDS, Needs, ParseErrors, RoleId,
    Runner, RunnerId, Sandbox, Session, Target, TargetId, Workflow,
};
use crate::ir::{self, JsonPointer, Name, RolePath};
use crate::sandbox::op::{LeaseRemaining, OpReply, OpsReply};
use crate::sandbox::{MAX_OP_PAYLOAD_BYTES, MAX_TRANSFER_BYTES, ToSandbox};
use crate::{frame, path_holds};

impl Workflow {
    /// Parses `ir`: resolves its names to ids, and reports each rule it breaks
    /// [at](super::ParseError::at) its place. Each reference names a role of the required kind,
    /// every role is reached, and grant names are local to each holder. A rule about parts that
    /// fail to resolve goes unchecked, so fixing these errors may reveal others.
    pub fn parse(ir: &ir::Workflow) -> Result<Self, ParseErrors> {
        Parser::default().workflow(ir)
    }

    fn check_ops(&self) -> Result<(), ParseErrors> {
        let mut errors = Errors::default();
        for (role, sandbox) in self.roles() {
            let mut ops = self.initial_ops(role);
            if ops.grants.is_empty() {
                continue;
            }
            // Quotas can only shrink. Use the widest possible time and op number
            // so a later reply still fits after framing and JSON escaping.
            ops.remaining_seconds = u64::MAX;
            let message = ToSandbox::OpReply {
                op: u32::MAX,
                reply: OpReply::Ops(ops),
            };
            if let Err(error) = frame::write(&mut std::io::sink(), &message, &[]) {
                errors.report(sandbox.at.clone(), format!("the role's ops reply cannot be sent: {error}: shorten its public grant interface"));
            }
        }
        errors.finish(Ok(()))
    }

    fn initial_ops(&self, role: RoleId) -> OpsReply {
        self.ops(role, self.work_deadline().as_secs(), |_, grant| {
            LeaseRemaining {
                instances: grant.instances.get(),
                instance_seconds: grant.instance_seconds.get(),
                cumulative_seconds: grant.cumulative_seconds.map(NonZeroU64::get),
                commands: grant.commands.map(NonZeroU64::get),
            }
        })
    }
}

impl ir::AssetPath {
    fn holds(&self, path: &str) -> bool {
        path_holds(self.as_str(), path)
    }
}

impl RolePath {
    fn is_ancestor_of(&self, path: &str) -> bool {
        path != self.as_str() && path_holds(self.as_str(), path)
    }
}

#[derive(Default)]
struct Parser<'ir> {
    errors: Errors,
    role_ids: BTreeMap<&'ir str, RoleId>,
    /// Even a role with invalid needs has an id and may be named by a grant.
    roles: &'ir [ir::Role],
    agents: Vec<DeclaredAgent<'ir>>,
    targets: BTreeMap<RoleId, Target>,
    runners: BTreeMap<RoleId, Runner>,
    holders: Vec<Holding<'ir>>,
    /// Each job function's target, holder and name, in the IR's order.
    called: Vec<(TargetId, AgentId, &'ir Name)>,
    job_functions: Vec<JobFunction>,
}

/// A role that holds sessions, with each of them, its name and its place.
struct Holding<'ir> {
    holder: Holder,
    sessions: Vec<(JsonPointer, &'ir Name, &'ir str, &'ir ir::Session)>,
}

struct DeclaredAgent<'ir> {
    at: JsonPointer,
    agent: Agent,
    runtime: &'ir ir::AgentRuntime,
}

impl<'ir> Parser<'ir> {
    fn workflow(mut self, ir: &'ir ir::Workflow) -> Result<Workflow, ParseErrors> {
        self.roles = &ir.roles;
        let roles = self.sandboxes();
        let agents = std::mem::take(&mut self.agents);
        if agents.is_empty() {
            self.errors.report(
                JsonPointer::root().token("roles"),
                "no role is an agent: declare an agent",
            );
        }
        let target_holders = std::mem::take(&mut self.holders);
        for DeclaredAgent { at, agent, runtime } in &agents {
            self.grants(at, agent.id, &runtime.grants);
        }
        self.holders.extend(target_holders);
        // After the grants, since the final call's target is one that no job function names.
        let target = self.final_target(&ir.final_call.target);
        if !agents.is_empty() {
            self.uncalled(target.as_ref().ok().copied());
        }
        let final_call = self.final_call(&ir.final_call, target);
        self.lifetime(ir, &agents);
        let sessions = self.sessions();
        let (final_call, sessions) = self
            .errors
            .finish(final_call.and_then(|call| Ok((call, sessions?))))?;
        let capacity = super::capacity::for_workflow(
            &roles,
            agents.iter().map(|declared| declared.agent.id),
            &self.targets,
            &self.job_functions,
            &sessions,
            &final_call,
        )?;
        let mut workflow = Workflow {
            ir: ir.clone(),
            roles,
            agents: BTreeMap::new(),
            targets: self.targets,
            runners: self.runners,
            job_functions: self.job_functions,
            sessions,
            final_call,
            capacity,
        };
        workflow.check_ops()?;
        for DeclaredAgent {
            mut agent, runtime, ..
        } in agents
        {
            if runtime.prepend_grant_help {
                let mut stdin = workflow.initial_ops(agent.id.role()).guide();
                stdin.push_str("\n---\n\nTask\n\n");
                stdin.push_str(agent.stdin.as_deref().unwrap_or_default());
                agent.stdin = Some(stdin);
            }
            workflow.agents.insert(agent.id, agent);
        }
        Ok(workflow)
    }

    fn sandboxes(&mut self) -> Vec<Sandbox> {
        let roles = self.roles;
        let mut sandboxes = Vec::with_capacity(roles.len());
        let list = JsonPointer::root().token("roles");
        let names = roles.iter().map(|role| &role.name);
        self.errors.unique(names, |index| list.token(index));
        for (index, role) in roles.iter().enumerate() {
            let (at, id) = (list.token(index), RoleId(index));
            let ir::Role {
                name,
                image,
                assets,
                user,
                needs,
                runtime,
            } = role;
            self.assets(&at, assets);
            match Needs::try_from(needs) {
                Ok(needs) => sandboxes.push(Sandbox {
                    name: name.clone(),
                    image: image.clone(),
                    assets: assets.clone(),
                    user: *user,
                    needs,
                    at: at.clone(),
                }),
                Err(message) => {
                    self.errors
                        .report(at.token("needs").token("memory_bytes"), message);
                }
            }
            let runtime_at = at.token("runtime");
            match runtime {
                ir::Runtime::Agent(agent) => {
                    self.agent(runtime_at.token("agent"), id, agent, assets);
                }
                ir::Runtime::Target(target) => self.target(&runtime_at.token("target"), id, target),
                ir::Runtime::Runner(runner) => self.runner(&runtime_at.token("runner"), id, runner),
            }
            // A name given twice, which `unique` has reported, resolves to its first role.
            self.role_ids.entry(name.as_str()).or_insert(id);
        }
        sandboxes
    }

    fn assets(&mut self, role: &JsonPointer, assets: &[ir::Asset]) {
        let at = |index: usize| role.token("assets").token(index);
        for (index, ir::Asset { path, files: _ }) in assets.iter().enumerate() {
            let overlaps = |other: &ir::Asset| {
                other.path.holds(path.as_str()) || path.holds(other.path.as_str())
            };
            let Some(other) = assets[..index].iter().position(overlaps) else {
                continue;
            };
            let (other_path, other_at) = (&assets[other].path, at(other));
            let message = if other_path == path {
                format!("`{path}` is also the path of {other_at}: hold an asset at each path once")
            } else {
                let relation = if other_path.holds(path.as_str()) {
                    "is below"
                } else {
                    "holds"
                };
                format!(
                    "`{path}` {relation} `{other_path}`, the path of {other_at}: hold each asset \
                     outside the others"
                )
            };
            self.errors.report(at(index).token("path"), message);
        }
    }

    fn agent(
        &mut self,
        at: JsonPointer,
        role: RoleId,
        runtime: &'ir ir::AgentRuntime,
        assets: &[ir::Asset],
    ) {
        let ir::AgentRuntime {
            command,
            dirs,
            files,
            prepend_grant_help: _,
            stdin,
            finalize_grace_seconds,
            egress,
            grants: _,
        } = runtime;
        self.agent_paths(&at, dirs, files, assets);
        let model = egress.model.clone();
        let mut dirs = dirs.clone();
        dirs.sort_by(|a, b| a.path.cmp(&b.path));
        let agent = Agent {
            id: AgentId(role),
            command: command.clone(),
            dirs,
            files: files.clone(),
            stdin: stdin.clone(),
            finalize_grace: Duration::from_secs(*finalize_grace_seconds),
            model,
        };
        self.agents.push(DeclaredAgent { at, agent, runtime });
    }

    fn agent_paths(
        &mut self,
        runtime: &JsonPointer,
        dirs: &[ir::Dir],
        files: &[ir::File],
        assets: &[ir::Asset],
    ) {
        let file_paths = files.iter().map(|file| &file.path);
        let all: Vec<&RolePath> = dirs.iter().map(|dir| &dir.path).chain(file_paths).collect();
        let at = |index: usize| match index.checked_sub(dirs.len()) {
            None => runtime.token("dirs").token(index),
            Some(file) => runtime.token("files").token(file),
        };
        for (index, path) in all.iter().enumerate() {
            let earlier = all[..index].iter().position(|earlier| earlier == path);
            let file =
                (dirs.len()..all.len()).find(|&file| all[file].is_ancestor_of(path.as_str()));
            // The role's sandboxes hold each asset read-only, so nothing can be put there.
            let asset = assets.iter().find(|asset| asset.path.holds(path.as_str()));
            let message = match (earlier, file, asset) {
                (Some(earlier), _, _) => {
                    let earlier = at(earlier);
                    format!("`{path}` is also the path of {earlier}: put each path once")
                }
                (None, Some(file), _) => format!(
                    "`{path}` is below `{}`, the file at {}: put it outside every file",
                    all[file],
                    at(file)
                ),
                (None, None, Some(asset)) => {
                    let at = if asset.path.as_str() == path.as_str() {
                        String::from("is")
                    } else {
                        format!("is below `{}`,", asset.path)
                    };
                    format!(
                        "`{path}` {at} where the role holds an asset read-only: put it outside \
                         every asset"
                    )
                }
                (None, None, None) => continue,
            };
            self.errors.report(at(index).token("path"), message);
        }
        for (index, file) in files.iter().enumerate() {
            let path = &file.path;
            let above = assets
                .iter()
                .find(|asset| path.is_ancestor_of(asset.path.as_str()));
            let Some(asset) = above else {
                continue;
            };
            let message = format!(
                "`{path}` is a file above the asset at `{}`: hold the asset outside every file",
                asset.path
            );
            let at = runtime.token("files").token(index).token("path");
            self.errors.report(at, message);
        }
    }

    fn runner(&mut self, at: &JsonPointer, role: RoleId, runner: &ir::RunnerRuntime) {
        let ir::RunnerRuntime {
            cwd,
            env,
            companions,
        } = runner;
        let list = at.token("companions");
        let names = companions.iter().map(|companion| &companion.name);
        self.errors.unique(names, |index| list.token(index));
        let runner = Runner {
            cwd: cwd.clone(),
            env: env.clone(),
            companions: companions.clone(),
        };
        self.runners.insert(role, runner);
    }

    /// Holds `sessions`, target `target`'s at `at`, for [`Self::sessions`] to parse.
    fn hold(&mut self, at: &JsonPointer, target: TargetId, sessions: &'ir [ir::NamedSession]) {
        let list = at.token("sessions");
        let names = sessions.iter().map(|named| &named.name);
        self.errors.unique(names, |index| list.token(index));
        let sessions = sessions.iter().enumerate();
        let sessions = sessions.map(|(index, named)| {
            let ir::NamedSession {
                name,
                help,
                session,
            } = named;
            (
                list.token(index).token("session"),
                name,
                help.as_str(),
                session,
            )
        });
        self.holders.push(Holding {
            holder: Holder::Target(target),
            sessions: sessions.collect(),
        });
    }

    fn target(&mut self, at: &JsonPointer, role: RoleId, target: &'ir ir::TargetRuntime) {
        let ir::TargetRuntime {
            lifetime,
            cwd,
            env,
            egress,
            sessions,
        } = target;
        let lifetime = lifetime.unwrap_or(ir::TargetLifetime::PerCall);
        if lifetime == ir::TargetLifetime::WorkPhase && !egress.is_empty() {
            self.errors.report(
                at.token("egress"),
                "model egress requires a `per_call` target",
            );
        }
        self.hold(at, TargetId(role), sessions);
        let target = Target {
            lifetime,
            cwd: cwd.clone(),
            env: env.clone(),
            model: egress.model.clone(),
        };
        self.targets.insert(role, target);
    }

    fn grants(&mut self, at: &JsonPointer, holder: AgentId, grants: &'ir [ir::Grant]) {
        let list = at.token("grants");
        self.errors
            .unique(grants.iter().map(|grant| &grant.name), |index| {
                list.token(index)
            });
        let mut sessions = Vec::new();
        for (index, grant) in grants.iter().enumerate() {
            match &grant.function {
                ir::Function::Job(job) => {
                    let at = list.token(index).token("job");
                    if let Ok(job) = self.job_function(&at, holder, &grant.name, &grant.help, job) {
                        self.job_functions.push(job);
                    }
                }
                ir::Function::Session(session) => {
                    let at = list.token(index).token("session");
                    sessions.push((at, &grant.name, grant.help.as_str(), session));
                }
                ir::Function::Output(_) => {}
            }
        }
        self.holders.push(Holding {
            holder: Holder::Agent(holder),
            sessions,
        });
    }

    fn job_function(
        &mut self,
        at: &JsonPointer,
        holder: AgentId,
        name: &'ir Name,
        help: &str,
        job: &'ir ir::JobFunction,
    ) -> Result<JobFunction, Reported> {
        let ir::JobFunction {
            target,
            body,
            keywords,
            payload_max_bytes,
            calls,
            cumulative_seconds,
            call_timeout_seconds,
        } = job;
        let bounded = self.payload_bound(at, &format!("`{name}`'s"), *payload_max_bytes);
        let target_at = at.token("target");
        let target_id = self.call_target(&target_at, target, "a job's target")?;
        let first = self
            .called
            .iter()
            .find(|(target, agent, _)| *target == target_id && *agent == holder)
            .filter(|_| self.targets[&target_id.0].lifetime == ir::TargetLifetime::PerCall);
        let shared = match first {
            Some((_, _, first)) => Err(self.errors.report(
                target_at,
                format!(
                    "`{target}` is the target of job functions `{first}` and `{name}`: name each \
                     target from one function"
                ),
            )),
            None => Ok(()),
        };
        self.called.push((target_id, holder, name));
        shared.and(bounded).map(|payload_max_bytes| JobFunction {
            holder,
            name: name.clone(),
            help: help.to_owned(),
            target: target_id,
            body: body.clone(),
            keywords: keywords.clone(),
            payload_max_bytes,
            calls: *calls,
            cumulative_seconds: *cumulative_seconds,
            call_timeout_seconds: *call_timeout_seconds,
        })
    }

    fn sessions(&mut self) -> Result<Vec<Session>, Reported> {
        let holders = std::mem::take(&mut self.holders);
        let mut parsed = Vec::new();
        let mut earlier: Vec<(Holder, &Name, &ir::Session)> = Vec::new();
        for Holding { holder, sessions } in &holders {
            for (at, name, help, session) in sessions {
                let held = (*holder, *name, *session);
                let leased = self.session(at, held, help, &earlier);
                parsed.push(leased);
                earlier.push(held);
            }
        }
        self.unleased(&earlier);
        parsed.into_iter().collect()
    }

    fn session(
        &mut self,
        at: &JsonPointer,
        (holder, name, grant): (Holder, &Name, &ir::Session),
        help: &str,
        earlier: &[(Holder, &Name, &ir::Session)],
    ) -> Result<Session, Reported> {
        let ir::Session {
            runner,
            instances,
            instance_seconds,
            cumulative_seconds,
            commands,
            transfer_bytes,
        } = grant;
        // The host holds each transfer on its disk as it moves it.
        let bounded = if transfer_bytes.get() > MAX_TRANSFER_BYTES {
            Err(self.errors.report(
                at.token("transfer_bytes"),
                format!(
                    "`{name}`'s `transfer_bytes` is {transfer_bytes}, over the transfer limit of \
                     {MAX_TRANSFER_BYTES}: give at most that"
                ),
            ))
        } else {
            Ok(())
        };
        let runner_at = at.token("runner");
        let first = earlier.iter().find(|(other, _, earlier)| {
            let different_agents =
                matches!((holder, other), (Holder::Agent(a), Holder::Agent(b)) if a != *b);
            earlier.runner == *runner && !different_agents
        });
        let shared = match first {
            Some((first_holder, first, _)) => {
                let holder_name = |held: &Holder| &self.roles[held.role().0].name;
                let message = format!(
                    "`{runner}` is named by `{}`'s session `{}` and `{}`'s `{name}`: name each \
                     runner from one session",
                    holder_name(first_holder),
                    first,
                    holder_name(&holder)
                );
                Err(self.errors.report(runner_at.clone(), message))
            }
            None => Ok(()),
        };
        // After the rules above, so that they are reported though the role fails to resolve.
        let id = self.resolve(&runner_at, runner)?;
        if !self.runners.contains_key(&id) {
            let kind = self.kind(id);
            return Err(self
                .errors
                .report(runner_at, format!("`{runner}` is {kind}: name a runner")));
        }
        if let Holder::Agent(_) = holder {
            self.agents_runner(&runner_at, id)?;
        }
        shared.and(bounded).map(|()| Session {
            name: name.clone(),
            holder,
            runner: RunnerId(id),
            help: help.to_owned(),
            instances: *instances,
            instance_seconds: *instance_seconds,
            cumulative_seconds: *cumulative_seconds,
            commands: *commands,
            transfer_bytes: *transfer_bytes,
        })
    }

    fn agents_runner(&mut self, at: &JsonPointer, runner: RoleId) -> Result<(), Reported> {
        // So that the agent never runs what a target's image holds ([`ir::Session::runner`]), in
        // any container of the runner's.
        let role = &self.roles[runner.0].name;
        let own = (
            format!("`{role}`"),
            "the runner",
            &self.roles[runner.0].image,
        );
        let companions = self.runners[&runner].companions.iter().map(|companion| {
            let runs = format!("`{role}`'s companion `{}`", companion.name);
            (runs, "the companion", &companion.image)
        });
        let mut checked = Ok(());
        for (runs, give, image) in iter::once(own).chain(companions) {
            let mut targets = self.targets.keys();
            let Some(target) = targets.find(|target| self.roles[target.0].image == *image) else {
                continue;
            };
            let target = &self.roles[target.0].name;
            let message = format!(
                "{runs} runs target `{target}`'s image, {image}: give {give} an image no target \
                 has"
            );
            checked = Err(self.errors.report(at.clone(), message));
        }
        checked
    }

    fn unleased(&mut self, grants: &[(Holder, &Name, &ir::Session)]) {
        let named = |role: &Name| grants.iter().any(|(_, _, grant)| grant.runner == *role);
        let runners: Vec<RoleId> = self.runners.keys().copied().collect();
        for runner in runners {
            let name = &self.roles[runner.0].name;
            if !named(name) {
                let message =
                    format!("`{name}` is a runner that no session names: name it from one");
                (self.errors).report(JsonPointer::root().token("roles").token(runner.0), message);
            }
        }
    }

    fn resolve(&mut self, at: &JsonPointer, name: &Name) -> Result<RoleId, Reported> {
        let id = self.role_ids.get(name.as_str()).copied();
        id.ok_or_else(|| {
            let message = format!("no role is named `{name}`: name one listed in `roles`");
            self.errors.report(at.clone(), message)
        })
    }

    // So that each target is reached, as each runner is (`Self::unleased`).
    fn uncalled(&mut self, final_target: Option<TargetId>) {
        let targets: Vec<RoleId> = self.targets.keys().copied().collect();
        for target in targets {
            let name = &self.roles[target.0].name;
            let named = self.role_ids.get(name.as_str()) == Some(&target);
            let called = self
                .called
                .iter()
                .any(|(called, _, _)| called.role() == target);
            if named && !called && final_target != Some(TargetId(target)) {
                let message = format!(
                    "`{name}` is a target that no job function or final call names: name it from \
                     one"
                );
                (self.errors).report(JsonPointer::root().token("roles").token(target.0), message);
            }
        }
    }

    fn kind(&self, id: RoleId) -> &'static str {
        if self.targets.contains_key(&id) {
            "a target"
        } else if self.runners.contains_key(&id) {
            "a runner"
        } else {
            "an agent"
        }
    }

    /// `bytes`, the `payload_max_bytes` below `at` of `whose` (as "`train`'s"), if an op can
    /// carry that many.
    fn payload_bound(
        &mut self,
        at: &JsonPointer,
        whose: &str,
        bytes: NonZeroU64,
    ) -> Result<NonZeroU64, Reported> {
        // Every payload reaches its body through an op, which carries no more.
        if bytes.get() > MAX_OP_PAYLOAD_BYTES {
            return Err(self.errors.report(
                at.token("payload_max_bytes"),
                format!(
                    "{whose} `payload_max_bytes` is {bytes}, over the op payload limit of \
                     {MAX_OP_PAYLOAD_BYTES}: give at most that"
                ),
            ));
        }
        Ok(bytes)
    }

    /// The target that `target`, at `at`, names as `named_as` (as "a job's target").
    fn call_target(
        &mut self,
        at: &JsonPointer,
        target: &Name,
        named_as: &str,
    ) -> Result<TargetId, Reported> {
        let id = self.resolve(at, target)?;
        if !self.targets.contains_key(&id) {
            let kind = self.kind(id);
            let message = format!("`{target}` is {kind}: name a target as {named_as}");
            return Err(self.errors.report(at.clone(), message));
        }
        Ok(TargetId(id))
    }

    fn final_target(&mut self, target: &Name) -> Result<TargetId, Reported> {
        let at = JsonPointer::root().token("final").token("target");
        let id = self.call_target(&at, target, "the final call's target")?;
        if self.targets[&id.0].lifetime == ir::TargetLifetime::WorkPhase {
            return Err(self.errors.report(
                at,
                format!("`{target}` is a work target: give the final call a fresh target"),
            ));
        }
        // So that the final call, like a job, has its target to itself.
        if let Some((_, _, function)) = self.called.iter().find(|(target, _, _)| *target == id) {
            let message = format!(
                "`{target}` is the final call's target and `{function}`'s: give the final call a \
                 role no job names"
            );
            return Err(self.errors.report(at, message));
        }
        Ok(id)
    }

    fn lifetime(&mut self, ir: &ir::Workflow, agents: &[DeclaredAgent<'_>]) {
        let root = JsonPointer::root();
        let grace = agents
            .iter()
            .map(|declared| {
                let at = declared.at.token("finalize_grace_seconds");
                (declared.runtime.finalize_grace_seconds, at)
            })
            .max_by_key(|(seconds, _)| *seconds);
        let parts = [
            (ir.deadline_seconds.get(), root.token("deadline_seconds")),
            (
                ir.final_call.timeout_seconds.get(),
                root.token("final").token("timeout_seconds"),
            ),
        ];
        let mut longest = None;
        let mut total = 0_u128;
        for (seconds, at) in parts.into_iter().chain(grace) {
            total += u128::from(seconds);
            if longest.as_ref().is_none_or(|(most, _)| seconds > *most) {
                longest = Some((seconds, at));
            }
        }
        if total <= u128::from(MAX_RUN_SECONDS) {
            return;
        }
        if let Some((_, at)) = longest {
            self.errors.report(
                at,
                format!(
                    "the deadline, the longest finalize grace and the final call's timeout add up \
                     to {total} s, over the {MAX_RUN_SECONDS} s, {} days, that a run may last \
                     besides its sandboxes' startups: shorten this one",
                    MAX_RUN_SECONDS / (24 * 60 * 60)
                ),
            );
        }
    }

    fn final_call(
        &mut self,
        final_call: &ir::Final,
        target: Result<TargetId, Reported>,
    ) -> Result<Final, Reported> {
        let ir::Final {
            target: _,
            body,
            keywords,
            payload_max_bytes,
            timeout_seconds,
        } = final_call;
        let at = JsonPointer::root().token("final");
        let payload_max_bytes = self.payload_bound(&at, "the final call's", *payload_max_bytes);
        let target = target?;
        payload_max_bytes.map(|payload_max_bytes| Final {
            target,
            body: body.clone(),
            keywords: keywords.clone(),
            payload_max_bytes,
            timeout: Duration::from_secs(timeout_seconds.get()),
        })
    }
}
