//! Observe the session wire separately from sandboxd. A transport fault can
//! lose a byte even when sandboxd's write succeeded.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::time::Duration;

use schema::frame::{self, Decoder, MAX_BODY_BYTES};
use schema::ir::Name;
use schema::sandbox::op::{CallReply, OpCall, OpReply};
use schema::sandbox::{FromSandbox, ToSandbox};
use stdx::reactor::Interest;

use super::{
    Guest, Memory, Observation, OutputCall, SimulationFault, WINDOW, available, caller, final_ack,
    model,
};

pub(super) struct Gateway {
    pub(super) input: VecDeque<u8>,
    pub(super) output: VecDeque<u8>,
    pub(super) interest: Option<Interest>,
    pub(super) jobs: BTreeSet<u64>,
    pub(super) expected: BTreeMap<u32, model::Expected>,
    read: Decoder<ToSandbox>,
    sent: Decoder<FromSandbox>,
    cut: Option<(Name, usize)>,
    remaining: Option<u64>,
    delivery: Delivery,
    start: Start,
}

enum Delivery {
    Open,
    Eof,
    Stalled,
    Paused(Duration),
}

enum Start {
    Normal,
    Pending(u32),
    Held(Vec<u8>),
}

impl Gateway {
    pub(super) fn new(calls: &[OutputCall]) -> Self {
        // Cut the last call, even when the same grant saved an earlier draft.
        let cut = calls.split_last().map(|(last, earlier)| {
            let skip = earlier.iter().filter(|c| c.grant == last.grant).count();
            (last.grant.clone(), skip)
        });
        Self {
            input: VecDeque::new(),
            output: VecDeque::new(),
            interest: Some(Interest::Read),
            jobs: BTreeSet::new(),
            expected: BTreeMap::new(),
            read: Decoder::default(),
            sent: Decoder::default(),
            cut,
            remaining: None,
            delivery: Delivery::Open,
            start: Start::Normal,
        }
    }
}

// Send deliberately out of protocol, before sandboxd accepts local clients.
pub(super) fn early(output: &mut VecDeque<u8>, call: &OutputCall) -> io::Result<()> {
    let opening = FromSandbox::Op {
        op: 0,
        call: caller::output(call),
        size: call.payload.len() as u64,
    };
    frame::write(output, &opening, &[])?;
    for bytes in call.payload.chunks(MAX_BODY_BYTES) {
        frame::write(output, &FromSandbox::OpData { op: 0 }, bytes)?;
    }
    Ok(())
}

impl Gateway {
    pub(super) fn wake(&self, interest: Interest) -> Option<Duration> {
        if !self.output.is_empty() || matches!(self.delivery, Delivery::Eof) {
            Some(Duration::ZERO)
        } else if interest == Interest::Read || self.input.len() == WINDOW {
            None
        } else {
            match self.delivery {
                Delivery::Open => Some(Duration::ZERO),
                Delivery::Paused(until) => Some(until),
                Delivery::Stalled | Delivery::Eof => None,
            }
        }
    }

