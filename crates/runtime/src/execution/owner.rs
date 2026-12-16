use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, OpId, Outcome, PayloadRef};
use schema::ir::{ArgumentValue, Container, Name};
use schema::sandbox::op::OpReply;
use schema::workflow::{AgentId, ContainerId, JobFunctionId, Workflow};
use worker::Context;

use super::cleanup::Sweep;
use super::shared::Drain;
use super::{
    Asked, Call, Collector, Incoming, Io, Journal, Owner, Ready, Reply, Session, Shutdown, Slot,
    Stage, Stopped, Target, Verdict, Which, Work,
};
use crate::log::{Encoder, Failure, Storage};
use crate::op::Question;
use crate::record::Payload;
use crate::record::replace::Publication;
use crate::scoped;

struct Effects {
    actions: Vec<Action>,
    receipt: Option<Receipt>,
}

impl Effects {
    fn stops(&self, slot: &Slot<'_>) -> bool {
        self.actions.iter().any(|action| match action {
            Action::TearDownAgent { agent } => {
                matches!(slot.which, Which::Agent(id) if id == *agent)
            }
            Action::StopCall { job } => {
                matches!(&slot.stage, Stage::Running(call) if call.job == *job)
            }
            Action::CloseLease { lease } => {
                matches!(slot.which, Which::Lease(id, ..) if id == *lease)
            }
            _ => false,
        })
    }
}

enum Receipt {
    Reply(OpId, Asked),
    Lease(scoped::Receipt),
    Job(AgentId, JobId),
}

struct Decision {
    at: Duration,
    event: Event,
    effects: Effects,
}

impl Decision {
    fn record(
        &mut self,
        log: &mut impl Journal,
        workflow: &Workflow,
        results: &super::Results,
    ) -> Result<Option<Payload>, String> {
        let Effects { actions, receipt } = &mut self.effects;
        let mut accepted = None;
        if let Some(Receipt::Reply(_, Asked::Channel(_, _, Question::Call(bytes)))) = receipt {
            let bytes = std::mem::take(bytes);
            if let Event::OpArrived {
                caller: Caller::Agent(_),
                request: decision::Request::Call { payload, .. },
                ..
            } = &self.event
                && actions.iter().any(|action| {
                    matches!(
                        action,
                        Action::Reply {
                            reply: OpReply::Call(_),
                            ..
                        }
                    )
                })
            {
                accepted = Some(Payload {
                    bytes,
                    reference: payload.clone(),
                });
            }
        }
        log.encoder().event(
            workflow,
            self.at,
            &self.event,
            results,
            actions,
            receipt.is_some(),
        )?;
        log.observe(self.at, &self.event, actions);
        Ok(accepted)
    }
}

pub(super) enum Phase {
    Run(Box<Turns>),
    Shutdown(Result<(), Stopped>),
    Drain(Drain),
    FinishCaptures(Result<(), Stopped>),
    Sweep {
        completed: Result<(), Stopped>,
        sweep: Sweep,
    },
}

impl Phase {
    pub(super) fn new(actions: Vec<Action>) -> Self {
        Self::Run(Box::new(Turns::new(actions)))
    }

