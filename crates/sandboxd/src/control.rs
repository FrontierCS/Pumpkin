//! Local callers wait for jobs without taking the turn that carries one op.

use std::collections::{BTreeMap, VecDeque};
use std::io;

use schema::frame;
use schema::sandbox::MAX_OP_PAYLOAD_BYTES;
use schema::sandbox::op::{
    CallReply, JobState, OpCall, OpReply, OutputReply, Receipt, StatusReply, WireReply,
};
use serde::{Deserialize, Serialize};

pub mod wait;

/// Check both the advertised size at open and the bytes read. The file can grow.
pub fn check_payload(path: &[u8], bytes: u64) -> Result<(), String> {
    if bytes > MAX_OP_PAYLOAD_BYTES {
        let path = String::from_utf8_lossy(path);
        return Err(format!(
            "{path} holds more than {MAX_OP_PAYLOAD_BYTES} bytes: send at most that"
        ));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    Op(OpCall),
    Wait { job: u64 },
}

pub fn exit_code(reply: &OpReply) -> u8 {
    match reply {
        OpReply::Ops(_) | OpReply::Call(_) | OpReply::Lease(_) | OpReply::LeaseStatus(_) => 0,
        OpReply::Status(StatusReply { state, .. }) => match state {
            JobState::Queued | JobState::Running | JobState::Completed { .. } => 0,
            JobState::Errored { .. } => 2,
        },
        OpReply::Refused { .. } => 1,
    }
}

pub fn read_reply(reader: &mut impl io::Read) -> io::Result<Option<Result<OpReply, String>>> {
    let Some((reply, body)) = frame::read::<Result<WireReply, String>>(reader)? else {
        return Ok(None);
    };
    let mut data = body.as_slice();
    let answer = match reply {
        Ok(reply) => {
            Ok(reply.try_map_return(|_| serde_json::from_slice(std::mem::take(&mut data)))?)
        }
        Err(why) => Err(why),
    };
    if !data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected op reply body",
        ));
    }
    Ok(Some(answer))
}

// A slow local reader can hold its whole result until the last byte is written.
// Reserve a full body before sending another status, leaving other calls eligible.
const RESULT_BYTES: usize = 8 << 20;

#[derive(Default)]
pub(crate) struct Turns {
    held: usize,
    jobs: BTreeMap<u64, Vec<u64>>,
    queued: VecDeque<Queued>,
    next: u32,
    sent: Option<u64>,
}

pub(crate) struct Queued {
    pub(crate) client: u64,
    pub(crate) call: OpCall,
    pub(crate) path: Vec<u8>,
}

impl Turns {
    pub(crate) fn queue(
        &mut self,
        client: u64,
        request: Control,
        path: Vec<u8>,
    ) -> Result<(), String> {
        let call = match request {
            Control::Op(call) => call,
            Control::Wait { job } => {
                if !path.is_empty() {
                    return Err("a wait takes no body".into());
                }
                if let Some(waiting) = self.jobs.get_mut(&job) {
                    waiting.push(client);
                    return Ok(());
                }
                OpCall::Status { job }
            }
        };
        self.queued.push_back(Queued { client, call, path });
        Ok(())
    }

    pub(crate) fn cancel(&mut self, id: u64) {
        // A caller that left after sending keeps its turn through the reply.
        self.queued.retain(|c| c.client != id);
        for waiting in self.jobs.values_mut() {
            waiting.retain(|&client| client != id);
        }
    }

