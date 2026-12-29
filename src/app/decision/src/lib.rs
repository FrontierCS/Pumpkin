//! The driver supplies events and elapsed time. The same sequence always produces the same
//! actions, so a run's decisions can be replayed without a clock or I/O.

#![no_std]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::time::Duration;

use placement::Placed;
use schema::ir::{AbsolutePath, ArgumentValue, Argv, Name, Sha256Digest};
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{
    CommandEnd, LeaseStatusReply, OpReply, Remaining, SessionOp, TransferEnd,
};
use schema::workflow::{AgentId, ContainerId, JobFunctionId, JobOf, SessionId, TargetId, Workflow};

mod call;
mod jobs;
mod leases;
mod ops;
mod result;
mod work;

pub use jobs::Failure;
pub use result::CallResult;
use work::AgentWork;

/// The runtime's number for an op it took from a session, which the op's reply names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpId(pub u64);

/// A call's job: a job function's, or the final call's. The core numbers jobs from 0, in the order
/// it starts them, and callers ask about their jobs by these numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

/// The core numbers leases from 0, in the order it opens them, whoever holds them, and callers
/// ask about their leases by these numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(pub u64);

/// Who made an op, whose grants it may use, and who holds the leases it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Caller {
    /// The agent whose sandbox issued the request.
    Agent(AgentId),
    /// A call, from its target's sandbox, while the call's body runs.
    Job(JobId),
}

/// A payload the runtime holds, named by its digest.
///
/// The core decides on its size and passes the reference on, never the bytes, so the bytes
/// need be stored only once the core accepts the call that carries them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadRef {
    pub size: u64,
    pub digest: Sha256Digest,
}

/// What an op asks, as its caller sent it: the gateway's `Op`, with the payload named by its
/// digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// See [`OpCall::Ops`](schema::sandbox::op::OpCall::Ops).
    Ops,
    /// Calls a job function or an output grant.
    Call {
        function: Name,
        payload: PayloadRef,
        arguments: BTreeMap<Name, String>,
    },
    /// See [`OpCall::Status`](schema::sandbox::op::OpCall::Status).
    Status { job: u64 },
    /// See [`OpCall::Session`](schema::sandbox::op::OpCall::Session).
    Session { grant: Name, op: SessionOp },
}

/// What the runtime observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The work commands have been released. Their common deadline counts from this report,
    /// capped at the longest agent startup plus the work duration.
    WorkStarted,
    AgentExited {
        agent: AgentId,
        status: ExitStatus,
    },
    /// The agent's sandbox or command could not start, or its session ended.
    AgentFailed {
        agent: AgentId,
        reason: String,
    },
    /// The agent's teardown has completed, including collection and destruction.
    AgentTornDown {
        agent: AgentId,
    },
    /// The work target lost its sandbox or could not stop a command. Refuse further calls.
    SharedFailed {
        target: TargetId,
        reason: String,
    },
    /// The work target's sandbox is deleted, if its provider identified one.
    SharedTornDown {
        target: TargetId,
    },
    /// `caller`'s sandbox made an op. The core answers it with an [`Action::Reply`] naming `op`.
    OpArrived {
        op: OpId,
        caller: Caller,
        request: Request,
    },
    /// A call has started its body on its target.
    CallStarted {
        job: JobId,
    },
    /// A call reached its timeout, and the runtime stops it.
    CallTimedOut {
        job: JobId,
    },
    /// A call's body returned, as [`CallResult::returned_by`] takes its return, and what its target
    /// held has been collected. `model_requests_over_budget` is how many of the target's model
    /// requests the route barred for a spent model budget, if any.
    CallReturned {
        job: JobId,
        result: CallResult,
        model_requests_over_budget: Option<NonZeroU64>,
    },
    /// A call failed, or was stopped as [`Action::StopCall`] asked;
    /// `model_requests_over_budget` as for [`Event::CallReturned`].
    CallFailed {
        job: JobId,
        reason: String,
        model_requests_over_budget: Option<NonZeroU64>,
    },
    /// A call whose end has been reported holds no sandbox: its fresh target, if one was created,
    /// has been destroyed. It comes only after [`Event::CallReturned`] or [`Event::CallFailed`].
    CallTornDown {
        job: JobId,
    },
    /// A lease's runner has started, and runs the commands it is given from now.
    LeaseReady {
        lease: LeaseId,
    },
    /// A command of a lease's, its `command`th, has ended, and what it wrote has been collected:
    /// the ends of its standard output and error, of at most
    /// [`OUTPUT_TAIL_BYTES`](schema::sandbox::op::OUTPUT_TAIL_BYTES) each, as JSON writes them.
    CommandEnded {
        lease: LeaseId,
        command: u64,
        end: CommandEnd,
        stdout: String,
        stderr: String,
    },
    /// A transfer of a lease's, its `transfer`th command or transfer, has ended, as `end` says,
    /// and what the host held of it is gone.
    TransferEnded {
        lease: LeaseId,
        transfer: u64,
        end: TransferEnd,
    },
    /// A lease that [`Action::CloseLease`] closed has ended: its runner has been destroyed.
    LeaseEnded {
        lease: LeaseId,
    },
    /// A lease's runner failed to start, or failed as it ran, and has been destroyed.
    LeaseFailed {
        lease: LeaseId,
        reason: String,
    },
    /// Time passed.
    Tick,
}