    pub(super) fn advance(
        self,
        owner: &mut Owner<'_>,
        record: &mut impl Journal,
        io: &mut dyn Shutdown,
    ) -> ControlFlow<Result<(), Stopped>, Self> {
        let shutdown = match self {
            Self::Run(mut turns) => {
                let completed = match owner.turn(io, record, &mut turns) {
                    Ok(ControlFlow::Continue(())) => {
                        return ControlFlow::Continue(Self::Run(turns));
                    }
                    Ok(ControlFlow::Break(())) => Ok(()),
                    Err(why) => Err(why),
                };
                return ControlFlow::Continue(Self::Shutdown(completed));
            }
            Self::Shutdown(completed) => owner.shutdown(io, completed),
            Self::Drain(drain) => owner.drain(io, drain),
            Self::FinishCaptures(completed) => {
                return if owner.routing.finish_captures(io, &mut owner.entries) {
                    ControlFlow::Break(completed)
                } else {
                    ControlFlow::Continue(Self::FinishCaptures(completed))
                };
            }
            Self::Sweep { completed, sweep } => {
                return match sweep.advance(io) {
                    ControlFlow::Continue(sweep) => {
                        ControlFlow::Continue(Self::Sweep { completed, sweep })
                    }
                    ControlFlow::Break(done) => {
                        let result = crate::failed_also(completed, done);
                        if owner.routing.captures_idle() {
                            ControlFlow::Break(result)
                        } else {
                            ControlFlow::Continue(Self::FinishCaptures(result))
                        }
                    }
                };
            }
        };
        ControlFlow::Continue(match shutdown {
            ControlFlow::Continue(drain) => Self::Drain(drain),
            ControlFlow::Break(completed) => Self::Sweep {
                completed,
                // Verification owns every remaining work allocation. Drain it
                // under its original deadlines, even if it already failed.
                sweep: if matches!(owner.verdict, Verdict::Verifying(_)) {
                    Sweep::Verify {
                        drained: Ok(()),
                        cleanup: Ok(()),
                    }
                } else {
                    Sweep::Drain(Ok(()))
                },
            },
        })
    }
}

pub(super) struct Turns {
    pending: Option<Effects>,
    appending: bool,
    refused: Vec<(Caller, gateway::RefusedOp)>,
    ends: Vec<(u64, u32)>,
    batch: Vec<Ready>,
    due: Vec<u64>,
    held_starts: Vec<u64>,
}

impl Turns {
    fn new(actions: Vec<Action>) -> Self {
        Self {
            pending: Some(Effects {
                actions,
                receipt: None,
            }),
            appending: false,
            refused: Vec::new(),
            ends: Vec::new(),
            batch: Vec::new(),
            due: Vec::new(),
            held_starts: Vec::new(),
        }
    }
}

impl<'w> Owner<'w> {
    fn turn(
        &mut self,
        io: &mut dyn Io,
        log: &mut impl Journal,
        turns: &mut Turns,
    ) -> Result<ControlFlow<()>, Stopped> {
        let Turns {
            pending,
            appending,
            refused,
            ends,
            batch,
            due,
            held_starts,
        } = turns;
        let now = io.now();
        if now < self.core.hard_end() {
            self.advance_models(io, now, due)?;
        } else {
            self.abandon_models(io, None, route::Cut::Deadline)?;
        }
        if !*appending && let Some(effects) = pending.take() {
            self.deliver(io, effects)?;
            for id in held_starts.drain(..) {
                if let Some(slot) = self.slots.get_mut(&id)
                    && !matches!(slot.stage, Stage::Deleting | Stage::AwaitingPublication)
                {
                    slot.session.hold_start(false);
                    slot.interest(io, id)?;
                }
            }
        }
        if !*appending && !matches!(self.verdict, Verdict::Publishing(..)) {
            if self.drained() {
                return Ok(ControlFlow::Break(()));
            }
            let mut record = self.step(io)?;
            self.routing.start_captures(io, &mut self.entries);
            if record.is_some() || !self.entries.is_empty() || !self.refusals.is_empty() {
                *appending = self.record(io, log, record.as_mut())?;
                *pending = record.map(|decision| decision.effects);
                *refused = std::mem::take(&mut self.refusals);
                *ends = std::mem::take(&mut self.routing.ended);
            }
        }
        // A final return observed before the hard end still precedes its tick,
        // even if recording the decision takes us past that deadline.
        let now = io.now();
        if now < self.core.hard_end() {
            self.expire(io, now)?;
            self.resume_targets(io)?;
            self.advance_transfers(io)?;
            if let Some(job) = self.compute.pop_front() {
                self.compute_target(io, job, None)?;
            }
        }
        self.start_trees(io)?;
        self.routing.start_captures(io, &mut self.entries);
        let wait = self.wait_time(io.now(), *appending, pending.is_some());
        io.wait(wait, batch)?;
        for ready in batch.drain(..) {
            match ready {
                Ready::Appended(result) => {
                    assert!(*appending);
                    log.encoder().complete(result)?;
                    *appending = false;
                    self.recorded_models(io, ends.drain(..))?;
                    for (caller, op) in refused.drain(..) {
                        self.answer(io, caller, |session| session.refuse(op).map(|()| None))?;
                    }
                }
                other => self.ready(io, other, pending.as_ref(), held_starts)?,
            }
            self.start_trees(io)?;
        }
        Ok(ControlFlow::Continue(()))
    }

