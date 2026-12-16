//! Scripted callers send bytes to the same listeners as sandboxctl and
//! model clients.

use std::io;
use std::time::Duration;

use sandboxd::control::wait::{Failure, Wait};
use sandboxd::control::{self, Control};
use sandboxd::driver::Endpoint;
use schema::frame;
use schema::sandbox::op::{
    CallReply, CommandEnd, Last, LeaseState, OpCall, OpReply, Receipt, SessionOp,
};
use schema::sandbox::{ExitStatus, FromSandbox};

use super::super::SessionCommand;
use super::{Guest, Observation, Plan, Script, SimulationCall, SimulationFault, Socket, model};

pub(super) enum Caller {
    Control(Kind, Vec<u8>),
    Model(Box<model::Client>),
    Closed,
}

pub(super) enum Kind {
    Job(Job),
    Op(i32),
    Session,
    Output(usize),
    Inspector,
}

pub(super) struct Job {
    index: usize,
    wait: Wait,
    by: Duration,
    lag: Duration,
}

impl Caller {
    fn job(&self) -> Option<&Job> {
        match self {
            Self::Control(Kind::Job(job), _) => Some(job),
            _ => None,
        }
    }

    // Schedule alternate waiters behind the job notification. The caller
    // itself always issues the wait as soon as it reads the job number.
    pub(super) fn held(&self, jobs: &std::collections::BTreeSet<u64>) -> bool {
        self.job().is_some_and(|call| {
            !call.index.is_multiple_of(2) && call.wait.job().is_some_and(|job| jobs.contains(&job))
        })
    }

    pub(super) fn endpoint(&self) -> Endpoint {
        match self {
            Self::Control(..) => Endpoint::Control,
            Self::Model(_) => Endpoint::Model,
            Self::Closed => unreachable!("closed peers cannot connect"),
        }
    }
}

pub(super) enum Local {
    Begin(i32),
    Closed(Caller),
    Finished(Caller),
    FirstPaused,
}

pub(super) struct Agent {
    pid: i32,
    phase: Phase,
}

enum Phase {
    Jobs { remaining: usize },
    Session(SessionCommand),
    Output,
    Racing,
    Asking,
    Concurrent { remaining: u8 },
}

pub(super) fn output(call: &SimulationCall) -> OpCall {
    OpCall::Call {
        grant: call.grant.clone(),
        arguments: call.arguments.clone(),
    }
}

