use gateway::Complete;
use gateway::channel::Notice;

use super::*;

impl Slot<'_> {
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
        let read = !self.collector.blocked() && !matches!(self.stage, Stage::Refusing(_));
        let write = !self.session.output().is_empty();
        let interest = match (read, write) {
            (true, true) => Some(Interest::Both),
            (true, false) => Some(Interest::Read),
            (false, true) => Some(Interest::Write),
            (false, false) => None,
        };
        if interest != self.watch {
            io.interest(id, interest)
                .context("setting socket interest")?;
            self.watch = interest;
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

    pub(super) fn busy(&self) -> bool {
        self.session.pending() || self.collector.busy()
    }

    pub(super) fn send(
        &mut self,
        trees: &mut trees::Queue,
        command: Command,
    ) -> Result<(), String> {
        if let Command::Collect(collection) = &command {
            self.collector.begin(trees, collection)?;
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

    // Batch only frames already in this read. Defer any following message or
    // framing error until the worker has checked the preceding entries.
    fn parts(&mut self, first: trees::Part, input: &mut &[u8]) -> Vec<trees::Part> {
        use trees::Part;
        let mut parts = vec![first];
        while !input.is_empty() && parts.len() < 32 {
            match self.session.receive(input) {
                Ok(Some(Notice::Entry(entry))) => parts.push(Part::Entry(entry)),
                Ok(Some(Notice::Data(bytes))) => parts.push(Part::Data(bytes)),
                Ok(None) => {}
                next => {
                    self.collector.following = next.transpose().map(Box::new);
                    break;
                }
            }
        }
        if let Stage::Lease(leases::Runner::Logs(_, _, logs)) = &mut self.stage {
            for part in &parts {
                match part {
                    Part::Entry(entry) => logs.entry(entry),
                    Part::Data(bytes) => logs.data(bytes),
                }
            }
        }
        parts
    }
}

impl Owner<'_> {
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
        if slot.collector.blocked() {
            return Ok(());
        }
        let mut bytes = [0_u8; 16 * 1024];
        let input = match io.read(id, &mut bytes) {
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
        self.input(io, id, input)
    }

    pub(super) fn resume_input(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        let buffered = std::mem::take(&mut slot.collector.buffered);
        self.input(io, id, &buffered)
    }

    fn input(&mut self, io: &mut dyn Io, id: u64, mut input: &[u8]) -> Result<(), String> {
        while let Some(slot) = self.slots.get_mut(&id) {
            if slot.collector.blocked() {
                assert!(
                    slot.collector.buffered.is_empty(),
                    "only one socket read can wait for a tree write"
                );
                slot.collector.buffered.extend_from_slice(input);
                break;
            }
            if matches!(
                slot.stage,
                Stage::Deleting | Stage::AwaitingPublication | Stage::Refusing(_)
            ) {
                break;
            }
            let next = match slot.collector.following.take() {
                Some(notice) => (*notice).map(Some),
                None if input.is_empty() => break,
                None => slot.session.receive(&mut input),
            };
            match next {
                Ok(Some(notice)) => self.notice(io, id, notice, &mut input)?,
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

    fn notice(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        notice: Notice,
        input: &mut &[u8],
    ) -> Result<(), String> {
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
                let parts = slot.parts(trees::Part::Entry(entry), input);
                return self.tree_part(io, id, Some(parts));
            }
            Notice::Data(bytes) => {
                let parts = slot.parts(trees::Part::Data(bytes), input);
                return self.tree_part(io, id, Some(parts));
            }
            Notice::End => return self.tree_part(io, id, None),
            Notice::Done => Reply::Done,
            Notice::Exited(status) => Reply::Exited(status),
            Notice::Failed(why) => {
                slot.collector.cancel(&mut self.trees);
                Reply::Failed(why)
            }
        };
        self.reply(io, id, reply)
    }

    fn tree_part(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        part: Option<Vec<trees::Part>>,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("missing collection slot")?;
        match slot.collector.part(&mut self.trees, part) {
            Ok(Some(reply)) => self.reply(io, id, reply),
            Ok(None) => Ok(()),
            Err(why) => self.disconnected(io, id, why),
        }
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
                let (request, asked) = request(caller, incoming);
                self.events.push_back((at, Incoming::Op(request, asked)));
            }
            Complete::Refused(refused) => self.refusals.push((caller, refused)),
        }
        Ok(())
    }

    fn prepare(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("setup for absent sandbox")?;
        let Stage::Preparing(commands) = &mut slot.stage else {
            return Err("unexpected setup reply".into());
        };
        if let Some(command) = commands.pop_front() {
            return match slot.send(&mut self.trees, command) {
                Ok(()) => Ok(()),
                Err(why) => self.disconnected(io, id, why),
            };
        }
        match slot.which {
            Which::Agent(_) => {
                slot.stage = Stage::Prepared;
                slot.by = self.core.teardown_due();
                self.release(io)
            }
            Which::Shared(target) => {
                slot.stage = Stage::Idle(crate::body::Stdin::Unused);
                slot.by = self.core.hard_end();
                self.entries.push(Entry::SharedStarted {
                    target,
                    at: io.now(),
                });
                self.release(io)
            }
            Which::Call(job, ..) => {
                let call = self
                    .callers
                    .get_mut(&Caller::Job(job))
                    .and_then(|binding| binding.pending.take())
                    .ok_or("no call awaiting a target")?;
                self.run_call(io, id, call)
            }
            Which::Lease(lease, ..) => {
                slot.stage = Stage::Lease(leases::Runner::Idle);
                if self
                    .leases
                    .get_mut(&lease)
                    .ok_or("unknown runner")?
                    .prepared()
                {
                    let record = slot.which.record_dir(self.placed.workflow());
                    let logs =
                        std::path::Path::new(&record).join(schema::sandbox::log_dir().as_str());
                    self.trees.push(
                        trees::Key::LeaseLog { slot: id, lease },
                        trees::Task::Prepare(logs),
                    );
                } else {
                    slot.by = self.core.hard_end();
                }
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
        for (&id, slot) in &mut self.slots {
            let Which::Agent(agent) = slot.which else {
                continue;
            };
            if matches!(slot.stage, Stage::Prepared) {
                let role = self.placed.workflow().agent_by_id(agent);
                if let Err(why) = slot.send(&mut self.trees, Command::Start(session::launch(role)))
                {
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

    pub(super) fn reply(&mut self, io: &mut dyn Io, id: u64, reply: Reply) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("reply for absent sandbox")?;
        match (&slot.stage, reply) {
            (Stage::Preparing(_), Reply::Done) => self.prepare(io, id),
            (Stage::Launching { retiring, .. }, Reply::Done) => {
                let retiring = *retiring;
                slot.by = self.core.hard_end();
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
        let Some(id) = self.caller(Caller::Job(job)) else {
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
            Step::Load(payload) => self.reads.submit(io, Load { job, payload })?,
            Step::Compute => self.compute.push_back(job),
            Step::Send(command) => self.send_target(io, job, command)?,
            Step::Session(request, operation) => {
                self.events
                    .push_back((at, Incoming::Op(request, Asked::Body(job, operation))));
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
        let Some(id) = self.caller(Caller::Job(job)) else {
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
        if slot.busy() {
            self.blocked.push_back((job, command));
            return Ok(());
        }
        if let Err(why) = slot.send(&mut self.trees, command) {
            slot.collector.cancel(&mut self.trees);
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
            slot.by = slot.by.min(self.core.teardown_due());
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
            let which = slot.cancel_start(self.core.hard_end())?;
            if matches!(which, Which::Call(..)) {
                self.failure(io, which, "the call stopped during startup".into())?;
            }
            return Ok(());
        }
        if let Stage::Running(call) = &slot.stage {
            self.reads.cancel(io, call.job);
        }
        if slot.collector.busy() {
            if slot.session.pending() {
                slot.session.cancel_tree()?;
            }
            slot.collector.cancel(&mut self.trees);
        }
        let remaining = slot.collections();
        if remaining.is_empty() {
            return self.delete(io, id);
        }
        slot.by = match slot.which {
            Which::Lease(lease, ..) => self.leases[&lease].collect,
            Which::Call(..) if slot.owner.is_none() => self.core.hard_end(),
            _ => self.core.teardown_due(),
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
        if let Err(why) = slot.send(&mut self.trees, Command::Freeze) {
            return self.disconnected(io, id, why);
        }
        self.resume_input(io, id)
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
            if let Err(why) = slot.send(&mut self.trees, Command::Collect(tree)) {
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
        slot.collector.cancel(&mut self.trees);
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
        slot.by = self.core.hard_end();
        if matches!(slot.which, Which::Call(..))
            && slot.owner.is_none()
            && !self.verdict.published()
        {
            // EOF remains readable until the socket is deregistered.
            io.hold_connection(id)
                .context("pausing the judge connection")?;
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
        if let Some(slot) = self.slots.get_mut(&id) {
            slot.collector.buffered.clear();
            slot.collector.following = None;
        }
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
            self.reads.cancel(io, call.job);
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
                    let which = slot.cancel_start(self.core.hard_end())?;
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