    fn receipt(
        &mut self,
        io: &mut dyn Io,
        receipt: Option<Receipt>,
    ) -> Result<Option<(OpId, Asked)>, String> {
        match receipt {
            Some(Receipt::Reply(op, asked)) => return Ok(Some((op, asked))),
            Some(Receipt::Lease((job, result))) => {
                self.compute_target(io, job, Some(Reply::Session(result)))?;
            }
            Some(Receipt::Job(agent, job)) => self.answer(io, Caller::Agent(agent), |session| {
                session.job_ended(job.0).map(|()| None)
            })?,
            None => {}
        }
        Ok(None)
    }

    pub(super) fn settle(
        &mut self,
        log: &mut Encoder<impl Storage>,
        late: Option<Result<(), Failure>>,
        logged: &mut Vec<crate::Entry>,
    ) -> Result<(), String> {
        self.entries.extend(
            self.events
                .drain(..)
                .filter_map(|(_, incoming)| match incoming {
                    Incoming::Log(entry) => Some(entry),
                    Incoming::Decision(_) | Incoming::Op(..) | Incoming::Model { .. } => None,
                }),
        );
        logged.append(&mut self.entries);
        if let Some(result) = late {
            log.complete(result)
        } else {
            log.abort_batch();
            Ok(())
        }
    }

    fn drained(&self) -> bool {
        self.verdict.published()
            && self.trees.idle()
            && self.slots.is_empty()
            && self.events.is_empty()
            && self.entries.is_empty()
    }

    fn publish(&mut self, io: &mut dyn Io, mut outcome: Outcome) -> Result<(), String> {
        let Verdict::Judging(job) = self.verdict else {
            unreachable!("only a final call can publish a verdict");
        };
        assert!(self.leases.is_empty());
        self.routing.failures.apply(&mut outcome)?;
        let bytes = crate::record::publication(self.workflow(), &outcome)?;
        io.submit(Work::Publish(Publication::File(bytes)))?;
        self.verdict = Verdict::Publishing(job, outcome);
        Ok(())
    }

    fn published(&mut self, io: &mut dyn Io) -> Result<(), String> {
        let Verdict::Publishing(job, outcome) = std::mem::replace(&mut self.verdict, Verdict::Work)
        else {
            return Err("unexpected verdict acknowledgement".into());
        };
        self.verdict = Verdict::Published(outcome);
        if let Some(id) = self.caller(Caller::Job(job))
            && matches!(self.slots[&id].stage, Stage::AwaitingPublication)
        {
            self.delete(io, id)?;
        }
        Ok(())
    }

