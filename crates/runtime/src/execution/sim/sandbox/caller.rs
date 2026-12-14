//! Scripted callers send bytes to the same listeners as sandboxctl and
//! model clients. The script advances only after reading a local response.

use std::collections::BTreeMap;
use std::io;

use sandboxd::control::{self, Control};
use sandboxd::driver::Endpoint;
use schema::frame;
use schema::ir::Name;
use schema::sandbox::op::{CallReply, JobState, OpCall, OpReply, Receipt, SubmissionReply};
use schema::sandbox::{ExitStatus, FromSandbox};

use super::{Guest, Observation, Plan, Script, SimulationFault, Socket, model};

pub(super) enum Caller {
    Control(Kind, Vec<u8>),
    Model(Box<model::Client>),
    Closed,
}

pub(super) enum Kind {
    Job,
    Wait(u64),
    Submission,
    Inspector,
}

impl Caller {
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
    Completion(u64),
    Closed(Caller),
    Finished(Caller),
    FirstPaused,
}

pub(super) struct Agent {
    pid: i32,
    phase: Phase,
}

impl Agent {
    pub(super) fn waiting(&self, job: u64) -> bool {
        matches!(self.phase, Phase::Waiting(_, expected) if job == expected)
    }
}

struct Job {
    index: usize,
    inspected: bool,
}

enum Phase {
    Calling(Job),
    Waiting(Job, u64),
    Checking(Job, u64),
    Inspecting(usize),
    Submitting,
    Asking,
    Concurrent { remaining: u8 },
}

pub(super) fn submission(script: &Script, finalize: bool) -> OpCall {
    OpCall::Call {
        grant: script.grant.clone(),
        arguments: BTreeMap::from([(Name::from_static("finalize"), finalize.to_string())]),
    }
}

impl Guest {
    fn control(&mut self, control: &Control, kind: Kind) -> io::Result<()> {
        let file = if matches!(kind, Kind::Submission | Kind::Job) && !self.payload.is_empty() {
            b"/workspace/submission".as_slice()
        } else {
            &[]
        };
        let bytes = frame::encode(control, file)?;
        self.connecting
            .push_back(Socket::new(bytes, Caller::Control(kind, Vec::new())));
        Ok(())
    }

