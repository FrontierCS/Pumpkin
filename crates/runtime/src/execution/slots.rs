use gateway::Complete;
use gateway::channel::Notice;

use super::*;

impl<D: Destination> Slot<'_, D> {
    // The creation receipt still owns cleanup, even after the caller stops waiting.
    pub(super) fn cancel_start(&mut self, hard_end: Duration) -> Result<Which, String> {
        if !matches!(self.stage, Stage::Creating) {
            return Err("unexpected sandbox startup failure".into());
        }
        self.stage = Stage::Cancelled;
        self.by = hard_end;
        Ok(self.which)
    }

    pub(super) fn interest(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let writes = !self.session.output().is_empty();
        if self.writes != writes {
            let interest = if matches!(self.stage, Stage::Refusing(_)) {
                Interest::Write
            } else if writes {
                Interest::Both
            } else {
                Interest::Read
            };
            io.interest(id, interest)
                .context("setting socket interest")?;
            self.writes = writes;
        }
        Ok(())
    }

    fn flush(&mut self, io: &mut dyn Io, id: u64) -> Result<Option<u64>, String> {
        if self.session.output().is_empty() {
            return Ok(None);
        }
        match io.write(id, self.session.output()) {
            Ok(0) => Err("the sandbox stopped reading".into()),
            Ok(written) => self.session.sent(written),
            Err(error) if pending(&error) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(super) fn send(&mut self, command: Command) -> Result<(), String> {
        if let Command::Collect(collection) = &command {
            self.collector.begin(collection)?;
        }
        self.session.send(command)
    }

    fn collections(&self) -> VecDeque<Collection> {
        let interrupted = match &self.stage {
            Stage::Running(call) => call.target.interrupted(),
            Stage::Lease(runner) => runner.interrupted(),
            _ => None,
        };
        let mut trees = VecDeque::from_iter(interrupted);
        // Companions supply only an interrupted command's log. The lease's
        // out directory belongs to main.
        if self.container == Container::Main {
            trees.push_back(collect::out());
        }
        if matches!(self.which, Which::Agent(_) | Which::Shared(_)) {
            trees.push_back(collect::log());
        }
        trees
    }
}

impl<D: Destination> Owner<'_, D> {
    pub(super) fn socket(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        if matches!(
            slot.stage,
            Stage::Deleting | Stage::AwaitingPublication | Stage::Cancelled
        ) {
            return Ok(());
        }
        let sent = slot.flush(io, id);
        if let Stage::Refusing(why) = &slot.stage {
            if sent.is_err() || slot.session.output().is_empty() {
                let why = why.clone();
                return self.disconnected(io, id, why);
            }
            return Ok(());
        }
        match sent {
            Err(why) => return self.disconnected(io, id, why),
            Ok(Some(number)) => self.routing.resume(number),
            Ok(None) => {}
        }
        slot.interest(io, id)?;
        let mut bytes = [0_u8; 16 * 1024];
        let mut input = match io.read(id, &mut bytes) {
            Ok(0) => {
                let why = slot
                    .session
                    .eof()
                    .err()
                    .unwrap_or_else(|| "the sandbox closed its session".into());
                return self.disconnected(io, id, why);
            }
            Ok(count) => &bytes[..count],
            Err(error) if pending(&error) => return Ok(()),
            Err(error) => return self.disconnected(io, id, error.to_string()),
        };
        while !input.is_empty() {
            let Some(slot) = self.slots.get_mut(&id) else {
                break;
            };
            if matches!(
                slot.stage,
                Stage::Deleting | Stage::AwaitingPublication | Stage::Refusing(_)
            ) {
                break;
            }
            match slot.session.receive(&mut input) {
                Ok(Some(notice)) => self.notice(io, id, notice)?,
                Ok(None) => {}
                Err(why) => return self.disconnected(io, id, why),
            }
        }
        if let Some(slot) = self.slots.get_mut(&id)
            && !matches!(slot.stage, Stage::Deleting | Stage::AwaitingPublication)
        {
            slot.interest(io, id)?;
        }
        Ok(())
    }

    fn notice(&mut self, io: &mut dyn Io, id: u64, notice: Notice) -> Result<(), String> {
        let Some(notice) = self.transfer_notice(io, id, notice)? else {
            return Ok(());
        };
        let slot = self.slots.get_mut(&id).ok_or("notice for absent sandbox")?;
        // A command can open a request before sandboxd confirms its launch.
        if matches!(notice, Notice::Op(_) | Notice::Model { .. } | Notice::Done)
            && let Stage::Launching { observed, .. } = &mut slot.stage
            && !*observed
            && let Which::Agent(agent) = slot.which
        {
            *observed = true;
            let at = io.now();
            self.events
                .push_back((at, Incoming::Log(Entry::AgentLaunched(agent, at))));
        }
        let reply = match notice {
            Notice::Model { number, request } => {
                self.events.push_back((
                    io.now(),
                    Incoming::Model {
                        id,
                        number,
                        request,
                    },
                ));
                return Ok(());
            }
            Notice::Hello(hello) => return self.hello(io, id, Ok(hello)),
            Notice::RefusedHello { frame, reason } => {
                return self.hello(io, id, Err((frame, reason)));
            }
            Notice::Op(op) => {
                // The core learns the result after collection. A process left by
                // the command must not start another lease during that interval.
                if matches!(slot.which, Which::Call(..)) && !matches!(slot.stage, Stage::Running(_))
                {
                    return Ok(());
                }
                let which = slot.which;
                return self.op(io, id, which, op);
            }
            Notice::Entry(entry) => {
                if let Stage::Lease(leases::Runner::Logs(_, _, logs)) = &mut slot.stage {
                    logs.entry(&entry);
                }
                return match slot.collector.entry(entry) {
                    Err(why) => self.disconnected(io, id, why),
                    Ok(()) => Ok(()),
                };
            }
            Notice::Data(bytes) => {
                if let Stage::Lease(leases::Runner::Logs(_, _, logs)) = &mut slot.stage {
                    logs.data(&bytes);
                }
                return match slot.collector.data(&bytes) {
                    Err(why) => self.disconnected(io, id, why),
                    Ok(()) => Ok(()),
                };
            }
            Notice::End => match slot.collector.end() {
                Ok(reply) => reply,
                Err(why) => return self.disconnected(io, id, why),
            },
            Notice::Done => Reply::Done,
            Notice::Exited(status) => Reply::Exited(status),
            Notice::Failed(why) => {
                slot.collector.failed();
                Reply::Failed(why)
            }
        };
        self.reply(io, id, reply)
    }

    fn hello(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        hello: Result<schema::sandbox::Hello, (Vec<u8>, String)>,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("hello for absent sandbox")?;
        if !matches!(slot.stage, Stage::Hello) {
            return Err("unexpected sandbox hello".into());
        }
        let hello = match hello {
            Ok(hello) => hello,
            Err((frame, reason)) => {
                if let Err(why) = slot.session.refuse_hello(frame) {
                    return self.disconnected(io, id, why);
                }
                slot.stage = Stage::Refusing(reason);
                return Ok(());
            }
        };
        let sandbox = slot.which.name();
        let at = io.now();
        if let Which::Lease(lease, ..) = slot.which {
            self.leases.get_mut(&lease).ok_or("unknown runner")?.met(
                id,
                &slot.container,
                sandbox,
                at,
                &mut self.entries,
            );
        } else {
            self.entries.push(Entry::Met { sandbox, at });
        }
        if slot.container == Container::Main
            && let Some(gpus) = hello.gpus
        {
            io.entries().push(Entry::Gpus(slot.which.name(), gpus));
        }
        let agent = match slot.which {
            Which::Agent(agent) => Some(self.placed.workflow().agent_by_id(agent)),
            _ => None,
        };
        slot.stage = Stage::Preparing(session::setup(agent));
        self.prepare(io, id)
    }

    fn op(&mut self, io: &mut dyn Io, id: u64, which: Which, op: Complete) -> Result<(), String> {
        let at = io.now();
        let caller = match which {
            Which::Agent(agent) => Caller::Agent(agent),
            Which::Call(job, ..) => Caller::Job(job),
            _ => {
                return self.disconnected(
                    io,
                    id,
                    "unexpected op from a sandbox without grants".into(),
                );
            }
        };
        match op {
            Complete::Op(incoming) => {
                let (request, unanswered) = request(incoming);
                self.enqueue_op(at, Asked::Channel(caller, unanswered), request);
            }
            Complete::Refused(refused) => self.refusals.push((caller, refused)),
        }
        Ok(())
    }

    fn enqueue_op(&mut self, at: Duration, asked: Asked, request: decision::Request) {
        let caller = match asked {
            Asked::Channel(caller, _) => caller,
            Asked::Body(job, _) => Caller::Job(job),
        };
        let op = OpId(self.next_op);
        self.next_op += 1;
        super::register(&mut self.asked, op, asked);
        self.events.push_back((
            at,
            Incoming::Decision(Event::OpArrived {
                op,
                caller,
                request,
            }),
        ));
    }

    fn prepare(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("setup for absent sandbox")?;
        let Stage::Preparing(commands) = &mut slot.stage else {
            return Err("unexpected setup reply".into());
        };
        if let Some(command) = commands.pop_front() {
            return match slot.send(command) {
                Ok(()) => Ok(()),
                Err(why) => self.disconnected(io, id, why),
            };
        }
        match slot.which {
            Which::Agent(_) => {
                slot.stage = Stage::Prepared;
                slot.by = self.teardown;
                self.release(io)
            }
            Which::Shared(target) => {
                slot.stage = Stage::Idle(crate::body::Stdin::Unused);
                slot.by = self.hard_end;
                self.entries.push(Entry::SharedStarted {
                    target,
                    at: io.now(),
                });
                self.release(io)
            }
            Which::Call(job, ..) => {
                let call = self.calls.remove(&job).ok_or("no call awaiting a target")?;
                self.run_call(io, id, call)
            }
            Which::Lease(lease, ..) => {
                slot.stage = Stage::Lease(leases::Runner::Idle);
                slot.by = self.hard_end;
                if !self
                    .leases
                    .get_mut(&lease)
                    .ok_or("unknown runner")?
                    .prepared()
                {
                    return Ok(());
                }
                let record = slot.which.record_dir(self.placed.workflow());
                let logs = std::path::Path::new(&record).join(schema::sandbox::log_dir().as_str());
                if let Err(why) = self.destinations.directory(&logs) {
                    return self.disconnected(
                        io,
                        id,
                        format!("the lease's log can't be made in the record: {why}"),
                    );
                }
                self.events
                    .push_back((io.now(), Incoming::Decision(Event::LeaseReady { lease })));
                Ok(())
            }
        }
    }

    pub(super) fn fail_setup(
        &mut self,
        io: &dyn Io,
        which: Which,
        reason: String,
    ) -> Result<(), String> {
        self.failure(io, which, reason)?;
        if matches!(which, Which::Agent(_) | Which::Shared(_)) {
            self.release(io)?;
        }
        Ok(())
    }

    fn release(&mut self, io: &dyn Io) -> Result<(), String> {
        self.waiting = self
            .waiting
            .checked_sub(1)
            .ok_or("duplicate sandbox setup")?;
        if self.waiting == 0 {
            self.events
                .push_back((io.now(), Incoming::Decision(Event::WorkStarted)));
        }
        Ok(())
    }

    pub(super) fn launch_agents(&mut self, io: &mut dyn Io, at: Duration) -> Result<(), String> {
        let mut failed = Vec::new();
        for (&agent, &id) in &self.agents {
            let Some(slot) = self.slots.get_mut(&id) else {
                continue;
            };
            if matches!(slot.stage, Stage::Prepared) {
                let role = self.placed.workflow().agent_by_id(agent);
                if let Err(why) = slot.send(Command::Start(session::launch(role))) {
                    failed.push((id, why));
                    continue;
                }
                slot.by = self.placed.startup(agent.role()).saturating_add(at);
                slot.stage = Stage::Launching {
                    observed: false,
                    retiring: false,
                };
                slot.interest(io, id)?;
            }
        }
        for (id, why) in failed {
            self.disconnected(io, id, why)?;
        }
        Ok(())
    }

    fn reply(&mut self, io: &mut dyn Io, id: u64, reply: Reply) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("reply for absent sandbox")?;
        match (&slot.stage, reply) {
            (Stage::Preparing(_), Reply::Done) => self.prepare(io, id),
            (Stage::Launching { retiring, .. }, Reply::Done) => {
                let retiring = *retiring;
                slot.by = self.hard_end;
                slot.stage = Stage::Agent;
                if retiring {
                    return self.retire(io, id, None);
                }
                Ok(())
            }
            (Stage::Agent, Reply::Exited(status)) => {
                let Which::Agent(agent) = slot.which else {
                    return Err("unknown agent exit".into());
                };
                self.events.push_back((
                    io.now(),
                    Incoming::Decision(Event::AgentExited { agent, status }),
                ));
                Ok(())
            }
            (Stage::Running(call), reply) => {
                let job = call.job;
                self.compute_target(io, job, Some(reply))
            }
            (Stage::Releasing(_), reply) => self.release_reply(io, id, Some(reply)),
            (Stage::Lease(_), reply) => self.lease_reply(io, id, reply),
            (Stage::Closing { .. }, Reply::Exited(_)) => Ok(()),
            (Stage::Closing { freezing: true, .. }, Reply::Failed(why))
                if matches!(slot.which, Which::Lease(..)) =>
            {
                let which = slot.which;
                let reason = format!("freezing the runner's `{}` failed: {why}", slot.container);
                if slot.container == Container::Main {
                    self.failure(io, which, reason)?;
                } else {
                    self.entries.push(Entry::Note(reason));
                }
                self.delete(io, id)
            }
            (Stage::Closing { .. }, reply) => {
                if let Reply::Failed(why) = reply {
                    self.entries.push(Entry::Note(format!(
                        "collecting {}: {why}",
                        slot.which.name()
                    )));
                }
                self.collect_next(io, id)
            }
            (_, Reply::Failed(why)) => self.disconnected(io, id, why),
            _ => Err("unexpected session reply".into()),
        }
    }

    pub(super) fn compute_target(
        &mut self,
        io: &mut dyn Io,
        job: JobId,
        reply: Option<Reply>,
    ) -> Result<(), String> {
        // A shared sandbox may have started a different job by the time an input arrives.
        let Some(&id) = self.jobs.get(&job) else {
            return Ok(());
        };
        let slot = self.slots.get_mut(&id).ok_or("the job has no sandbox")?;
        let Stage::Running(call) = &mut slot.stage else {
            return Ok(());
        };
        assert_eq!(job, call.job);
        let mut log = Vec::new();
        let step = call.target.step(reply, &mut log);
        let at = io.now();
        self.events.extend(
            log.into_iter()
                .map(|operation| (at, Incoming::Log(Entry::Target(job, operation, at)))),
        );
        if at >= slot.by {
            if !matches!(step, Step::Wait) {
                call.target.discard();
            }
            return self.timeout(io, id, job);
        }
        match step {
            Step::Load(payload) => io.submit(Work::Load { job, payload })?,
            Step::Compute => self.compute.push_back(job),
            Step::Send(command) => self.send_target(io, job, command)?,
            Step::Session(request, operation) => {
                self.enqueue_op(at, Asked::Body(job, operation), request);
            }
            Step::Wait => {}
            Step::Finish(result) if matches!(slot.which, Which::Shared(_)) => {
                self.finish_shared(io, id, shared::End::Returned(result))?;
            }
            Step::Finish(result) => self.retire(io, id, Some(result))?,
        }
        Ok(())
    }

    // A command may exit while its sandboxctl transfer still owns the channel.
    // Keep the body's next request off the runnable queue until the stream ends.
    pub(super) fn resume_targets(&mut self, io: &mut dyn Io) -> Result<(), String> {
        for _ in 0..self.blocked.len() {
            if let Some((job, command)) = self.blocked.pop_front() {
                self.send_target(io, job, command)?;
            }
        }
        Ok(())
    }

    fn send_target(&mut self, io: &mut dyn Io, job: JobId, command: Command) -> Result<(), String> {
        let Some(&id) = self.jobs.get(&job) else {
            return Ok(());
        };
        let slot = self.slots.get_mut(&id).ok_or("the job has no sandbox")?;
        let Stage::Running(call) = &mut slot.stage else {
            return Ok(());
        };
        if io.now() >= slot.by {
            call.target.discard();
            return self.timeout(io, id, job);
        }
        if slot.session.pending() {
            self.blocked.push_back((job, command));
            return Ok(());
        }
        if let Err(why) = slot.send(command) {
            slot.collector.failed();
            return self.disconnected(io, id, why);
        }
        slot.interest(io, id)
    }

    pub(super) fn retire(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        result: Option<Result<CallResult, String>>,
    ) -> Result<(), String> {
        self.drop_transfers(io, id, "the sandbox is closing")?;
        self.close_slot(io, id, result)
    }

    fn close_slot(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        result: Option<Result<CallResult, String>>,
    ) -> Result<(), String> {
        self.end_models(io, id)?;
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        // An op can beat the Start confirmation. Its receipt still has to
        // reach the agent, and Freeze cannot use the stream until Start ends.
        if let Stage::Launching { retiring, .. } = &mut slot.stage {
            if slot.session.unsent_start() {
                return self.delete(io, id);
            }
            *retiring = true;
            slot.by = slot.by.min(self.teardown);
            return Ok(());
        }
        if matches!(
            slot.stage,
            Stage::Closing { .. } | Stage::Deleting | Stage::AwaitingPublication | Stage::Cancelled
        ) {
            return Ok(());
        }
        if matches!(slot.stage, Stage::Creating) {
            io.close(id)
                .context("cancelling pending sandbox admission")?;
            let which = slot.cancel_start(self.hard_end)?;
            if matches!(which, Which::Call(..)) {
                self.failure(io, which, "the call stopped during startup".into())?;
            }
            return Ok(());
        }
        if let Stage::Running(call) = &slot.stage {
            io.cancel_load(call.job);
        }
        let remaining = slot.collections();
        if remaining.is_empty() {
            return self.delete(io, id);
        }
        slot.by = match slot.which {
            Which::Lease(lease, ..) => self.leases[&lease].collect,
            Which::Call(..) if slot.owner.is_none() => self.hard_end,
            _ => self.teardown,
        };
        let connected = matches!(
            slot.stage,
            Stage::Agent | Stage::Idle(_) | Stage::Running(_) | Stage::Lease(_)
        );
        slot.stage = Stage::Closing {
            freezing: true,
            remaining,
            result,
        };
        if !connected {
            return self.delete(io, id);
        }
        if let Err(why) = slot.send(Command::Freeze) {
            return self.disconnected(io, id, why);
        }
        slot.interest(io, id)
    }

    fn collect_next(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("unknown teardown")?;
        let Stage::Closing {
            freezing,
            remaining,
            ..
        } = &mut slot.stage
        else {
            return Err("sandbox not closing".into());
        };
        *freezing = false;
        if let Some(tree) = remaining.pop_front() {
            if let Err(why) = slot.send(Command::Collect(tree)) {
                self.entries.push(Entry::Note(why));
                return self.delete(io, id);
            }
            return Ok(());
        }
        if let Which::Agent(agent) = slot.which {
            self.entries.push(Entry::AgentCollected(agent));
        }
        self.delete(io, id)
    }

    pub(super) fn delete(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        self.abandon_models(io, Some(id), route::Cut::Cancelled)?;
        let slot = self
            .slots
            .get_mut(&id)
            .ok_or("deleting an unknown sandbox")?;
        if matches!(slot.stage, Stage::Deleting) {
            return Ok(());
        }
        if let Which::Call(job, ..) = slot.which
            && let Stage::Closing { result, .. } = &mut slot.stage
            && let Some(result) = result.take()
        {
            let event = call_report(
                job,
                slot.owner,
                result,
                &mut self.results,
                self.routing.over_budget(job),
            )?;
            self.events.push_back((io.now(), Incoming::Decision(event)));
        }
        slot.by = self.hard_end;
        if matches!(slot.which, Which::Call(..)) && slot.owner.is_none() && self.published.is_none()
        {
            slot.stage = Stage::AwaitingPublication;
            return Ok(());
        }
        let connection = if matches!(slot.stage, Stage::AwaitingPublication) {
            "closing the judge connection"
        } else {
            "closing the sandbox connection"
        };
        io.close(id).context(connection)?;
        slot.stage = Stage::Deleting;
        let id = if let Which::Lease(lease, ..) = slot.which {
            let runner = self.leases.get_mut(&lease).ok_or("unknown runner")?;
            let Some(main) = runner.closed() else {
                return Ok(());
            };
            main
        } else {
            id
        };
        io.submit(Work::Delete { id })
    }

    pub(super) fn failure(
        &mut self,
        io: &dyn Io,
        which: Which,
        reason: String,
    ) -> Result<(), String> {
        let event = match which {
            Which::Agent(agent) => Event::AgentFailed { agent, reason },
            Which::Shared(target) => Event::SharedFailed { target, reason },
            Which::Call(job, ..) => Event::CallFailed {
                job,
                reason,
                model_requests_over_budget: self.routing.over_budget(job),
            },
            Which::Lease(lease, ..) => {
                self.leases
                    .get_mut(&lease)
                    .ok_or("unknown lease failure")?
                    .fail(reason);
                return Ok(());
            }
        };
        self.events.push_back((io.now(), Incoming::Decision(event)));
        Ok(())
    }

    pub(super) fn disconnected(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        reason: String,
    ) -> Result<(), String> {
        self.drop_transfers(io, id, &reason)?;
        let slot = self.slots.get(&id).ok_or("lost an unknown sandbox")?;
        let which = slot.which;
        if let Which::Lease(lease, ..) = which {
            let reason = match &slot.container {
                Container::Main => reason,
                Container::Companion(name) => {
                    format!("the session of the runner's companion `{name}` ended: {reason}")
                }
            };
            if matches!(
                slot.stage,
                Stage::Closing {
                    freezing: false,
                    ..
                }
            ) || (slot.container != Container::Main
                && matches!(slot.stage, Stage::Closing { .. }))
            {
                self.entries.push(Entry::Note(reason));
            } else {
                self.failure(io, which, reason)?;
            }
            self.delete(io, id)?;
            return self.close_lease(io, lease);
        }
        if let Stage::Running(call) = &slot.stage {
            io.cancel_load(call.job);
        }
        match &slot.stage {
            Stage::Creating | Stage::Hello | Stage::Refusing(_) | Stage::Preparing(_) => {
                self.fail_setup(io, which, reason)?;
            }
            Stage::Closing { .. } | Stage::Launching { retiring: true, .. } => {}
            stage if matches!(which, Which::Shared(_)) => {
                let job = match stage {
                    Stage::Running(call) => Some(call.job),
                    Stage::Releasing(release) => Some(release.job),
                    _ => None,
                };
                self.failure(io, which, reason.clone())?;
                if let Some(job) = job {
                    self.end_shared_job(io, job, None, Err(reason))?;
                }
            }
            _ => self.failure(io, which, reason)?,
        }
        self.delete(io, id)
    }

    pub(super) fn stop(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        cut: crate::body::Cut,
    ) -> Result<(), String> {
        let reason = cut.reason();
        self.drop_transfers(io, id, &reason)?;
        if matches!(self.slots[&id].which, Which::Shared(_)) {
            self.finish_shared(io, id, shared::End::Cut(cut))
        } else {
            self.close_slot(io, id, Some(Err(reason)))
        }
    }

    fn timeout(&mut self, io: &mut dyn Io, id: u64, job: JobId) -> Result<(), String> {
        self.events
            .push_back((io.now(), Incoming::Decision(Event::CallTimedOut { job })));
        self.stop(io, id, crate::body::Cut::TimedOut)
    }

    pub(super) fn expire(&mut self, io: &mut dyn Io, now: Duration) -> Result<(), String> {
        let expired = self
            .slots
            .iter()
            .filter_map(|(id, slot)| (slot.by <= now).then_some(*id))
            .collect::<Vec<_>>();
        for id in expired {
            let slot = &self.slots[&id];
            if slot.by > now {
                continue;
            }
            match (slot.which, &slot.stage) {
                (Which::Lease(lease, ..), Stage::Lease(_)) => self.lease_due(io, id, lease)?,
                (Which::Lease(..), Stage::Closing { freezing: true, .. }) => {
                    self.disconnected(io, id, "freezing the runner exceeded its deadline".into())?;
                }
                (_, Stage::Running(call)) => self.timeout(io, id, call.job)?,
                (_, Stage::Releasing(_)) => self.disconnected(
                    io,
                    id,
                    "the shared call did not finish releasing its sandbox in time".into(),
                )?,
                (_, Stage::Closing { .. } | Stage::Launching { retiring: true, .. }) => {
                    self.delete(io, id)?;
                }
                (_, Stage::Refusing(why)) => self.disconnected(io, id, why.clone())?,
                (_, Stage::Creating) => {
                    io.close(id).context("cancelling sandbox startup")?;
                    let slot = self.slots.get_mut(&id).ok_or("unknown starting sandbox")?;
                    let which = slot.cancel_start(self.hard_end)?;
                    let reason = "the sandbox exceeded its startup deadline";
                    self.fail_setup(io, which, reason.into())?;
                }
                (_, Stage::Cancelled | Stage::AwaitingPublication | Stage::Deleting) => {}
                _ => self.disconnected(io, id, "the session exceeded its deadline".into())?,
            }
        }
        Ok(())
    }
}

pub(super) fn call_report(
    job: JobId,
    owner: Option<AgentId>,
    result: Result<CallResult, String>,
    results: &mut Results,
    model_requests_over_budget: Option<std::num::NonZeroU64>,
) -> Result<Event, String> {
    Ok(match result {
        Ok(value) => {
            results.store(job, owner, value)?;
            Event::CallReturned {
                job,
                model_requests_over_budget,
            }
        }
        Err(reason) => Event::CallFailed {
            job,
            reason,
            model_requests_over_budget,
        },
    })
}

fn pending(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