    // One native turn per pass, ordered by observation time. The next turn and
    // delivery of these effects both wait for the journal to acknowledge this one.
    fn step(&mut self, io: &mut dyn Io) -> Result<Option<Decision>, String> {
        let mut answer = None;
        let (at, event) = loop {
            match self.next(io.now()) {
                Some((at, Incoming::Decision(event))) => break (at, event),
                Some((at, Incoming::Op(request, asked))) => {
                    let op = OpId(self.next_op);
                    self.next_op += 1;
                    let caller = asked.caller();
                    answer = Some(Receipt::Reply(op, asked));
                    break (
                        at,
                        Event::OpArrived {
                            op,
                            caller,
                            request,
                        },
                    );
                }
                Some((_, Incoming::Log(entry))) => self.entries.push(entry),
                Some((
                    at,
                    Incoming::Model {
                        id,
                        number,
                        request,
                    },
                )) => {
                    self.start_model(io, id, number, request, at)?;
                    return Ok(None);
                }
                None => return Ok(None),
            }
        };
        let locking = match &event {
            Event::OpArrived {
                caller: Caller::Agent(agent),
                ..
            } if !self.core.output_locked(*agent) => Some(*agent),
            _ => None,
        };
        let actions = self.core.handle(at, &event);
        // Recompute lease shares once per decision, even if a socket takes many polls.
        self.tick_due = self.core.tick_due();
        if let Some(agent) = locking.filter(|agent| self.core.output_locked(*agent)) {
            self.routing.failures.lock(agent);
        }
        let receipt = match event {
            Event::OpArrived { .. } => answer,
            Event::WorkStarted => {
                // An older append can delay this event past the work deadline.
                // Only arm starts once the core has installed that deadline.
                self.launch_agents(io, at)?;
                None
            }
            Event::CallReturned { job, .. } | Event::CallFailed { job, .. } => self
                .core
                .completed_job_holder(job)
                .map(|agent| Receipt::Job(agent, job)),
            _ => scoped::receipt(&mut self.waiters, &mut self.core, &event).map(Receipt::Lease),
        };
        Ok(Some(Decision {
            at,
            event,
            effects: Effects { actions, receipt },
        }))
    }

    fn answer(
        &mut self,
        io: &mut dyn Io,
        caller: Caller,
        send: impl FnOnce(&mut Session) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let Some(id) = self.caller(caller) else {
            return Ok(());
        };
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        let open = match (caller, &slot.stage) {
            (
                Caller::Agent(agent),
                Stage::Agent
                | Stage::Launching {
                    retiring: false, ..
                },
            ) => io.now() < self.core.agent_due(agent),
            (Caller::Job(job), Stage::Running(call)) => call.job == job && io.now() < slot.by,
            _ => false,
        };
        if open {
            match send(&mut slot.session) {
                Ok(None) => {}
                Ok(Some(note)) => self.entries.push(crate::Entry::Note(note)),
                Err(why) => return self.disconnected(io, id, why),
            }
            slot.interest(io, id)?;
        }
        Ok(())
    }

    fn next(&mut self, now: Duration) -> Option<(Duration, Incoming)> {
        let due = self.tick_due;
        if !self.verdict.published()
            && now >= due
            && self.events.front().is_none_or(|(at, _)| *at >= due)
        {
            return Some((due, Incoming::Decision(Event::Tick)));
        }
        self.events.pop_front()
    }

    fn wait_time(&self, now: Duration, appending: bool, pending: bool) -> Duration {
        if matches!(self.verdict, Verdict::Publishing(..))
            || (appending && now >= self.core.hard_end())
        {
            // Only a writer can make progress. Linux also wakes for signals.
            return Duration::MAX;
        }
        if !self.compute.is_empty()
            || (!appending
                && (pending
                    || !self.events.is_empty()
                    || !self.entries.is_empty()
                    || !self.refusals.is_empty()))
        {
            return Duration::ZERO;
        }
        if self.verdict.published() {
            return crate::LOOK;
        }
        let until = if appending {
            self.core.hard_end()
        } else {
            self.tick_due
        };
        self.slots
            .values()
            .fold(
                until.min(self.routing.due()).min(self.transfer_due()),
                |end, slot| end.min(slot.by),
            )
            .saturating_sub(now)
    }

