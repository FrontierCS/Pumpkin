//! The ops a session's owner is handed.

use schema::sandbox::op::OpCall;
use schema::sandbox::{MAX_OP_PAYLOAD_BYTES, OpPayloadLimit};

use crate::{IncomingOp, RefusedOp, ReplyTo, broke};

#[derive(Debug)]
pub enum Complete {
    Op(IncomingOp),
    Refused(RefusedOp),
}

#[derive(Default)]
pub(super) enum Receiver {
    #[default]
    Idle,
    Reading(Assembly),
    Reply(u32),
}

pub(super) struct Assembly {
    number: u32,
    call: OpCall,
    // The payload's bytes still to arrive: the op is whole once none are.
    due: u64,
    payload: Payload,
}

enum Payload {
    Kept(Vec<u8>),
    // The limit is the session's, not the protocol's, so a payload past it is no break: its bytes
    // arrive and are dropped, and the op is refused only once all have, so that the sandbox's next
    // op follows it whole.
    Dropped { size: u64, limit: OpPayloadLimit },
}

impl Receiver {
    pub(super) fn open(
        &mut self,
        session: u64,
        limit: Option<OpPayloadLimit>,
        number: u32,
        call: OpCall,
        size: u64,
    ) -> Result<Option<Complete>, String> {
        let Some(limit) = limit else {
            return Err(broke(&format!(
                "it opened op {number}, but the session takes no ops"
            )));
        };
        if let Self::Reading(Assembly {
            number: in_flight, ..
        })
        | Self::Reply(in_flight) = self
        {
            return Err(broke(&format!(
                "it opened op {number} while op {in_flight} is in flight"
            )));
        }
        let payload = payload(number, &call, size, limit)?;
        let assembly = Assembly {
            number,
            call,
            due: size,
            payload,
        };
        Ok(self.receive(session, assembly))
    }

    pub(super) fn data(
        &mut self,
        session: u64,
        number: u32,
        bytes: &[u8],
    ) -> Result<Option<Complete>, String> {
        let mut assembly = match std::mem::take(self) {
            Self::Reading(assembly) if assembly.number == number => assembly,
            _ => {
                return Err(broke(&format!(
                    "it sent data for op {number}, which is not open"
                )));
            }
        };
        let len = bytes.len() as u64;
        let Some(due) = assembly.due.checked_sub(len) else {
            return Err(broke(&format!(
                "it sent {len} bytes of op {number}'s payload, past its size: {} were left",
                assembly.due
            )));
        };
        assembly.due = due;
        match &mut assembly.payload {
            Payload::Kept(payload) => payload.extend_from_slice(bytes),
            Payload::Dropped { .. } => {}
        }
        Ok(self.receive(session, assembly))
    }

    fn receive(&mut self, session: u64, assembly: Assembly) -> Option<Complete> {
        if assembly.due != 0 {
            *self = Self::Reading(assembly);
            return None;
        }
        let Assembly {
            number,
            call,
            payload,
            ..
        } = assembly;
        *self = Self::Reply(number);
        let reply = ReplyTo { session, number };
        Some(match payload {
            Payload::Kept(payload) => Complete::Op(IncomingOp {
                call,
                payload,
                reply,
            }),
            Payload::Dropped { size, limit } => Complete::Refused(RefusedOp {
                reply,
                call,
                size,
                payload_limit: limit,
            }),
        })
    }
}

fn payload(
    number: u32,
    call: &OpCall,
    size: u64,
    limit: OpPayloadLimit,
) -> Result<Payload, String> {
    if size > MAX_OP_PAYLOAD_BYTES {
        return Err(broke(&format!(
            "it opened op {number} with a payload of {size} bytes, more than the protocol's \
             {MAX_OP_PAYLOAD_BYTES}"
        )));
    }
    if size > 0 && !call.takes_payload() {
        return Err(broke(&format!(
            "it opened op {number} with a payload of {size} bytes, for a call that takes none"
        )));
    }
    if size > limit.bytes() {
        return Ok(Payload::Dropped { size, limit });
    }
    let Ok(capacity) = usize::try_from(size) else {
        unreachable!(
            "a payload of {size} bytes overflows a usize, though it is at most the limit, which \
             is at most `MAX_OP_PAYLOAD_BYTES`, 64 MiB (an `OpPayloadLimit` holds no more), which \
             fits the usize of every Linux target, of 32 bits or more"
        )
    };
    Ok(Payload::Kept(Vec::with_capacity(capacity)))
}