    pub(super) fn sent(&mut self, id: u64) -> io::Result<()> {
        match &self.sockets[&id].caller {
            // Ask for grants while a different caller owns the turn.
            Caller::Control(Kind::Job, _) => {
                self.control(&Control::Op(OpCall::Ops), Kind::Inspector)?;
            }
            Caller::Control(Kind::Wait(job), _) => {
                let pending = self.gateway.jobs.contains(job);
                self.memory
                    .observe(Observation::JobWait { job: *job, pending });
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
                            socket.writable = self.memory.clock.now().saturating_add(delay);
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

    pub(super) fn caller(
        &mut self,
        event: Local,
        script: &Script,
        replies: &mut Vec<OpReply>,
    ) -> io::Result<()> {
        let graceful = matches!(event, Local::Finished(_));
        match event {
            Local::Begin(pid) => self.next(pid, 0, script),
            Local::Completion(job) => {
                let Some(Agent {
                    pid,
                    phase: Phase::Waiting(call, expected),
                }) = self.agent.take()
                else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                assert_eq!(expected, job);
                self.agent = Some(Agent {
                    pid,
                    phase: Phase::Checking(call, job),
                });
                self.control(&Control::Wait { job }, Kind::Wait(job))
            }
            Local::Closed(Caller::Control(kind, wire)) => {
                let reply = decode(&wire)?;
                self.gateway.acknowledge();
                if matches!(kind, Kind::Inspector) {
                    assert!(matches!(reply, OpReply::Ops(_)));
                    self.memory.observe(Observation::InspectorRead(self.id));
                    self.inspected(script)?;
                } else {
                    self.receipt(&reply, script)?;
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

    // A partial reply can let another caller read first. Join the
    // inspector and job before submitting or launching the next pair.
    fn inspected(&mut self, script: &Script) -> io::Result<()> {
        let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        match &mut agent.phase {
            Phase::Calling(call) | Phase::Waiting(call, _) | Phase::Checking(call, _) => {
                assert!(!call.inspected);
                call.inspected = true;
                Ok(())
            }
            Phase::Inspecting(index) => {
                let pid = agent.pid;
                let next = *index + 1;
                self.next(pid, next, script)
            }
            Phase::Concurrent { .. } => self.received(script),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn done(&mut self, client: model::Client, script: &Script, graceful: bool) -> io::Result<()> {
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

    fn received(&mut self, script: &Script) -> io::Result<()> {
        let agent = self.agent.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        match &mut agent.phase {
            Phase::Concurrent { remaining } if *remaining > 1 => {
                *remaining -= 1;
                return Ok(());
            }
            Phase::Concurrent { remaining: 1 } | Phase::Asking => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        agent.phase = Phase::Submitting;
        self.control(&Control::Op(submission(script, true)), Kind::Submission)
    }

    fn next(&mut self, pid: i32, index: usize, script: &Script) -> io::Result<()> {
        if let Plan::Jobs(grants) = &script.plan
            && let Some(grant) = grants.get(index)
        {
            self.agent = Some(Agent {
                pid,
                phase: Phase::Calling(Job {
                    index,
                    inspected: false,
                }),
            });
            let call = OpCall::Call {
                grant: grant.clone(),
                arguments: BTreeMap::new(),
            };
            return self.control(&Control::Op(call), Kind::Job);
        }
        self.agent = Some(Agent {
            pid,
            phase: Phase::Submitting,
        });
        let call = submission(script, !matches!(script.plan, Plan::Model(_)));
        self.control(&Control::Op(call), Kind::Submission)
    }

    fn receipt(&mut self, reply: &OpReply, script: &Script) -> io::Result<()> {
        let Agent { pid, phase } = self.agent.take().ok_or(io::ErrorKind::InvalidData)?;
        match (phase, reply) {
            (Phase::Calling(call), OpReply::Call(CallReply::Job(response))) => {
                // Ask immediately on even calls. On odd calls wait for
                // completion unless it already beat the admission reply.
                let job = response.job;
                self.memory.observe(Observation::JobRead(job));
                let phase = if call.index.is_multiple_of(2) || !self.gateway.jobs.contains(&job) {
                    self.control(&Control::Wait { job }, Kind::Wait(job))?;
                    Phase::Checking(call, job)
                } else {
                    Phase::Waiting(call, job)
                };
                self.agent = Some(Agent { pid, phase });
            }
            (Phase::Checking(call, job), OpReply::Status(status)) if status.job == job => {
                match status.state {
                    JobState::Queued | JobState::Running => {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    JobState::Completed { .. } if call.inspected => {
                        self.next(pid, call.index + 1, script)?;
                    }
                    JobState::Completed { .. } => {
                        self.agent = Some(Agent {
                            pid,
                            phase: Phase::Inspecting(call.index),
                        });
                    }
                    JobState::Errored { .. } => self.exit(pid, ExitStatus::Code(2)),
                }
            }
            (
                Phase::Submitting,
                OpReply::Call(CallReply::Submission(SubmissionReply { returned, .. })),
            ) => {
                if *returned == Receipt::Stored
                    && let Plan::Model(model) = &script.plan
                {
                    self.agent = Some(Agent {
                        pid,
                        phase: Phase::Asking,
                    });
                    self.connecting.push_back(model::Client::ask(model, 0)?);
                } else {
                    self.exit(
                        pid,
                        ExitStatus::Code(i32::from(*returned != Receipt::Accepted)),
                    );
                }
            }
            (_, OpReply::Refused { .. }) => self.exit(pid, ExitStatus::Code(1)),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }
}

fn decode(mut bytes: &[u8]) -> io::Result<OpReply> {
    let reply = control::read_reply(&mut bytes)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    if !bytes.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    reply.map_err(io::Error::other)
}