    fn record(
        &mut self,
        io: &mut dyn Io,
        log: &mut impl Journal,
        record: Option<&mut Decision>,
    ) -> Result<bool, String> {
        let encoder = log.encoder();
        encoder.begin_batch();
        for entries in [io.entries(), &mut self.entries] {
            for entry in entries.drain(..) {
                encoder.entry(entry)?;
            }
        }
        for (caller, refused) in &self.refusals {
            encoder.refused(*caller, refused)?;
        }
        let payload = match record {
            Some(decision) => decision.record(log, self.workflow(), &self.results)?,
            None => None,
        };
        let Some(mut batch) = log.encoder().finish_batch(payload) else {
            return Ok(false);
        };
        // The deletion receipt follows the last decision, so it needs its own sync.
        batch.durable |= self.verdict.published();
        if let Err(error) = io.submit(Work::Append(batch)) {
            log.encoder().complete(Err(Failure::Lost(error)))?;
        }
        Ok(true)
    }

    fn deliver(&mut self, io: &mut dyn Io, effects: Effects) -> Result<(), String> {
        let mut answer = self.receipt(io, effects.receipt)?;
        for action in effects.actions {
            match action {
                Action::Finish { outcome } => {
                    let outcome = self.results.finish(outcome)?;
                    return self.publish(io, outcome);
                }
                Action::Abandon => return Err("the run reached its hard end".into()),
                _ if io.now() >= self.core.hard_end() => {}
                Action::StartAgents => self.start_work(io)?,
                Action::Reply { op, reply } => self.reply_op(io, op, answer.take(), reply)?,
                Action::StartCall {
                    job,
                    function,
                    payload,
                    arguments,
                    timeout,
                } => {
                    let call = self.job(job, function, payload, arguments, timeout)?;
                    self.start_call(io, Box::new(call))?;
                }
                Action::StartFinalCall {
                    job,
                    selections,
                    timeout,
                } => {
                    let judge = self.final_call(job, selections, timeout)?;
                    self.verify_work(io, judge)?;
                }
                Action::StopCall { job } => {
                    if let Some(id) = self.caller(Caller::Job(job)) {
                        self.stop(io, id, crate::body::Cut::Stopped)?;
                    }
                }
                Action::TearDownAgent { agent } => {
                    if let Some(id) = self.caller(Caller::Agent(agent)) {
                        self.retire(io, id, None)?;
                    }
                }
                Action::TearDownShared { target } => self.close_shared(io, target)?,
                Action::StartLease {
                    lease,
                    holder,
                    grant,
                    instance,
                    start_by,
                    life,
                } => self.start_lease(io, lease, (holder, grant), instance, start_by, life)?,
                Action::RunCommand {
                    lease,
                    command,
                    container,
                    argv,
                    timeout,
                } => self.run_command(io, lease, command, container, argv, timeout)?,
                Action::CloseLease { lease } => self.close_lease(io, lease)?,
                Action::Transfer {
                    lease,
                    holder,
                    transfer,
                    container,
                    direction,
                    max_bytes,
                } => self.transfer(io, lease, holder, transfer, container, direction, max_bytes)?,
            }
        }
        Ok(())
    }

    fn reply_op(
        &mut self,
        io: &mut dyn Io,
        op: OpId,
        answer: Option<(OpId, Asked)>,
        reply: OpReply<JobId>,
    ) -> Result<(), String> {
        let (expected, asked) = answer.ok_or("decision replied without a request")?;
        assert_eq!(op, expected);
        let reply = self.results.resolve(op, &asked, reply)?;
        match asked {
            Asked::Channel(caller, to, _) => self.answer(io, caller, |session| {
                let too_long = session.reply(to, reply)?;
                Ok(too_long.map(|error| format!("op {}'s reply failed: {error}", op.0)))
            }),
            Asked::Body(job, operation) => {
                if let Some(result) =
                    scoped::watch(&mut self.waiters, &mut self.core, job, operation, reply)?
                {
                    self.compute_target(io, job, Some(Reply::Session(result)))?;
                }
                Ok(())
            }
        }
    }

