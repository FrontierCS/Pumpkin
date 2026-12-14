//! Authorizing ops, and the replies to them.
//!
//! The core authorizes every op from the raw request ([`Request`]), and refuses it, with a
//! reason that says what to do instead, if it fails any of these:
//!
//! - Agents can issue ops until they lock their submissions or their work ends. A job
//!   can issue ops only while its body drives its target.
//! - The caller holds the grant. Its arguments match the grant and the payload fits the job
//!   or final call. Finishing without changing the submission takes no payload.
//! - A job function has calls left, none of its calls queued, running or not yet torn down, and
//!   call time left. A refused call is not charged.
//! - A session has fewer leases open than its `instances`, and time left, for its caller, and a
//!   lease asks to last at most its `instance_seconds`; a lease runs a command or a transfer once
//!   ready, one at a time, while its session has commands left, a command with a timeout, if
//!   given, of at most what the lease, and its holder's work, have left.
//! - A command or a transfer names a container that the lease's runner holds.
//! - A status names one of the caller's jobs, and a session's function one of the caller's leases
//!   of that session.
//!
//! A refused op changes nothing. An op that passes changes the core's state, and the [`Action`]s
//! it calls for follow its reply. Each reply gives the time left: the agent's until its deadline,
//! a call's until its timeout or, for a job function's, its holder's work end, if that is sooner.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::time::Duration;

use schema::ir::{Argv, Container, Name, Submission};
use schema::sandbox::op::{
    CommandStatus, JobState, Last, LeaseRemaining, LeaseReply, LeaseState, LeaseStatusReply,
    OpReply, OpsReply, REASON_BYTES, SessionOp, StatusReply, TransferEnd, TransferStatus,
};
use schema::workflow::{AgentId, ContainerId, JobFunctionId, JobOf, RoleId, SessionId};

use super::jobs::{Job, State};
use super::leases::{self, Work};
use super::{Action, Caller, Core, Direction, JobId, LeaseId, OpId, Phase, Request};

/// A caller whose ops the run takes now, with the role whose grants it holds, and when its work
/// ends, unless it ends it first, as a time since the run started.
pub(super) enum Working {
    /// The agent during its work, before the finalize grace.
    Agent { id: AgentId, deadline: Duration },
    /// A call, while its body runs, until `end`: its timeout, or, for a job function's call, its
    /// holder's work end if that comes first.
    Job {
        job: JobId,
        role: RoleId,
        end: Duration,
    },
}

impl Working {
    fn caller(&self) -> Caller {
        match self {
            Self::Agent { id, .. } => Caller::Agent(*id),
            Self::Job { job, .. } => Caller::Job(*job),
        }
    }

    fn role(&self) -> RoleId {
        match self {
            Self::Agent { id, .. } => id.role(),
            Self::Job { role, .. } => *role,
        }
    }

    pub(super) fn end(&self) -> Duration {
        match self {
            Self::Agent { deadline, .. } => *deadline,
            Self::Job { end, .. } => *end,
        }
    }
}

pub(super) enum Held {
    Job(JobFunctionId),
    Session(SessionId),
    Submission(AgentId, Submission),
}