    pub(super) fn window(&mut self, now: Duration) -> io::Result<usize> {
        if let Delivery::Paused(until) = self.delivery {
            if until > now {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.delivery = Delivery::Open;
        }
        if self.input.len() == WINDOW {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(WINDOW - self.input.len())
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.output.is_empty() && matches!(self.delivery, Delivery::Eof) {
            return Ok(0);
        }
        available(&mut self.output, buf)
    }

    pub(super) fn ready(&self) -> bool {
        let Some(interest) = self.interest else {
            return false;
        };
        (interest != Interest::Write && !self.input.is_empty())
            || (interest != Interest::Read
                && self.output.len() < WINDOW
                && !matches!(self.delivery, Delivery::Stalled | Delivery::Eof))
    }

    pub(super) fn send(&mut self, bytes: &[u8], memory: &Memory) -> io::Result<usize> {
        let count = bytes.len().min(WINDOW.saturating_sub(self.output.len()));
        if count == 0 || matches!(self.delivery, Delivery::Stalled | Delivery::Eof) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut bytes = &bytes[..count];
        if let Start::Pending(stream) = self.start {
            let Some((FromSandbox::Done { stream: got }, body)) = self.sent.push(&mut bytes)?
            else {
                return Ok(count);
            };
            assert_eq!(got, stream);
            assert_eq!(body, b"");
            self.start = Start::Held(frame::encode(&FromSandbox::Done { stream }, &[])?);
        }
        self.output.extend(bytes);
        if matches!(
            memory.fault.get(),
            Some(SimulationFault::StallOutput | SimulationFault::TruncateOutput)
        ) {
            while let Some((message, body)) = self.sent.push(&mut bytes)? {
                match message {
                    FromSandbox::Op {
                        call: OpCall::Call { grant, .. },
                        size,
                        ..
                    } => {
                        if let Some((target, skip)) = &mut self.cut
                            && grant == *target
                        {
                            if *skip == 0 {
                                self.remaining = Some(size);
                            } else {
                                *skip -= 1;
                            }
                        }
                    }
                    FromSandbox::OpData { .. } => {
                        if let Some(remaining) = &mut self.remaining {
                            *remaining -= body.len() as u64;
                        }
                    }
                    _ => continue,
                }
                if self.remaining == Some(0) {
                    assert_eq!(bytes, b"");
                    self.output.pop_back();
                    self.delivery = if memory.inject(SimulationFault::TruncateOutput) {
                        Delivery::Eof
                    } else {
                        assert!(memory.inject(SimulationFault::StallOutput));
                        Delivery::Stalled
                    };
                    break;
                }
            }
        }
        Ok(count)
    }

    pub(super) fn delay(&mut self, stream: u32) {
        self.start = Start::Pending(stream);
    }

    pub(super) fn pause(&mut self, until: Duration) {
        self.delivery = Delivery::Paused(until);
    }

    pub(super) fn acknowledge(&mut self) {
        if let Start::Held(bytes) = std::mem::replace(&mut self.start, Start::Normal) {
            self.output.extend(bytes);
        }
    }
}

impl Guest {
    pub(super) fn observe(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let gateway = &mut self.gateway;
        while let Some((msg, body)) = gateway.read.push(&mut bytes)? {
            match msg {
                ToSandbox::OpReply { reply, .. } => {
                    if let Some(remaining) = final_ack(&reply) {
                        self.memory.observe(Observation::FinalAck {
                            slot: self.id,
                            remaining,
                        });
                    }
                    if let OpReply::Call(CallReply::Job(job)) = reply {
                        assert!(gateway.jobs.insert(job.job));
                    }
                }
                ToSandbox::JobEnded { job } => {
                    assert!(gateway.jobs.remove(&job));
                    self.memory.observe(Observation::JobEnded(job));
                    if self.agent.as_ref().is_some_and(|agent| agent.waiting(job)) {
                        self.ready.push_back(caller::Local::Completion(job));
                    }
                }
                ToSandbox::ModelResponse {
                    request, status, ..
                } => {
                    assert!(
                        gateway
                            .expected
                            .insert(request, model::Expected::new(status))
                            .is_none()
                    );
                    if let Some(fault @ SimulationFault::PauseGateway(delay)) =
                        self.memory.fault.get()
                        && self.memory.inject(fault)
                    {
                        gateway.pause(self.memory.clock.now().saturating_add(delay));
                    }
                }
                ToSandbox::ModelData { request } => {
                    gateway
                        .expected
                        .get_mut(&request)
                        .ok_or(io::ErrorKind::InvalidData)?
                        .data(&body);
                }
                ToSandbox::ModelEnd { request, cut } => {
                    if let Some(expected) = gateway.expected.get_mut(&request) {
                        expected.end(cut);
                    } else {
                        assert!(cut);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