    fn verify_work(&mut self, io: &mut dyn Io, judge: Call<'w>) -> Result<(), String> {
        // The core has closed work. Cross-check the supervisor's separate
        // resource tables before asking providers to confirm their releases.
        assert!(matches!(self.verdict, Verdict::Work));
        assert!(self.callers.is_empty() && self.shared.is_empty());
        assert!(self.leases.is_empty() && self.transfers.is_empty());
        assert!(self.slots.is_empty());
        io.submit(Work::Verify { id: self.next_id })?;
        self.verdict = Verdict::Verifying(Box::new(judge));
        Ok(())
    }

    fn close_shared(
        &mut self,
        io: &mut dyn Io,
        target: schema::workflow::TargetId,
    ) -> Result<(), String> {
        let id = self.shared.remove(&target).ok_or("unknown shared target")?;
        if self.slots.contains_key(&id) {
            self.retire(io, id, None)
        } else {
            self.torn_down(io, Which::Shared(target))
        }
    }

    fn start_work(&mut self, io: &mut dyn Io) -> Result<(), String> {
        let workflow = self.workflow();
        let expires = self.core.teardown_due();
        self.waiting = workflow.agents().len() + workflow.work_targets().count();
        for agent in workflow.agents() {
            let by = self.placed.startup(agent.id.role());
            let id = self.create(io, Which::Agent(agent.id), by, expires, None)?;
            self.bind(Caller::Agent(agent.id), id, None);
        }
        for target in workflow.work_targets() {
            let by = self.placed.startup(target.role());
            let id = self.create(io, Which::Shared(target), by, expires, None)?;
            super::register(&mut self.shared, target, id);
        }
        Ok(())
    }