impl Core<'_> {
    pub(super) fn op(
        &mut self,
        op: OpId,
        caller: Caller,
        request: &Request,
        actions: &mut Vec<Action>,
    ) -> Option<LeaseId> {
        let mut then = Vec::new();
        let reply =
            (self.working(caller)).and_then(|working| self.take(&working, request, &mut then));
        let reply = reply.unwrap_or_else(OpReply::refused);
        let lease = match &reply {
            OpReply::Lease(accepted) => Some(LeaseId(accepted.lease)),
            _ => None,
        };
        actions.push(Action::Reply { op, reply });
        actions.append(&mut then);
        lease
    }

    /// `caller`, if it works: the agent in the work phase, a call while it runs. Else
    /// why the run takes no more ops of `caller`'s.
    pub(super) fn working(&self, caller: Caller) -> Result<Working, String> {
        match (&self.phase, caller) {
            (Phase::Abandoned, _) => {
                Err("the run has passed its hard end: make no more ops".to_owned())
            }
            (_, Caller::Job(job)) => match self.jobs.get(job) {
                Some(Job {
                    call,
                    timeout,
                    state: State::Running { started },
                }) => {
                    let body_end = started.saturating_add(*timeout);
                    let (role, end) = match *call {
                        JobOf::Function(function) => {
                            let function = self.workflow.job_function(function);
                            (
                                function.target.role(),
                                self.work_due(function.holder)
                                    .map_or(self.hard_end, |(due, _)| due)
                                    .min(body_end),
                            )
                        }
                        JobOf::Final => (self.workflow.final_call().target.role(), body_end),
                    };
                    Ok(Working::Job { job, role, end })
                }
                Some(Job {
                    state: State::Queued | State::Ending { .. } | State::Ended { .. },
                    ..
                })
                | None => Err("the call has ended: make no more ops".to_owned()),
            },
            (_, Caller::Agent(id)) => {
                let Some(work) = self.agents.get(&id) else {
                    return Err("this agent is outside the workflow: make no ops".to_owned());
                };
                if work.ended.is_some() || work.grace_end.is_some() {
                    Err("your work has ended: make no more ops".to_owned())
                } else {
                    Ok(Working::Agent {
                        id,
                        deadline: self.phase_due(),
                    })
                }
            }
        }
    }

    fn take(
        &mut self,
        working: &Working,
        request: &Request,
        then: &mut Vec<Action>,
    ) -> Result<OpReply<JobId>, String> {
        let caller = working.caller();
        match request {
            Request::Ops => Ok(OpReply::Ops(self.ops(working))),
            Request::Status { job } => self.own_job(caller, *job).map(OpReply::Status),
            Request::Call {
                function,
                payload,
                arguments,
            } => self.call(working, function, payload, arguments, then),
            Request::Session { grant, op } => self.session(working, grant, op.clone(), then),
        }
    }

    /// The reply to `op`, a function of the session named `grant`, by `working`, and the actions it
    /// takes.
    fn session(
        &mut self,
        working: &Working,
        grant: &Name,
        op: SessionOp,
        then: &mut Vec<Action>,
    ) -> Result<OpReply<JobId>, String> {
        let id = match self.held(working, grant)? {
            Held::Session(id) => id,
            held @ (Held::Job(..) | Held::Submission(..)) => {
                return Err(held.misnamed(grant, "a session"));
            }
        };
        let (caller, end) = (working.caller(), working.end());
        match op {
            SessionOp::Open { instance_seconds } => {
                let opened = self.lease_open((caller, id), end, instance_seconds, then);
                opened.map(OpReply::Lease)
            }
            SessionOp::Run {
                lease,
                container,
                argv,
                timeout_seconds,
            } => {
                let lease = (caller, id, lease);
                let ran = self.lease_run(lease, &container, end, argv, timeout_seconds, then);
                ran.map(OpReply::Lease)
            }
            SessionOp::Put {
                lease,
                container,
                tree,
                to,
                replace,
            } => {
                let direction = Direction::Put { tree, to, replace };
                let transfer = self.transfer((caller, id, lease), &container, direction, then);
                transfer.map(OpReply::Lease)
            }
            SessionOp::Get {
                lease,
                container,
                from,
                to,
            } => {
                let direction = Direction::Get { from, to };
                let transfer = self.transfer((caller, id, lease), &container, direction, then);
                transfer.map(OpReply::Lease)
            }
            SessionOp::Status { lease } => {
                let lease = self.own_lease((caller, id), lease)?;
                Ok(OpReply::LeaseStatus(self.lease_status(lease)))
            }
            SessionOp::Close { lease } => {
                let lease = self.own_lease((caller, id), lease)?;
                if self.leases[lease].close(self.now, leases::End::Closed) {
                    then.push(Action::CloseLease { lease });
                }
                Ok(OpReply::Lease(self.lease_reply(lease)))
            }
        }
    }

    // A lease that another caller holds is refused as one that doesn't exist.
    fn own_lease(
        &self,
        (caller, session): (Caller, SessionId),
        number: u64,
    ) -> Result<LeaseId, String> {
        let name = &self.workflow.session(session).name;
        let lease = self.leases.find(number);
        let lease =
            (lease.filter(|lease| self.leases[*lease].holder == caller)).ok_or_else(|| {
                format!("you have no lease {number}: name one that `{name}.open` returned")
            })?;
        let of = self.leases[lease].grant;
        if of != session {
            let of = &self.workflow.session(of).name;
            return Err(format!(
                "lease {number} is `{of}`'s, not `{name}`'s: call `{of}`'s functions for it"
            ));
        }
        Ok(lease)
    }

    /// Only this agent may learn that a job has a terminal status.
    pub fn completed_job_holder(&self, job: JobId) -> Option<AgentId> {
        let job = self.jobs.get(job)?;
        let JobOf::Function(function) = job.call else {
            return None;
        };
        let agent = self.workflow.job_function(function).holder;
        matches!(job.state, State::Ended { .. }).then_some(agent)
    }

    fn own_job(&self, caller: Caller, number: u64) -> Result<StatusReply<JobId>, String> {
        // The agent asks only about its calls to job functions: any job it didn't make is refused
        // as absent.
        let job = JobId(number);
        if let Some(found) = self.jobs.get(job)
            && let JobOf::Function(function) = found.call
            && caller == Caller::Agent(self.workflow.job_function(function).holder)
        {
            return Ok(self.status(job, found, function));
        }
        Err(format!(
            "you have no job {number}: ask about a job that one of your calls returned"
        ))
    }

    /// The time from now until `end`, as a reply gives the time left: in whole seconds rounded
    /// down, and 0 once it has passed.
    pub(super) fn seconds_left(&self, end: Duration) -> u64 {
        end.saturating_sub(self.now).as_secs()
    }

    pub(super) fn held(&self, working: &Working, name: &Name) -> Result<Held, String> {
        let role = working.role();
        let job = (self.workflow.job_functions_of(role))
            .find(|(_, function)| function.name == *name)
            .map(|(id, _)| Held::Job(id));
        let lease = (self.workflow.sessions())
            .find(|(_, grant)| grant.holder.role() == role && grant.name == *name)
            .map(|(id, _)| Held::Session(id));
        let held = job.or(lease).or_else(|| {
            let Working::Agent { id, .. } = working else {
                return None;
            };
            self.workflow
                .submissions_of(role)
                .find(|grant| grant.name == name)
                .map(|grant| Held::Submission(*id, grant.mode))
        });
        held.ok_or_else(|| format!("you hold no grant named `{name}`: call one that `ops` lists"))
    }

    /// Opens a lease of session `id` for `caller`, whose work ends at `end`, by which the lease's
    /// runner is to have started.
    fn lease_open(
        &mut self,
        (caller, id): (Caller, SessionId),
        end: Duration,
        instance_seconds: Option<NonZeroU64>,
        then: &mut Vec<Action>,
    ) -> Result<LeaseReply, String> {
        let grant = self.workflow.session(id);
        let (name, usage) = (&grant.name, self.leases.usage(id, caller, self.now));
        let most = grant.instance_seconds;
        if let Some(seconds) = instance_seconds
            && seconds > most
        {
            return Err(format!(
                "the time of {seconds} s is longer than `{name}` lets a lease last, {most} s: \
                 open it again as `sandboxctl call {name}.open --seconds {most}`"
            ));
        }
        let life = instance_seconds.map_or(grant.instance(), |seconds| {
            Duration::from_secs(seconds.get())
        });
        let instances = grant.instances;
        if usage.open >= instances.get() {
            let closing = match usage.closing {
                0 => String::new(),
                closing => format!(
                    ", {closing} of them `closing`, which holds its instance until its runner is \
                     gone"
                ),
            };
            return Err(format!(
                "`{name}` has {instances} leases open, as many as it allows at once{closing}: open \
                 another once `{name}.status` says one has ended"
            ));
        }
        if let Some(total) = grant.cumulative()
            && usage.used >= total
        {
            return Err(format!(
                "`{name}` has no time left of the {} s it allows: open no more leases of it",
                total.as_secs()
            ));
        }
        let lease = self.leases.open((caller, id), life, self.now);
        let instance = self.leases[lease].instance;
        then.push(Action::StartLease {
            lease,
            holder: caller,
            grant: id,
            instance,
            start_by: end,
            life,
        });
        Ok(self.lease_reply(lease))
    }

    /// Checks that lease `number` of `session` can take work in `container` now, and returns it
    /// with `container` as its runner holds it, and when the lease expires: the caller holds
    /// it, its runner holds `container`, is ready and runs nothing, and its session has commands
    /// left. `act` ends the advice in a refusal.
    fn idle_lease(
        &self,
        (caller, session, number): (Caller, SessionId, u64),
        container: &Container,
        act: &str,
    ) -> Result<(LeaseId, ContainerId, Duration), String> {
        let id = self.own_lease((caller, session), number)?;
        let held = self.held_container((session, number), container)?;
        let name = &self.workflow.session(session).name;
        let lease = &self.leases[id];
        let since = match lease.state {
            leases::State::Starting => {
                return Err(format!(
                    "lease {number} is still starting: {act} once `{name}.status` says it is ready"
                ));
            }
            leases::State::Ready { since } => since,
            leases::State::Closing { .. } | leases::State::Ended { .. } => {
                return Err(format!("lease {number} has ended: open another"));
            }
        };
        if let Some(running) = lease.running() {
            return Err(format!(
                "lease {number} runs {}, one at a time: {act} once `{name}.status` says it has \
                 ended",
                running.name()
            ));
        }
        let grant = self.workflow.session(lease.grant);
        let usage = self.leases.usage(lease.grant, caller, self.now);
        if let Some(commands) = grant.commands
            && usage.commands >= commands.get()
        {
            return Err(format!(
                "`{}` has no commands left of the {commands} it allows, a transfer counting as \
                 one: run and move no more",
                grant.name
            ));
        }
        let budget = grant.cumulative().map(|total| (total, usage));
        Ok((id, held, lease.ready_end(since, self.now, budget)))
    }

    // Kubernetes' API server refuses an exec in a container that its pod lacks, as this does:
    // https://github.com/kubernetes/kubernetes/blob/af46c47ce925f4c4ad5cc8d1fca46c7b77d13b38/pkg/registry/core/pod/strategy.go#L551-L574
    fn held_container(
        &self,
        (session, number): (SessionId, u64),
        container: &Container,
    ) -> Result<ContainerId, String> {
        let runner = self.workflow.runner(self.workflow.session(session).runner);
        let held = match container {
            Container::Main => Some(ContainerId::Main),
            Container::Companion(name) => (runner.companions())
                .find(|(_, companion)| companion.name == *name)
                .map(|(id, _)| ContainerId::Companion(id)),
        };
        if let Some(held) = held {
            return Ok(held);
        }
        let names: Vec<String> = (runner.companions())
            .map(|(_, companion)| format!("`{}`", companion.name))
            .collect();
        let instead = match names.split_last() {
            None => format!(
                "name `{}`, the one container that it holds",
                Container::Main
            ),
            Some((last, [])) => format!("name `{}` or its companion {last}", Container::Main),
            Some((last, rest)) => format!(
                "name `{}` or one of its companions, {} or {last}",
                Container::Main,
                rest.join(", ")
            ),
        };
        Err(format!(
            "lease {number} holds no container `{container}`: {instead}"
        ))
    }

    fn transfer(
        &mut self,
        (caller, session, number): (Caller, SessionId, u64),
        container: &Container,
        direction: Direction,
        then: &mut Vec<Action>,
    ) -> Result<LeaseReply, String> {
        let act = match direction {
            Direction::Put { .. } => "put a tree",
            Direction::Get { .. } => "get a tree",
        };
        let (id, held, _) = self.idle_lease((caller, session, number), container, act)?;
        let work = |number| Work::Transfer {
            number,
            ended: None,
        };
        let transfer = self.leases[id].accept(work, self.now);
        then.push(Action::Transfer {
            lease: id,
            holder: caller,
            transfer,
            container: held,
            direction,
            max_bytes: self.workflow.session(self.leases[id].grant).transfer_bytes,
        });
        Ok(self.lease_reply(id))
    }

    fn lease_run(
        &mut self,
        (caller, session, number): (Caller, SessionId, u64),
        container: &Container,
        work_end: Duration,
        argv: Argv,
        timeout_seconds: Option<NonZeroU64>,
        then: &mut Vec<Action>,
    ) -> Result<LeaseReply, String> {
        let act = "run a command";
        let (id, held, lease_end) = self.idle_lease((caller, session, number), container, act)?;
        let timeout = timeout_seconds.map(|seconds| Duration::from_secs(seconds.get()));
        // The lease ends by its own time, and by its holder's work's end.
        let end = lease_end.min(work_end);
        let left = self.seconds_left(end);
        if let Some(timeout) = timeout_seconds
            && timeout.get() > left
        {
            let name = &self.workflow.session(session).name;
            let rerun = rerun((name, number), container, NonZeroU64::new(left), &argv);
            return Err(format!(
                "the timeout of {timeout} s is longer than lease {number} has left, {left} s: \
                 run it again as `{rerun}`"
            ));
        }
        let work = |number| Work::Command {
            number,
            ended: None,
        };
        let command = self.leases[id].accept(work, self.now);
        then.push(Action::RunCommand {
            lease: id,
            command,
            container: held,
            argv,
            timeout,
        });
        Ok(self.lease_reply(id))
    }

    fn ops(&self, working: &Working) -> OpsReply {
        let (caller, role, end) = (working.caller(), working.role(), working.end());
        self.workflow
            .ops(role, self.seconds_left(end), |id, grant| {
                self.grant_remaining((id, caller), grant.instance())
            })
    }

    fn status(&self, id: JobId, job: &Job, function: JobFunctionId) -> StatusReply<JobId> {
        let state = match &job.state {
            State::Queued => JobState::Queued,
            State::Running { .. } | State::Ending { .. } => JobState::Running,
            // Its caller hears the end as it comes, while its sandboxes are destroyed.
            State::Ended {
                outcome: Ok(()),
                model_requests_over_budget,
                ..
            } => JobState::Completed {
                returned: id,
                model_requests_over_budget: *model_requests_over_budget,
            },
            State::Ended {
                outcome: Err(failure),
                model_requests_over_budget,
                ..
            } => JobState::Errored {
                failure: failure.reply(),
                model_requests_over_budget: *model_requests_over_budget,
            },
        };
        StatusReply {
            job: id.0,
            state,
            remaining: self.remaining(function),
        }
    }

    fn lease_reply(&self, id: LeaseId) -> LeaseReply {
        LeaseReply {
            lease: id.0,
            remaining: self.lease_remaining(id),
        }
    }

    /// Only the job holding the lease can take the current event's receipt.
    /// The next event replaces an unclaimed receipt.
    pub fn take_receipt(&mut self, job: JobId, lease: LeaseId) -> Option<LeaseStatusReply> {
        if self.receipt != Some(lease) || self.leases[lease].holder != Caller::Job(job) {
            return None;
        }
        self.receipt = None;
        Some(self.lease_status(lease))
    }

    fn lease_status(&self, id: LeaseId) -> LeaseStatusReply {
        let lease = &self.leases[id];
        let (state, failure) = match &lease.state {
            leases::State::Starting => (LeaseState::Starting, None),
            leases::State::Ready { .. } if lease.running().is_some() => (LeaseState::Running, None),
            leases::State::Ready { .. } => (LeaseState::Ready, None),
            leases::State::Closing { .. } => (LeaseState::Closing, None),
            leases::State::Ended { end, .. } => match end {
                leases::End::Closed => (LeaseState::Closed, None),
                leases::End::Expired => (LeaseState::Expired, None),
                leases::End::Failed(reason) => (LeaseState::Failed, Some(cut(reason))),
            },
        };
        let last = lease.last.as_ref().map(|work| match work {
            Work::Command { number, ended } => {
                let (end, stdout, stderr) = match ended {
                    Some((end, stdout, stderr)) => (Some(*end), stdout.clone(), stderr.clone()),
                    None => (None, String::new(), String::new()),
                };
                Last::Command(CommandStatus {
                    command: *number,
                    end,
                    stdout,
                    stderr,
                })
            }
            Work::Transfer { number, ended } => Last::Transfer(TransferStatus {
                transfer: *number,
                end: ended.as_ref().map(|end| match end {
                    TransferEnd::Moved { entries, bytes } => TransferEnd::Moved {
                        entries: *entries,
                        bytes: *bytes,
                    },
                    TransferEnd::Failed(reason) => TransferEnd::Failed(cut(reason)),
                }),
            }),
        });
        let (busy, idle) = lease.busy_idle(self.now);
        LeaseStatusReply {
            lease: id.0,
            state,
            elapsed_seconds: self.now.saturating_sub(lease.opened).as_secs(),
            busy_seconds: busy.as_secs(),
            idle_seconds: idle.as_secs(),
            failure,
            last,
            remaining: self.lease_remaining(id),
        }
    }

    fn lease_remaining(&self, id: LeaseId) -> LeaseRemaining {
        let lease = &self.leases[id];
        let own = match lease.state {
            // A lease's life counts from when its runner is ready.
            leases::State::Starting => lease.life,
            leases::State::Ready { since } => {
                (lease.life).saturating_sub(self.now.saturating_sub(since))
            }
            leases::State::Closing { .. } | leases::State::Ended { .. } => Duration::ZERO,
        };
        self.grant_remaining((lease.grant, lease.holder), own)
    }

    /// What grant `id` has left of its limits for `holder`, with `own` as a lease's own time left.
    fn grant_remaining(&self, (id, holder): (SessionId, Caller), own: Duration) -> LeaseRemaining {
        let grant = self.workflow.session(id);
        let usage = self.leases.usage(id, holder, self.now);
        let cumulative = grant.cumulative();
        LeaseRemaining {
            instances: grant.instances.get().saturating_sub(usage.open),
            instance_seconds: own.as_secs(),
            cumulative_seconds: cumulative.map(|total| total.saturating_sub(usage.used).as_secs()),
            commands: (grant.commands)
                .map(|commands| commands.get().saturating_sub(usage.commands)),
        }
    }
}

