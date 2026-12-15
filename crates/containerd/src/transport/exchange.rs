use std::io::{Read, Write};
use std::time::Duration;

use stdx::reactor::Interest;

use super::{GrpcError, GrpcStreamState, MAX_DECODING_BYTES, Session};
use crate::h2::{H2Conn, H2Error, Input, Stream};
use crate::hpack;
use crate::rpc::{Call, Failure, Reply};

/// One HTTP/2 connection carrying sequential requests on a nonblocking stream.
pub(crate) struct Connection<S> {
    conn: H2Conn<S>,
    namespace: String,
    active: Option<Exchange>,
}

pub(crate) enum Step {
    Again,
    Wait(Interest),
    Done(Reply),
}

impl<S: Read + Write> Connection<S> {
    pub(crate) fn new(stream: S, namespace: &str) -> Self {
        Self {
            conn: H2Conn::new(stream),
            namespace: namespace.to_owned(),
            active: None,
        }
    }

    pub(crate) fn start(&mut self, call: Call) {
        assert!(self.active.is_none());
        self.active = Some(Exchange::new(call));
    }

    pub(crate) fn step(&mut self, remaining: Option<Duration>) -> Option<Step> {
        let active = self.active.as_mut()?;
        let step = active.step(&mut self.conn, &self.namespace, remaining);
        if matches!(step, Step::Done(_)) {
            self.active = None;
        }
        Some(step)
    }
}

struct Exchange {
    path: &'static str,
    phase: Phase,
    response: GrpcStreamState,
    messages: Vec<Vec<u8>>,
    remaining: Option<usize>,
    limit: usize,
}

enum Phase {
    Headers {
        framed: Result<Vec<u8>, GrpcError>,
        lease: Option<String>,
    },
    Sending {
        stream: u32,
        framed: Vec<u8>,
        queued: usize,
    },
    Sent(u32),
}

impl Exchange {
    fn new(
        Call {
            path,
            framed,
            lease,
            stream_limit,
        }: Call,
    ) -> Self {
        let limit = stream_limit.unwrap_or(MAX_DECODING_BYTES);
        Self {
            path,
            phase: Phase::Headers { framed, lease },
            response: GrpcStreamState::new(limit),
            messages: Vec::new(),
            remaining: stream_limit,
            limit,
        }
    }

    fn unsent(&self) -> bool {
        !matches!(self.phase, Phase::Sent(_))
    }

    fn failure<S: Read + Write>(&self, conn: &mut H2Conn<S>, error: GrpcError) -> Failure {
        conn.discard_output();
        Failure {
            error,
            unsent: self.unsent(),
        }
    }

    fn step<S: Read + Write>(
        &mut self,
        conn: &mut H2Conn<S>,
        namespace: &str,
        remaining: Option<Duration>,
    ) -> Step {
        match self.advance(conn, namespace, remaining) {
            Ok(step) => step,
            Err(error) => Step::Done(Err(self.failure(conn, error))),
        }
    }

    fn advance<S: Read + Write>(
        &mut self,
        conn: &mut H2Conn<S>,
        namespace: &str,
        remaining: Option<Duration>,
    ) -> Result<Step, GrpcError> {
        let remaining = remaining
            .filter(|d| !d.is_zero())
            .ok_or(H2Error::TimedOut)?;
        if conn.has_output() {
            if !conn.try_flush()? {
                return Ok(Step::Wait(Interest::Write));
            }
            // After the last byte of END_STREAM the daemon can act even if
            // the caller times out before the next turn.
            if !conn.has_output()
                && let Phase::Sending {
                    stream,
                    framed,
                    queued,
                } = &self.phase
                && *queued == framed.len()
            {
                self.phase = Phase::Sent(*stream);
            }
            return Ok(Step::Again);
        }
        let stream = match &mut self.phase {
            Phase::Headers { framed, lease } => {
                let headers = hpack::encode_request_headers(
                    self.path,
                    namespace,
                    lease.as_deref(),
                    remaining,
                );
                let framed = std::mem::replace(framed, Ok(Vec::new()))?;
                self.phase = Phase::Sending {
                    stream: conn.queue_headers(&headers)?,
                    framed,
                    queued: 0,
                };
                return Ok(Step::Again);
            }
            Phase::Sending {
                stream,
                framed,
                queued,
            } => {
                let n = conn.queue_data(*stream, &framed[*queued..], true)?;
                if n != 0 {
                    *queued += n;
                    return Ok(Step::Again);
                }
                *stream
            }
            Phase::Sent(stream) => *stream,
        };
        self.receive(conn, stream)
    }

    fn receive<S: Read + Write>(
        &mut self,
        conn: &mut H2Conn<S>,
        stream: u32,
    ) -> Result<Step, GrpcError> {
        match conn.receive()? {
            Input::Blocked => return Ok(Step::Wait(Interest::Read)),
            Input::Again => return Ok(Step::Again),
            Input::Event(event) => self.response.feed_event_with(stream, event, |bytes| {
                if let Some(left) = &mut self.remaining {
                    // Count the gRPC prefix too so empty messages consume the budget.
                    *left = left.checked_sub(5 + bytes.len()).ok_or_else(|| {
                        GrpcError::Transport(format!(
                            "server-streaming response for `{}` exceeded {}-byte cap",
                            self.path, self.limit
                        ))
                    })?;
                } else if !self.messages.is_empty() {
                    return Err(GrpcError::Transport(format!(
                        "unary gRPC call `{}` returned more than 1 message",
                        self.path
                    )));
                }
                self.messages.push(bytes.to_vec());
                Ok(())
            })?,
        }
        if !self.response.ended {
            return Ok(Step::Again);
        }
        conn.finish_stream(stream);
        self.response.finish_status()?;
        if self.unsent() {
            return Err(GrpcError::Transport(format!(
                "peer ended gRPC call `{}` before receiving the complete request",
                self.path
            )));
        }
        Ok(Step::Done(Ok(std::mem::take(&mut self.messages))))
    }
}

impl<S: Stream> Session<'_, S> {
    pub(crate) fn send(&mut self, call: Call, by: S::Deadline) -> Reply {
        let mut exchange = Exchange::new(call);
        let conn = &mut self.conn;
        loop {
            if self.interrupted.is_some_and(|stop| stop()) {
                return Err(exchange.failure(conn, GrpcError::Interrupted));
            }
            let remaining = conn.remaining(by).ok();
            match exchange.step(conn, self.namespace, remaining) {
                Step::Again => {}
                Step::Wait(interest) => conn
                    .wait(interest, by, self.interrupted)
                    .map_err(|error| exchange.failure(conn, error.into()))?,
                Step::Done(reply) => return reply,
            }
        }
    }
}