    fn job(
        &self,
        job: JobId,
        function: JobFunctionId,
        payload: PayloadRef,
        arguments: BTreeMap<Name, ArgumentValue>,
        timeout: Duration,
    ) -> Result<Call<'w>, String> {
        let spec = self.workflow().job_function(function);
        let owner = spec.holder;
        let caller = self.workflow().sandbox(owner.role()).name.to_string();
        let context = Context::Job {
            caller,
            arguments: Cow::Owned(arguments),
        };
        let body = self
            .bodies
            .start(&spec.body.file, &spec.body.def, &spec.keywords, context)?;
        let role = self.workflow().target(spec.target);
        let which = match self.workflow().capacity().function(function) {
            Some(instance) => Which::Call(job, spec.target, instance),
            None => Which::Shared(spec.target),
        };
        let target = Target::new(body, role, vec![payload], job);
        Ok(Call {
            job,
            which,
            timeout,
            target,
            owner: Some(owner),
        })
    }

    fn final_call(
        &self,
        job: JobId,
        selections: Vec<(AgentId, Option<PayloadRef>)>,
        timeout: Duration,
    ) -> Result<Call<'w>, String> {
        let spec = self.workflow().final_call();
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for (agent, payload) in selections {
            let name = self.workflow().sandbox(agent.role()).name.clone();
            let index = if let Some(payload) = payload {
                inputs.push(payload);
                Some(inputs.len() - 1)
            } else {
                None
            };
            outputs.push((name, index));
        }
        let context = Context::Final {
            outputs: Cow::Owned(outputs),
        };
        let body = self
            .bodies
            .start(&spec.body.file, &spec.body.def, &spec.keywords, context)?;
        let target = Target::new(body, self.workflow().target(spec.target), inputs, job);
        Ok(Call {
            job,
            which: Which::Call(job, spec.target, 0),
            timeout,
            target,
            owner: None,
        })
    }

    pub(super) fn create(
        &mut self,
        io: &mut dyn Io,
        which: Which,
        by: Duration,
        expires: Duration,
        owner: Option<AgentId>,
    ) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id = which.members(id, self.workflow()).end;
        let limit = match which {
            Which::Agent(agent) => Some(self.workflow().op_payload_limit(agent)),
            Which::Call(_, target, _) => self
                .workflow()
                .sessions()
                .any(|(_, grant)| grant.holder == schema::workflow::Holder::Target(target))
                .then_some(schema::sandbox::OpPayloadLimit::NONE),
            _ => None,
        };
        let slot = Slot {
            owner,
            which,
            container: Container::Main,
            by,
            session: Session::new(id, limit, self.workflow().model(which.role()).is_some()),
            watch: Some(stdx::reactor::Interest::Read),
            collector: Collector::new(id, which, self.workflow()),
            stage: Stage::Creating,
        };
        super::register(&mut self.slots, id, slot);
        io.submit(Work::Create {
            id,
            which,
            expires,
            ops: limit.is_some(),
            by,
        })?;
        Ok(id)
    }

    fn start_call(&mut self, io: &mut dyn Io, call: Box<Call<'w>>) -> Result<(), String> {
        if let Which::Shared(target) = call.which {
            return self.shared_call(io, target, call);
        }
        let (end, expires) = if call.owner.is_none() {
            (self.core.final_start_due(), self.core.hard_end())
        } else {
            (self.core.phase_due(), self.core.teardown_due())
        };
        let by = io
            .now()
            .saturating_add(self.placed.startup(call.which.role()))
            .min(end);
        let job = call.job;
        let id = self.create(io, call.which, by, expires, call.owner)?;
        self.bind(Caller::Job(job), id, Some(call));
        Ok(())
    }

    fn ready(
        &mut self,
        io: &mut dyn Io,
        event: Ready,
        pending: Option<&Effects>,
        held_starts: &mut Vec<u64>,
    ) -> Result<(), String> {
        let observed = io.now();
        let expired = observed >= self.core.hard_end();
        if !expired {
            self.expire(io, observed)?;
        }
        match event {
            // A late caller can remain readable for the entire pending write.
            Ready::Socket(id) if expired => {
                return io.hold_connection(id).map_err(|why| why.to_string());
            }
            Ready::Loaded(..) | Ready::WorkFinished(Ok(())) if expired => return Ok(()),
            Ready::Captured(done) => self.routing.captured(done, &mut self.entries),
            Ready::Tree(done) if expired => self.trees.completed(done.key),
            Ready::Tree(completion) => self.tree_ready(io, completion, None)?,
            Ready::Published(result) => {
                result?;
                self.published(io)?;
            }
            Ready::Loaded(loaded) => {
                self.reads.complete(io, loaded.job)?;
                self.compute_target(io, loaded.job, Some(Reply::Loaded(loaded.result)))?;
            }
            Ready::ReleaseFailedStart(id, reason) => {
                let slot = self.slots.get_mut(&id).ok_or("unknown failed sandbox")?;
                if matches!(slot.stage, Stage::Cancelled) {
                    return Ok(());
                }
                let which = slot.cancel_start(self.core.hard_end())?;
                self.fail_setup(io, which, reason)?;
            }
            Ready::AdmissionFailed(id, reason) => {
                self.report_failed_start(io, id, reason)?;
                self.delete(io, id)?;
            }
            Ready::StartFailed(id, failure) => self.start_failed(io, id, failure)?,
            Ready::Connected(id) => self.connected(io, id)?,
            Ready::WorkFinished(result) => {
                result?;
                let Verdict::Verifying(judge) = std::mem::replace(&mut self.verdict, Verdict::Work)
                else {
                    return Err("unsolicited work cleanup".into());
                };
                self.verdict = Verdict::Judging(judge.job);
                self.start_call(io, judge)?;
            }
            Ready::Deleted(id, result) => {
                result?;
                let slot = self.slots.remove(&id).ok_or("unknown deletion")?;
                self.torn_down(io, slot.which)?;
            }
            Ready::Socket(id) => {
                // A tick takes precedence at a tie. After the tick advances, its
                // stop actions may still be waiting for the journal.
                if let Some(slot) = self.slots.get_mut(&id)
                    && slot.session.writing_start()
                    && (io.now() >= self.tick_due
                        || pending.is_some_and(|effects| effects.stops(slot)))
                {
                    slot.session.hold_start(true);
                    held_starts.push(id);
                }
                self.socket(io, id)?;
            }
            Ready::Upstream(id, result) => self
                .routing
                .ready(id, result.err().map(|error| error.kind())),
            Ready::Appended(_) => return Err("unexpected append acknowledgement".into()),
        }
        Ok(())
    }

    fn start_failed(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        failure: crate::sandbox::StartFailure,
    ) -> Result<(), String> {
        use crate::sandbox::StartFailure;

        let slot = self.slots.get(&id).ok_or("unknown failed sandbox")?;
        let which = slot.which;
        let reason = match failure {
            StartFailure::Released(why) => why,
            StartFailure::Pending(why) => match which {
                // Neither the final target nor its instance can be reused. Preserve
                // the verdict while the sweep resolves the outstanding launch.
                Which::Call(job, ..) if slot.owner.is_none() => {
                    let cancelled = matches!(slot.stage, Stage::Cancelled);
                    self.slots.remove(&id);
                    self.callers.remove(&Caller::Job(job));
                    if cancelled {
                        return Ok(());
                    }
                    return self.failure(io, which, why);
                }
                Which::Call(..) | Which::Lease(..) => {
                    return Err(format!(
                        "the launch of {} is unresolved: {why}",
                        which.name()
                    ));
                }
                Which::Agent(_) | Which::Shared(_) => why,
            },
        };
        self.report_failed_start(io, id, reason)?;
        self.slots.remove(&id);
        self.torn_down(io, which)
    }

    fn report_failed_start(&mut self, io: &dyn Io, id: u64, reason: String) -> Result<(), String> {
        let slot = self.slots.get(&id).ok_or("unknown failed sandbox")?;
        let which = slot.which;
        if matches!(slot.stage, Stage::Cancelled) {
            self.entries
                .push(super::Entry::Note(format!("{}: {reason}", which.name())));
            Ok(())
        } else {
            self.fail_setup(io, which, reason)
        }
    }

    fn connected(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("unknown sandbox")?;
        assert!(matches!(slot.stage, Stage::Creating | Stage::Cancelled));
        let cancelled = matches!(slot.stage, Stage::Cancelled);
        slot.stage = Stage::Hello;
        let which = slot.which;
        let by = slot.by;
        if let Which::Lease(lease, runner, _) = which {
            let workflow = self.workflow();
            let active = self
                .leases
                .get_mut(&lease)
                .ok_or("unknown admitted lease")?;
            for (member, companion) in workflow.runner(runner).companions() {
                let id = active.slot_for(ContainerId::Companion(member));
                let slot = Slot {
                    owner: None,
                    which,
                    container: Container::Companion(companion.name.clone()),
                    by,
                    session: Session::new(id, None, false),
                    watch: Some(stdx::reactor::Interest::Read),
                    collector: Collector::new(id, which, workflow),
                    stage: Stage::Hello,
                };
                super::register(&mut self.slots, id, slot);
                active.admit_companion();
            }
            if cancelled {
                return self.close_lease(io, lease);
            }
        } else if cancelled {
            self.delete(io, id)?;
        }
        Ok(())
    }

    fn torn_down(&mut self, io: &dyn Io, which: Which) -> Result<(), String> {
        let event = match which {
            Which::Agent(agent) => {
                self.callers.remove(&Caller::Agent(agent));
                Event::AgentTornDown { agent }
            }
            Which::Call(job, ..) => {
                self.callers.remove(&Caller::Job(job));
                Event::CallTornDown { job }
            }
            Which::Shared(target) => {
                // A failed start may have been disposed of before the core closed work.
                if self.shared.contains_key(&target) {
                    return Ok(());
                }
                Event::SharedTornDown { target }
            }
            Which::Lease(lease, ..) => self.lease_ended(lease)?,
        };
        self.events.push_back((io.now(), Incoming::Decision(event)));
        Ok(())
    }
}
