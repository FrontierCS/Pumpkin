use decision::{Caller, JobId, Request};
use gateway::{IncomingOp, ReplyTo};
use schema::sandbox::op::OpCall;

use crate::{record, scoped};

pub(super) enum Asked {
    Channel(Caller, ReplyTo, Question),
    Body(JobId, scoped::Operation),
}

pub(super) enum Question {
    Query,
    Status(JobId),
    Call(Vec<u8>),
}

impl Asked {
    pub(super) fn caller(&self) -> Caller {
        match self {
            Self::Channel(caller, ..) => *caller,
            Self::Body(job, _) => Caller::Job(*job),
        }
    }
}

pub(super) fn request(caller: Caller, incoming: IncomingOp) -> (Request, Asked) {
    let IncomingOp {
        call,
        reply,
        payload,
    } = incoming;
    let (request, question) = match call {
        OpCall::Call { grant, arguments } => (
            Request::Call {
                function: grant,
                payload: record::reference(&payload),
                arguments,
            },
            Question::Call(payload),
        ),
        OpCall::Status { job } => (Request::Status { job }, Question::Status(JobId(job))),
        OpCall::Ops => (Request::Ops, Question::Query),
        OpCall::Session { grant, op } => (Request::Session { grant, op }, Question::Query),
    };
    (request, Asked::Channel(caller, reply, question))
}
