//! The driver's end of the sandbox protocol. A [channel](channel::Channel) checks
//! the order and size of incoming messages. The driver owns the connection,
//! deadlines and authorization of each request.

use models::Models;
pub use op::Complete;
use schema::sandbox::op::OpCall;
use schema::sandbox::{FromSandbox, OpPayloadLimit};

pub mod channel;
mod models;
mod op;

#[derive(Debug)]
#[must_use = "answer the op before accepting another on this channel"]
pub struct IncomingOp {
    pub call: OpCall,
    pub payload: Vec<u8>,
    pub reply: ReplyTo,
}

#[derive(Debug)]
#[must_use = "answer the op before accepting another on this channel"]
pub struct ReplyTo {
    session: u64,
    number: u32,
}

#[derive(Debug)]
#[must_use = "send the refusal before accepting another op on this channel"]
pub struct RefusedOp {
    reply: ReplyTo,
    call: OpCall,
    size: u64,
    payload_limit: OpPayloadLimit,
}

impl RefusedOp {
    pub fn call(&self) -> &OpCall {
        &self.call
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn payload_limit(&self) -> OpPayloadLimit {
        self.payload_limit
    }

    pub fn message(&self) -> String {
        format!(
            "the payload is {} bytes, more than the limit of {1}: send at most {1}",
            self.size,
            self.payload_limit.bytes()
        )
    }
}

/// An HTTP request to a sandbox's model endpoint, as its client sent it, whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRequest {
    pub method: String,
    /// The request's target: its path and any query, such as `/responses`.
    pub path: String,
    /// The headers, in the order the client sent them, names in lowercase.
    pub headers: Vec<(String, String)>,
    /// The body, of at most [`schema::sandbox::MAX_MODEL_REQUEST_BYTES`].
    pub body: Vec<u8>,
}

fn check_body(message: &FromSandbox, body: &[u8]) -> Result<(), String> {
    if !body.is_empty()
        && !matches!(
            message,
            FromSandbox::Data { .. } | FromSandbox::OpData { .. } | FromSandbox::ModelData { .. }
        )
    {
        return Err(broke("the message takes no body"));
    }
    Ok(())
}

fn broke(what: &str) -> String {
    format!("the sandbox broke the protocol: {what}")
}