/// What the core asks the runtime to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Starts the `work_phase` targets and agents. Releasing the agents' commands produces
    /// [`Event::WorkStarted`]. Each agent reports its own exit or failure.
    StartAgents,
    /// Answers op `op`.
    Reply { op: OpId, reply: OpReply },
    /// Runs the final body on a fresh sandbox of its target with the agents' outputs.
    /// Its timeout and the runtime's reports are as for [`Action::StartCall`].
    StartFinalCall {
        job: JobId,
        /// One entry for each agent in declaration order, including those that saved nothing.
        selections: Vec<(AgentId, Option<PayloadRef>)>,
        timeout: Duration,
    },
    /// Runs a call of job function `function`: a fresh sandbox of the function's target, and the
    /// function's body on it with `payload` and its caller's `arguments`, whose every step on the
    /// target is to be done within `timeout` of the body's start: the call is cut short at the
    /// body's first step past it, or as it passes while a command runs, and when the core stops
    /// it. The runtime reports [`Event::CallStarted`] when the body starts,
    /// [`Event::CallTimedOut`] if its timeout passes, [`Event::CallReturned`], or
    /// [`Event::CallFailed`] at any point, and last [`Event::CallTornDown`], once the target is
    /// gone.
    StartCall {
        job: JobId,
        function: JobFunctionId,
        payload: PayloadRef,
        arguments: BTreeMap<Name, ArgumentValue>,
        timeout: Duration,
    },
    /// Stops a call wherever it is, and destroys its fresh target; a shared target outlives it. Its
    /// reports follow as usual.
    StopCall { job: JobId },
    /// Opens lease `lease` of grant `grant` for `holder`: starts a fresh sandbox of the grant's
    /// runner. The instance number is local to this holder and grant. The runtime
    /// reports [`Event::LeaseReady`] once it has started, then each command's end as
    /// [`Event::CommandEnded`], and last [`Event::LeaseEnded`] once [`Action::CloseLease`] closes
    /// it, or [`Event::LeaseFailed`] at any point, once the lease's sandbox is gone.
    ///
    /// Its runner is to have started by `start_by`, a time since the run started: its holder's
    /// work end, past which nothing could use it. Else the start is given up, and the lease
    /// fails. The core closes it once `life` has passed since [`Event::LeaseReady`], or sooner.
    StartLease {
        lease: LeaseId,
        holder: Caller,
        grant: SessionId,
        instance: u32,
        start_by: Duration,
        life: Duration,
    },
    /// Runs `argv` as lease `lease`'s `command`th command, in `container` of its runner, killing
    /// it once it has run for `timeout`, from its start, if given; without one, it runs until the
    /// lease is closed.
    RunCommand {
        lease: LeaseId,
        command: u64,
        /// One that the lease's runner holds.
        container: ContainerId,
        argv: Argv,
        timeout: Option<Duration>,
    },
    /// Copies a tree between the sandbox of the lease's holder, `holder`, and `container` of lease
    /// `lease`'s runner, as `direction` says, as the lease's `transfer`th command or transfer,
    /// failing once its files hold more than `max_bytes`. The runtime reports
    /// [`Event::TransferEnded`] once it has ended, which [`Action::CloseLease`] makes come early,
    /// cut short.
    Transfer {
        lease: LeaseId,
        holder: Caller,
        transfer: u64,
        /// One that the lease's runner holds.
        container: ContainerId,
        direction: Direction,
        max_bytes: NonZeroU64,
    },
    /// Closes lease `lease` wherever it is, and destroys its sandbox with whatever runs in it.
    CloseLease { lease: LeaseId },
    /// Freezes this agent's sandbox, collects its files and destroys it. The runtime
    /// reports [`Event::AgentTornDown`] once teardown completes, including a failed start.
    TearDownAgent { agent: AgentId },
    /// Stop and delete the shared sandbox after all work calls have drained.
    TearDownShared { target: TargetId },
    /// Ends the run with its outcome. After it, the core only refuses the ops that still
    /// arrive.
    Finish { outcome: Outcome },
    /// Ends the run without an outcome, since it was still going at its hard end
    /// ([`Core::hard_end`]), and stops whatever of it still runs. As after [`Action::Finish`], the
    /// core then only refuses the ops that still arrive.
    Abandon,
}