impl Guest<'_> {
    fn control(&mut self, control: &Control, kind: Kind) -> io::Result<()> {
        let delay = match &kind {
            Kind::Job(Job {
                wait: Wait::Retry(delay),
                ..
            }) => *delay,
            _ => Duration::ZERO,
        };
        self.control_after(control, kind, delay)
    }

    fn control_after(&mut self, control: &Control, kind: Kind, delay: Duration) -> io::Result<()> {
        let file: &[u8] = match (&kind, control) {
            (Kind::Output(0) | Kind::Job(_), Control::Op(_)) if !self.payload.is_empty() => {
                b"/workspace/output"
            }
            (Kind::Output(1..), _) if !self.next_payload.is_empty() => b"/workspace/second",
            _ => &[],
        };
        let bytes = frame::encode(control, file)?;
        let mut socket = Socket::new(bytes, Caller::Control(kind, Vec::new()));
        socket.ready_at = self.memory.clock.now().saturating_add(delay);
        self.connecting.push_back(socket);
        Ok(())
    }

    pub(super) fn sent(&mut self, id: u64) -> io::Result<()> {
        let socket = self.sockets.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        match &socket.caller {
            Caller::Control(Kind::Job(call), _) => {
                let wait = call.wait;
                socket.ready_at = self.memory.clock.now().saturating_add(call.lag);
                if let Wait::Job(job) = wait {
                    let pending = self.gateway.jobs.contains(&job);
                    self.memory.observe(Observation::JobWait { job, pending });
                } else if wait == Wait::Call {
                    // Ask for grants while a different caller owns the turn.
                    self.control(&Control::Op(OpCall::Ops), Kind::Inspector)?;
                }
            }
            Caller::Control(Kind::Output(index), _) => {
                self.memory.observe(Observation::OutputSent {
                    slot: self.id,
                    index: *index,
                });
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, id: u64, bytes: &[u8]) -> io::Result<()> {
        let socket = self.sockets.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        match &mut socket.caller {
            Caller::Closed => return Err(io::ErrorKind::BrokenPipe.into()),
            Caller::Control(_, wire) => wire.extend_from_slice(bytes),
            Caller::Model(client) => {
                let request = client.request;
                let expected = self
                    .gateway
                    .expected
                    .get_mut(&request)
                    .ok_or(io::ErrorKind::InvalidData)?;
                match client.receive(bytes, expected)? {
                    model::Progress::More => {}
                    model::Progress::Head => {
                        if let Some(fault @ SimulationFault::PauseModel(delay)) =
                            self.memory.fault.get()
                            && self.memory.inject(fault)
                        {
                            socket.ready_at = self.memory.clock.now().saturating_add(delay);
                            if request == 0 {
                                self.ready.push_back(Local::FirstPaused);
                            }
                        }
                    }
                    model::Progress::FirstData => {
                        self.memory.interrupt(SimulationFault::InterruptModel);
                        if self.memory.inject(SimulationFault::ExtraModelData) {
                            frame::write(
                                &mut self.gateway.output,
                                &FromSandbox::ModelData { request },
                                b"unexpected",
                            )?;
                        }
                        if self.memory.inject(SimulationFault::ExitDuringModel) {
                            let pid = self.agent.as_ref().ok_or(io::ErrorKind::InvalidData)?.pid;
                            self.exit(pid, ExitStatus::Code(1));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn next_wait(&self) -> Option<Duration> {
        self.connecting
            .iter()
            .chain(self.sockets.values())
            .filter_map(|socket| socket.caller.job().map(|job| job.by))
            .min()
    }

    pub(super) fn expire_wait(&mut self) {
        let now = self.memory.clock.now();
        let expired = |socket: &Socket| {
            socket
                .caller
                .job()
                .filter(|job| job.by <= now)
                .map(|job| job.wait)
        };
        let (wait, why) = if let Some(wait) = self.sockets.values().find_map(expired) {
            (wait, Failure::ReplyTimeout)
        } else if let Some(wait) = self.connecting.iter().find_map(expired) {
            let why = if matches!(wait, Wait::Retry(_)) {
                Failure::BusyTimeout
            } else {
                Failure::ConnectTimeout
            };
            (wait, why)
        } else {
            return;
        };
        self.fail_wait(wait, why);
    }

    fn fail_wait(&mut self, wait: Wait, why: Failure) {
        let (code, message) = wait.failed(why);
        self.memory.observe(Observation::WaitFailed {
            job: wait.job(),
            message,
        });
        let Some(agent) = &self.agent else {
            unreachable!("a waiting client has a live agent")
        };
        self.exit(agent.pid, ExitStatus::Code(i32::from(code)));
    }

    pub(super) fn caller(
        &mut self,
        event: Local,
        script: &mut Script,
        replies: &mut Vec<OpReply>,
    ) -> io::Result<()> {
        let graceful = matches!(event, Local::Finished(_));
        match event {
            Local::Begin(pid) => self.begin(pid, script),
            Local::Closed(Caller::Control(kind, wire)) => {
                let reply = match decode(&wire) {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(why)) => {
                        return self.local_refusal(kind, why, script);
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::UnexpectedEof
                            && let Kind::Job(job) = kind =>
                    {
                        self.fail_wait(job.wait, Failure::NoReply(error.to_string()));
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                self.gateway.acknowledge();
                match kind {
                    Kind::Inspector => {
                        assert!(matches!(reply, OpReply::Ops(_)));
                        self.memory.observe(Observation::InspectorRead(self.id));
                        self.join(script)?;
                    }
                    Kind::Output(index) => {
                        let receipt = match &reply {
                            OpReply::Call(CallReply::Output(output)) => Some(output.returned),
                            OpReply::Refused { .. } => None,
                            _ => return Err(io::ErrorKind::InvalidData.into()),
                        };
                        self.output_reply(index, receipt, script)?;
                    }
                    Kind::Op(pid) => self.next_op(pid, script)?,
                    Kind::Job(job) => self.job_reply(job, &reply, script)?,
                    Kind::Session => self.session_reply(&reply, script)?,
                }
                replies.push(reply);
                Ok(())
            }
            Local::FirstPaused => {
                let Plan::Model(model) = &script.plan else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                if model.attempts == 2 {
                    let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
                    agent.phase = Phase::Concurrent { remaining: 3 };
                    self.connecting.push_back(model::Client::ask(model, 1)?);
                    self.control(&Control::Op(OpCall::Ops), Kind::Inspector)?;
                }
                Ok(())
            }
            Local::Closed(Caller::Model(client)) | Local::Finished(Caller::Model(client)) => {
                self.done(*client, script, graceful)
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn begin(&mut self, pid: i32, script: &mut Script) -> io::Result<()> {
        match &script.plan {
            Plan::Ops(_) => self.next_op(pid, script),
            Plan::Work { requests, .. } if !requests.jobs.is_empty() => {
                // A second caller asks for grants alongside each job.
                self.agent = Some(Agent {
                    pid,
                    phase: Phase::Jobs {
                        remaining: requests.jobs.len() * 2,
                    },
                });
                self.start_job(script, 0)
            }
            _ => self.session(pid, script),
        }
    }

    fn next_op(&mut self, pid: i32, script: &mut Script) -> io::Result<()> {
        let Plan::Ops(steps) = &mut script.plan else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        match steps.pop_front() {
            Some((delay, op)) => self.control_after(&Control::Op(op), Kind::Op(pid), delay),
            None => self.outputs(pid, script),
        }
    }

    fn join(&mut self, script: &mut Script) -> io::Result<()> {
        let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let pid = agent.pid;
        match &mut agent.phase {
            Phase::Jobs { remaining } => {
                *remaining -= 1;
                if *remaining == 0 {
                    self.session(pid, script)?;
                }
                Ok(())
            }
            Phase::Concurrent { .. } => self.received(script),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn done(
        &mut self,
        client: model::Client,
        script: &mut Script,
        graceful: bool,
    ) -> io::Result<()> {
        let Plan::Model(model) = &script.plan else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let request = client.request;
        let bytes = client.bytes;
        let status = client.finish(self.gateway.expected.get(&request), graceful);
        self.memory.observe(Observation::ModelRead {
            request,
            complete: status.is_some(),
            bytes,
        });
        let agent = self.agent.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        if matches!(agent.phase, Phase::Concurrent { .. }) {
            if request == 1 {
                assert!(status.is_some_and(|s| s.is_success()));
            }
            return self.received(script);
        }
        if status.is_some_and(|s| s.is_success()) {
            self.received(script)
        } else if status.is_none_or(|s| s.as_u16() >= 500) && request + 1 < model.attempts {
            self.connecting
                .push_back(model::Client::ask(model, request + 1)?);
            Ok(())
        } else {
            self.exit(agent.pid, ExitStatus::Code(1));
            Ok(())
        }
    }

    fn received(&mut self, script: &mut Script) -> io::Result<()> {
        let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        match &mut agent.phase {
            Phase::Concurrent { remaining } if *remaining > 1 => {
                *remaining -= 1;
                return Ok(());
            }
            Phase::Concurrent { remaining: 1 } | Phase::Asking => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        let pid = agent.pid;
        self.advance(pid, script, 1, 0)
    }

    fn advance(
        &mut self,
        pid: i32,
        script: &mut Script,
        index: usize,
        code: i32,
    ) -> io::Result<()> {
        let Some(call) = script.outputs.get_mut(index) else {
            self.exit(pid, ExitStatus::Code(code));
            return Ok(());
        };
        self.next_payload = std::mem::take(&mut call.payload).into();
        self.agent = Some(Agent {
            pid,
            phase: if matches!(script.plan, Plan::Race) {
                Phase::Racing
            } else {
                Phase::Output
            },
        });
        let delay = match script.plan {
            Plan::Direct(delay) => delay,
            _ => Duration::ZERO,
        };
        self.control_after(&Control::Op(output(call)), Kind::Output(index), delay)
    }

    fn session(&mut self, pid: i32, script: &mut Script) -> io::Result<()> {
        let Plan::Work { requests, .. } = &mut script.plan else {
            return self.outputs(pid, script);
        };
        let Some(command) = requests.session.take() else {
            return self.outputs(pid, script);
        };
        let grant = command.grant.clone();
        self.agent = Some(Agent {
            pid,
            phase: Phase::Session(command),
        });
        let op = SessionOp::Open {
            instance_seconds: None,
        };
        self.control(&Control::Op(OpCall::Session { grant, op }), Kind::Session)
    }

    fn session_reply(&mut self, reply: &OpReply, script: &mut Script) -> io::Result<()> {
        let Some(Agent {
            pid,
            phase: Phase::Session(command),
        }) = &self.agent
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let op = match reply {
            OpReply::Lease(accepted) => Some(SessionOp::Status {
                lease: accepted.lease,
            }),
            OpReply::LeaseStatus(status) => {
                let lease = status.lease;
                match status.state {
                    LeaseState::Starting | LeaseState::Running | LeaseState::Closing => {
                        Some(SessionOp::Status { lease })
                    }
                    LeaseState::Closed => return self.outputs(*pid, script),
                    LeaseState::Ready => match &status.last {
                        None => Some(SessionOp::Run {
                            lease,
                            container: command.container.clone(),
                            argv: command.argv.clone(),
                            timeout_seconds: None,
                        }),
                        Some(Last::Command(result))
                            if result.end == Some(CommandEnd::Exited(ExitStatus::Code(0))) =>
                        {
                            Some(SessionOp::Close { lease })
                        }
                        _ => None,
                    },
                    LeaseState::Expired | LeaseState::Failed => None,
                }
            }
            OpReply::Refused { .. } => None,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let Some(op) = op else {
            self.exit(*pid, ExitStatus::Code(1));
            return Ok(());
        };
        let delay = if matches!(op, SessionOp::Status { .. }) {
            Duration::from_millis(10)
        } else {
            Duration::ZERO
        };
        self.control_after(
            &Control::Op(OpCall::Session {
                grant: command.grant.clone(),
                op,
            }),
            Kind::Session,
            delay,
        )
    }

    fn outputs(&mut self, pid: i32, script: &mut Script) -> io::Result<()> {
        self.gateway.outputs(&script.outputs);
        let Some(first) = script.outputs.first_mut() else {
            self.exit(pid, ExitStatus::Code(0));
            return Ok(());
        };
        self.payload = std::mem::take(&mut first.payload).into();
        self.control(&Control::Op(output(first)), Kind::Output(0))?;
        if matches!(script.plan, Plan::Race) {
            return self.advance(pid, script, 1, 0);
        }
        self.agent = Some(Agent {
            pid,
            phase: Phase::Output,
        });
        Ok(())
    }

    fn local_refusal(
        &mut self,
        kind: Kind,
        message: String,
        script: &mut Script,
    ) -> io::Result<()> {
        let record = |message| {
            self.memory.observe(Observation::LocalRefusal {
                slot: self.id,
                message,
            });
        };
        match kind {
            Kind::Job(job) => {
                self.fail_wait(job.wait, Failure::Rejected(message));
                Ok(())
            }
            Kind::Output(index) => {
                record(message);
                self.output_reply(index, None, script)
            }
            Kind::Op(pid) => {
                record(message);
                self.next_op(pid, script)
            }
            Kind::Session | Kind::Inspector => Err(io::Error::other(message)),
        }
    }

    fn output_reply(
        &mut self,
        index: usize,
        receipt: Option<Receipt>,
        script: &mut Script,
    ) -> io::Result<()> {
        self.memory.observe(Observation::OutputRead {
            slot: self.id,
            index,
            receipt,
        });
        let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let pid = agent.pid;
        match agent.phase {
            Phase::Racing => agent.phase = Phase::Output,
            Phase::Output if matches!(script.plan, Plan::Race) => {
                self.exit(pid, ExitStatus::Code(0));
            }
            Phase::Output => {
                if index == 0
                    && receipt == Some(Receipt::Stored)
                    && let Plan::Model(model) = &script.plan
                {
                    agent.phase = Phase::Asking;
                    self.connecting.push_back(model::Client::ask(model, 0)?);
                } else {
                    self.advance(pid, script, index + 1, i32::from(receipt.is_none()))?;
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }

    fn start_job(&mut self, script: &mut Script, index: usize) -> io::Result<()> {
        let Plan::Work { requests, wait } = &mut script.plan else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let Some(call) = requests.jobs.get_mut(index) else {
            return Ok(());
        };
        self.payload = std::mem::take(&mut call.payload).into();
        let by = self.memory.clock.now().saturating_add(*wait);
        let lag = match self.memory.fault.get() {
            Some(fault @ SimulationFault::PauseJobReply(delay)) if self.memory.inject(fault) => {
                delay
            }
            _ => Duration::ZERO,
        };
        self.job_request(
            call,
            Job {
                index,
                wait: Wait::Call,
                by,
                lag,
            },
        )
    }

    fn job_request(&mut self, call: &SimulationCall, job: Job) -> io::Result<()> {
        let request = match job.wait {
            Wait::Call | Wait::Retry(_) => Control::Op(output(call)),
            Wait::Job(job) => Control::Wait { job },
        };
        self.control(&request, Kind::Job(job))
    }

    fn job_reply(&mut self, mut job: Job, reply: &OpReply, script: &mut Script) -> io::Result<()> {
        if let Some(next) = job.wait.advance(reply).map_err(io::Error::other)? {
            let Plan::Work { requests, .. } = &script.plan else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            let index = job.index;
            job.wait = next;
            self.job_request(&requests.jobs[index], job)?;
            if let Wait::Job(job) = next {
                self.memory.observe(Observation::JobRead(job));
                self.start_job(script, index + 1)?;
            }
            return Ok(());
        }
        let code = control::exit_code(reply);
        if code == 0 {
            if !matches!(job.wait, Wait::Job(_)) {
                return Err(io::Error::other("the script expected a job grant"));
            }
            return self.join(script);
        }
        let pid = self.agent.as_ref().ok_or(io::ErrorKind::InvalidData)?.pid;
        self.exit(pid, ExitStatus::Code(i32::from(code)));
        Ok(())
    }
}

fn decode(mut bytes: &[u8]) -> io::Result<Result<OpReply, String>> {
    let reply = control::read_reply(&mut bytes)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    if !bytes.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(reply)
}