    pub(crate) fn hold(&mut self, bytes: usize) -> io::Result<()> {
        if self.held + bytes > RESULT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the gateway exceeded the result budget",
            ));
        }
        self.held += bytes;
        Ok(())
    }

    pub(crate) fn release_bytes(&mut self, bytes: usize) {
        self.held -= bytes;
    }

    pub(crate) fn ready(&self) -> bool {
        self.eligible().is_some()
    }

    pub(crate) fn take(&mut self) -> Option<Queued> {
        self.queued.remove(self.eligible()?)
    }

    fn eligible(&self) -> Option<usize> {
        if self.sent.is_some() {
            return None;
        }
        let room = self.held + frame::MAX_BODY_BYTES <= RESULT_BYTES;
        self.queued
            .iter()
            .position(|next| room || !matches!(next.call, OpCall::Status { .. }))
    }

    pub(crate) fn number(&self) -> u32 {
        self.next
    }

    pub(crate) fn sent(&mut self, id: u64) {
        assert!(self.sent.replace(id).is_none());
    }

    pub(crate) fn reply(&mut self, op: u32, reply: &WireReply) -> io::Result<u64> {
        let Some(id) = self.sent.take_if(|_| self.next == op) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the gateway broke the protocol: it answered op {op}, which is not in flight"
                ),
            ));
        };
        self.next = self.next.wrapping_add(1);
        match reply {
            OpReply::Call(CallReply::Job(admitted)) => {
                self.jobs.entry(admitted.job).or_default();
            }
            OpReply::Call(CallReply::Output(OutputReply {
                returned: Receipt::Accepted,
                ..
            })) => {
                for (job, waiting) in std::mem::take(&mut self.jobs) {
                    self.release(job, waiting);
                }
            }
            _ => {}
        }
        Ok(id)
    }

    pub(crate) fn ended(&mut self, job: u64) {
        if let Some(waiting) = self.jobs.remove(&job) {
            self.release(job, waiting);
        }
    }

    fn release(&mut self, job: u64, waiting: Vec<u64>) {
        self.queued.extend(waiting.into_iter().map(|client| Queued {
            client,
            call: OpCall::Status { job },
            path: Vec::new(),
        }));
    }
}

#[test]
fn cancelled_callers_and_finalized_jobs_leave_the_turn_free() -> io::Result<()> {
    use schema::sandbox::op::{JobReply, Remaining};

    let mut turns = Turns::default();
    let ops = || Control::Op(OpCall::Ops);
    turns.queue(1, ops(), vec![]).unwrap();
    turns.cancel(1);
    assert!(!turns.ready());
    turns.queue(2, ops(), vec![]).unwrap();
    assert_eq!(turns.take().unwrap().client, 2);
    turns.sent(2);
    turns.cancel(2);
    turns.queue(3, ops(), vec![]).unwrap();
    assert!(turns.take().is_none());
    let admitted = |job| {
        OpReply::Call(CallReply::Job(JobReply {
            job,
            remaining: Remaining {
                calls: None,
                seconds: None,
            },
        }))
    };
    assert!(turns.reply(1, &admitted(7)).is_err());
    assert_eq!(turns.reply(0, &admitted(7))?, 2);
    assert!(turns.reply(0, &admitted(7)).is_err());
    assert_eq!(turns.take().unwrap().client, 3);
    turns.sent(3);
    turns.reply(1, &admitted(8))?;
    for id in 4..7 {
        turns
            .queue(
                id,
                Control::Wait {
                    job: if id == 4 { 7 } else { 8 },
                },
                vec![],
            )
            .unwrap();
    }
    turns.cancel(5);
    assert!(!turns.ready());
    turns.ended(7);
    assert_eq!(turns.take().unwrap().client, 4);
    turns.sent(4);
    let receipt = |returned| {
        OpReply::Call(CallReply::Output(OutputReply {
            returned,
            remaining_seconds: 1,
        }))
    };
    turns.reply(2, &receipt(Receipt::Stored))?;
    assert!(!turns.ready());
    turns.queue(7, ops(), vec![]).unwrap();
    assert_eq!(turns.take().unwrap().client, 7);
    turns.sent(7);
    turns.reply(3, &receipt(Receipt::Accepted))?;
    assert_eq!(turns.take().unwrap().client, 6);
    turns.ended(8);
    assert!(!turns.ready());
    Ok(())
}