/// Which way a transfer copies a tree, and between which paths: the tree's root becomes `to`,
/// which must not exist, unless a put is to `replace` it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Direction {
    /// From the holder's `tree` to the runner's `to`, whatever is there removed first if
    /// `replace`.
    Put {
        tree: AbsolutePath,
        to: AbsolutePath,
        replace: bool,
    },
    /// From the runner's `from` to the holder's `to`.
    Get {
        from: AbsolutePath,
        to: AbsolutePath,
    },
}

/// Why an agent stopped working.
///
/// Of the deadline and the end of the grace after a finalize, the first to pass names the end,
/// however late the runtime observed it, and the deadline if they pass together; the agent's
/// exit or failure names it only if observed before then ([`Core::handle`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkEnd {
    /// The common work deadline passed, counted from the release of the commands
    /// ([`Event::WorkStarted`]).
    Deadline,
    /// A call ended the agent's work, and the agent was still running when the grace after it ran
    /// out ([`finalize_grace`](schema::workflow::Agent::finalize_grace)). An agent that exits
    /// within it ends its work with [`AgentExited`](Self::AgentExited), and its output
    /// is still the locked one.
    Finalized,
    AgentExited(ExitStatus),
    AgentFailed(String),
}

/// The agent's last saved output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentOutput {
    pub payload: PayloadRef,
    /// Whether the agent marked it as its final one.
    pub finalized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentOutcome {
    pub agent: AgentId,
    pub work_end: WorkEnd,
    pub output: Option<AgentOutput>,
    /// The runtime records a model route failure here after its in-flight requests have ended.
    pub route_failure: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// One entry for every agent, in declaration order.
    pub agents: Vec<AgentOutcome>,
    pub result: Result<CallResult, Failure>,
}

struct Deadlines {
    work: Duration,
    teardown_due: Duration,
    final_start_due: Duration,
    hard_end: Duration,
}

pub fn hard_end(placed: &Placed) -> Duration {
    deadlines(placed).hard_end
}

fn deadlines(placed: &Placed) -> Deadlines {
    let workflow = placed.workflow();
    let startup = workflow
        .agents()
        .map(|agent| placed.startup(agent.id.role()))
        .chain(workflow.work_targets().map(|id| placed.startup(id.role())))
        .max()
        .unwrap_or_default();
    let grace = workflow
        .agents()
        .map(|agent| agent.finalize_grace)
        .max()
        .unwrap_or_default();
    let final_call = workflow.final_call();
    let work = startup.saturating_add(workflow.work_deadline());
    let teardown_due = work.saturating_add(grace).saturating_add(startup);
    let final_start_due = teardown_due.saturating_add(placed.startup(final_call.target.role()));
    let hard_end = final_start_due.saturating_add(final_call.timeout);
    Deadlines {
        work,
        teardown_due,
        final_start_due,
        hard_end,
    }
}

/// Feed each event to [`Core::handle`] and perform the returned actions in order.
///
/// All times are relative to the start of the run. When there is no other event, send
/// [`Event::Tick`] at [`Core::tick_due`] so deadlines still take effect.
#[derive(Debug)]
pub struct Core<'w>(Run<'w>);

