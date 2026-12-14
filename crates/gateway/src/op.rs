//! The ops a session's owner is handed.

use std::collections::BTreeMap;

use schema::ir::Name;
use schema::sandbox::op::{OpCall, SessionOp};
use schema::sandbox::{MAX_OP_PAYLOAD_BYTES, OpPayloadLimit};

use crate::{IncomingOp, RefusedOp, broke};

/// What an op asks of the session's owner: an [`OpCall`], with the payload that a function's call
/// takes, of at most the session's limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// See [`OpCall::Ops`].
    Ops,
    /// See [`OpCall::Call`], whose payload is `payload`.
    Call {
        function: Name,
        arguments: BTreeMap<Name, String>,
        payload: Vec<u8>,
    },
    /// See [`OpCall::Status`].
    Status { job: u64 },
    /// See [`OpCall::Session`].
    Session { grant: Name, op: SessionOp },
}

fn whole(call: OpCall, payload: Vec<u8>) -> Op {
    match call {
        OpCall::Ops => Op::Ops,
        OpCall::Call { grant, arguments } => Op::Call {
            function: grant,
            arguments,
            payload,
        },
        OpCall::Status { job } => Op::Status { job },
        OpCall::Session { grant, op } => Op::Session { grant, op },
    }
}

#[derive(Debug)]
pub enum Complete {
    Op(IncomingOp),
    Refused(RefusedOp),
}

#[derive(Default)]
pub(super) struct Receiver {
    open: Option<Assembly>,
}

struct Assembly {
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
        in_flight: &mut Option<u32>,
        number: u32,
        call: OpCall,
        size: u64,
    ) -> Result<Option<Complete>, String> {
        let Some(limit) = limit else {
            return Err(broke(&format!(
                "it opened op {number}, but the session takes no ops"
            )));
        };
        if let Some(in_flight) = *in_flight {
            return Err(broke(&format!(
                "it opened op {number} while op {in_flight} is in flight"
            )));
        }
        let payload = payload(number, &call, size, limit)?;
        *in_flight = Some(number);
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
        let Some(mut assembly) = self.open.take().filter(|open| open.number == number) else {
            return Err(broke(&format!(
                "it sent data for op {number}, which is not open"
            )));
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
            self.open = Some(assembly);
            return None;
        }
        let Assembly {
            number,
            call,
            payload,
            ..
        } = assembly;
        Some(match payload {
            Payload::Kept(payload) => Complete::Op(IncomingOp {
                session,
                number,
                op: whole(call, payload),
            }),
            Payload::Dropped { size, limit } => Complete::Refused(RefusedOp {
                session,
                number,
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