impl Held {
    pub(super) fn misnamed(&self, name: &Name, kind: &str) -> String {
        let (is, instead) = match self {
            Self::Job(..) => ("a job function", "call it".to_owned()),
            Self::Submission(..) => ("a submission grant", "call it".to_owned()),
            Self::Session(_) => (
                "a session",
                format!("call its functions, as `{name}.open`,"),
            ),
        };
        format!("`{name}` is {is}, not {kind}: {instead} instead")
    }
}

// A runner's failure, as a lease's status gives it: the start of `text`, of at most
// `REASON_BYTES`.
fn cut(text: &str) -> String {
    let mut end = REASON_BYTES.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// A refusal offers this line to be pasted back, so each word is quoted for a POSIX shell.
fn rerun(
    (session, lease): (&Name, u64),
    container: &Container,
    timeout: Option<NonZeroU64>,
    argv: &Argv,
) -> String {
    let quoted = |arg: &str| {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&byte);
        if !arg.is_empty() && arg.bytes().all(plain) {
            arg.to_owned()
        } else {
            format!("'{}'", arg.replace('\'', r"'\''"))
        }
    };
    // `sandboxctl` takes the companion's name, a DNS label, which needs no quotes.
    let container = match container {
        Container::Main => String::new(),
        Container::Companion(name) => format!(" --container {name}"),
    };
    let timeout = timeout.map_or(String::new(), |seconds| format!(" --timeout {seconds}"));
    let words = core::iter::once(argv.program()).chain(argv.args().iter().map(String::as_str));
    let words: Vec<String> = words.map(quoted).collect();
    format!(
        "sandboxctl call {session}.run {lease}{container}{timeout} -- {}",
        words.join(" ")
    )
}