impl<'w> Core<'w> {
    /// Starts the run at time 0 and returns its first actions. Its hard end is [`Core::hard_end`].
    pub fn start(placed: &'w Placed) -> (Self, Vec<Action>) {
        let workflow = placed.workflow();
        let deadlines = deadlines(placed);
        let run = Run {
            workflow,
            now: Duration::ZERO,
            teardown_due: deadlines.teardown_due,
            final_start_due: deadlines.final_start_due,
            hard_end: deadlines.hard_end,
            phase: Phase::Work {
                deadline: deadlines.work,
            },
            agents: workflow
                .agents()
                .map(|agent| (agent.id, AgentWork::default()))
                .collect(),
            shared: workflow
                .work_targets()
                .map(|id| (id, Availability::Available))
                .collect(),
            jobs: jobs::Jobs::default(),
            leases: leases::Leases::default(),
        };
        (Self(run), vec![Action::StartAgents])
    }

    /// Deadlines take effect before the event at the same instant. A late report
    /// retains its observation time but cannot move the clock back.
    pub fn handle(&mut self, at: Duration, event: Event) -> Vec<Action> {
        let run = &mut self.0;
        run.now = run.now.max(at);
        let mut actions = Vec::new();
        if run.now >= run.hard_end {
            run.abandon(&mut actions);
        }
        run.end_due_work(&mut actions);
        run.expire_leases(&mut actions);
        run.apply(at, event, &mut actions);
        run.advance(&mut actions);
        actions
    }

    /// Latest end of work sandbox collection, measured from the start of the run.
    pub fn teardown_due(&self) -> Duration {
        self.0.teardown_due
    }

    /// Latest start of the final body, measured from the start of the run.
    pub fn final_start_due(&self) -> Duration {
        self.0.final_start_due
    }

    /// The deadline for abandoning an unfinished run, including its final call.
    pub fn hard_end(&self) -> Duration {
        self.0.hard_end
    }

    pub fn tick_due(&self) -> Duration {
        let phase = self
            .0
            .agents
            .keys()
            .map(|id| self.0.agent_due(*id))
            .min()
            .unwrap_or(self.0.hard_end);
        self.0.leases_due().map_or(phase, |lease| phase.min(lease))
    }

    /// Whether `agent` has locked its output, even if it saved none, and even once it is torn down.
    pub fn output_locked(&self, agent: AgentId) -> bool {
        self.0
            .agents
            .get(&agent)
            .is_some_and(|work| work.grace_end.is_some())
    }

    /// The common work deadline, or the hard end after the work phase.
    pub fn phase_due(&self) -> Duration {
        self.0.phase_due()
    }

    /// The earlier of this agent's grace and the common work deadline, or the hard end
    /// once its work has ended.
    pub fn agent_due(&self, agent: AgentId) -> Duration {
        self.0.agent_due(agent)
    }

    /// Agents may still use their model during the grace period after finalizing.
    /// A job may use it only while its body can issue operations.
    pub fn model_requests_allowed(&self, caller: Caller, at: Duration) -> bool {
        match caller {
            // A harness asks its model after each command, the finalize's too, and fails its turn
            // if refused; the locked output keeps any answer off the result.
            Caller::Agent(agent) => self.0.work_due(agent).is_some_and(|(end, _)| at < end),
            Caller::Job(job) => self.0.job_working_at(job, at),
        }
    }

    /// The recorded state of an admitted lease, available only to its holder.
    pub fn held_lease(&self, holder: Caller, lease: LeaseId) -> Option<LeaseStatusReply> {
        self.0.held_lease(holder, lease)
    }
}

#[derive(Debug)]
struct Run<'w> {
    workflow: &'w Workflow,
    /// The latest time an event was observed, since the run started.
    now: Duration,
    teardown_due: Duration,
    final_start_due: Duration,
    hard_end: Duration,
    phase: Phase,
    agents: BTreeMap<AgentId, AgentWork>,
    shared: BTreeMap<TargetId, Availability>,
    jobs: jobs::Jobs,
    leases: leases::Leases,
}

#[derive(Debug, PartialEq, Eq)]
enum Availability {
    Available,
    Failed,
    Stopping,
}

#[derive(Debug)]
enum Phase {
    Work { deadline: Duration },
    Final { job: JobId },
    Finished,
    Abandoned,
}

impl Run<'_> {
    fn apply(&mut self, at: Duration, event: Event, actions: &mut Vec<Action>) {
        match event {
            Event::Tick => {}
            Event::WorkStarted => self.start_work(),
            Event::SharedFailed { target, .. } => self.fail_shared(target, actions),
            Event::SharedTornDown { target } => {
                if self.shared.get(&target) == Some(&Availability::Stopping) {
                    self.shared.remove(&target);
                }
            }
            Event::AgentTornDown { agent } => self.agent_torn_down(agent),
            Event::AgentExited { agent, status } => {
                self.end_work(agent, WorkEnd::AgentExited(status), actions);
            }
            Event::AgentFailed { agent, reason } => {
                self.end_work(agent, WorkEnd::AgentFailed(reason), actions);
            }
            Event::OpArrived {
                op,
                caller,
                request,
            } => self.op(op, caller, request, actions),
            Event::CallStarted { job } => self.on_job(job, |state| state.started(at), actions),
            Event::CallTimedOut { job } => {
                self.on_job(job, |state| state.ended(at, jobs::End::TimedOut), actions);
            }
            Event::CallFailed {
                job,
                reason,
                model_requests_over_budget: over,
            } => {
                let result = Err(Failure::Error(reason));
                self.on_job(job, |state| state.report(at, result, over), actions);
            }
            Event::CallReturned {
                job,
                result,
                model_requests_over_budget: over,
            } => {
                let result = Ok(result);
                self.on_job(job, |state| state.report(at, result, over), actions);
            }
            Event::CallTornDown { job } => self.on_job(job, jobs::State::torn_down, actions),
            Event::LeaseReady { lease } => self.on_lease(lease, |held| held.state.ready(at)),
            Event::CommandEnded {
                lease,
                command,
                end,
                stdout,
                stderr,
            } => self.on_lease(lease, |held| {
                held.command_ended(command, (end, stdout, stderr), at);
            }),
            Event::TransferEnded {
                lease,
                transfer,
                end,
            } => self.on_lease(lease, |held| held.transfer_ended(transfer, end, at)),
            Event::LeaseEnded { lease } => {
                self.on_lease(lease, |held| held.report(at, leases::End::Closed));
            }
            Event::LeaseFailed { lease, reason } => {
                let end = leases::End::Failed(reason);
                self.on_lease(lease, |held| held.report(at, end));
            }
        }
    }

    fn fail_shared(&mut self, target: TargetId, actions: &mut Vec<Action>) {
        if let Some(state @ Availability::Available) = self.shared.get_mut(&target) {
            *state = Availability::Failed;
            if let Some(job) = self.jobs.active_on(self.workflow, target) {
                actions.push(Action::StopCall { job });
            }
        }
    }

    fn phase_due(&self) -> Duration {
        match self.phase {
            Phase::Work { deadline } => deadline,
            Phase::Final { .. } | Phase::Finished | Phase::Abandoned => self.hard_end,
        }
    }

    fn agent_due(&self, agent: AgentId) -> Duration {
        self.work_due(agent).map_or(self.hard_end, |(end, _)| end)
    }

    fn remaining(&self, id: JobFunctionId) -> Remaining {
        let function = self.workflow.job_function(id);
        let usage = self.jobs.usage(JobOf::Function(id));
        Remaining {
            calls: (function.calls).map(|calls| calls.get().saturating_sub(usage.calls)),
            seconds: (function.cumulative())
                .map(|total| total.saturating_sub(usage.used).as_secs()),
        }
    }

    fn abandon(&mut self, actions: &mut Vec<Action>) {
        match self.phase {
            Phase::Work { .. } | Phase::Final { .. } => {}
            Phase::Finished | Phase::Abandoned => return,
        }
        self.phase = Phase::Abandoned;
        // Abandon stops every call and work target. A late `SharedFailed` has no call left to stop.
        self.shared.clear();
        // Abandon stops every runner. A later expiry or job report has no lease left to close.
        drop(self.leases.close_where(self.now, |_| true));
        actions.push(Action::Abandon);
    }

    fn on_job(
        &mut self,
        job: JobId,
        apply: impl FnOnce(&mut jobs::State),
        actions: &mut Vec<Action>,
    ) {
        let Some(state) = self.jobs.state_mut(job) else {
            return;
        };
        apply(state);
        match state {
            jobs::State::Queued | jobs::State::Running { .. } => {}
            jobs::State::Ending { .. } | jobs::State::Ended { .. } => {
                let closed =
                    (self.leases).close_where(self.now, |lease| lease.holder == Caller::Job(job));
                actions.extend(closed.into_iter().map(|lease| Action::CloseLease { lease }));
            }
        }
    }
}
