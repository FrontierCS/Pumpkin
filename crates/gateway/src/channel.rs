//! A sandbox connection driven by its owner. A command may exit while the owner
//! freezes the sandbox, and ops and model requests may arrive during either exchange.

use std::io;

use schema::frame::{self, Decoder};
use schema::ir::AbsolutePath;
use schema::sandbox::op::OpReply;
use schema::sandbox::{
    Entry, ExitStatus, FromSandbox, Hello, HelloReply, Launch, OpPayloadLimit, Root, ToSandbox,
    hello_decoder,
};

use crate::models::Exchange;
use crate::{Complete, IncomingOp, ModelRequest, Models, RefusedOp, broke, check_body, op};

pub struct Channel {
    id: u64,
    limit: Option<OpPayloadLimit>,
    decoder: Input,
    stream: u32,
    retired: u32,
    request: Option<Request>,
    command: Option<u32>,
    ops: op::Receiver,
    flight: Option<u32>,
    models: Models,
}

enum Input {
    Hello(Decoder<Hello>),
    Refused,
    Messages(Decoder<FromSandbox>),
}

#[derive(PartialEq, Eq)]
enum Request {
    Start,
    Put,
    PutEnd,
    FailedPut,
    Confirm,
    Collect,
}

#[derive(Debug)]
pub enum Notice {
    Hello(Hello),
    /// Send this last frame by the opening deadline, then close the connection.
    RefusedHello {
        frame: Vec<u8>,
        reason: String,
    },
    Op(Complete),
    Model {
        number: u32,
        request: ModelRequest,
    },
    Done,
    Failed(String),
    Exited(ExitStatus),
    Entry(Entry),
    Data(Vec<u8>),
    End,
}

pub struct Answer {
    pub frame: Vec<u8>,
    /// The reply did not fit. The frame contains the refusal sent in its place.
    pub too_long: Option<io::Error>,
}

impl Channel {
    /// The owner supplies a fresh id, so a late reply cannot cross sessions.
    pub fn new(id: u64) -> Self {
        Self::session(id, false)
    }

    pub fn with_models(id: u64) -> Self {
        Self::session(id, true)
    }

    fn session(id: u64, models: bool) -> Self {
        Self {
            id,
            limit: None,
            decoder: Input::Hello(hello_decoder()),
            stream: 0,
            retired: 0,
            request: None,
            command: None,
            ops: op::Receiver::default(),
            flight: None,
            models: Models::new(models),
        }
    }

    /// Consume at most one frame. A partial payload can take many frames.
    /// On error the owner must close this session.
    pub fn receive(&mut self, input: &mut &[u8]) -> Result<Option<Notice>, String> {
        let decode = |error: io::Error| broke(&error.to_string());
        let (message, body) = match &mut self.decoder {
            Input::Hello(hello) => {
                let notice = match hello.push(input) {
                    Ok(None) => return Ok(None),
                    Ok(Some((hello, _))) => {
                        self.decoder = Input::Messages(Decoder::default());
                        Notice::Hello(hello)
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        self.decoder = Input::Refused;
                        let message = error.to_string();
                        let reason = format!("the gateway refused the session: {message}");
                        let frame = frame::encode(&HelloReply::Refused { message }, &[])
                            .map_err(|_| reason.clone())?;
                        Notice::RefusedHello { frame, reason }
                    }
                    Err(error) => return Err(decode(error)),
                };
                return Ok(Some(notice));
            }
            Input::Refused => return Err("the gateway refused the session".into()),
            Input::Messages(frames) => {
                let Some(frame) = frames.push(input).map_err(decode)? else {
                    return Ok(None);
                };
                frame
            }
        };
        self.message(message, body)
    }

    fn message(&mut self, message: FromSandbox, body: Vec<u8>) -> Result<Option<Notice>, String> {
        check_body(&message, &body)?;
        let notice = match message {
            FromSandbox::Op { op, call, size } => {
                return self
                    .ops
                    .open(self.id, self.limit, &mut self.flight, op, call, size)
                    .map(|complete| complete.map(Notice::Op));
            }
            FromSandbox::OpData { op } => {
                return self
                    .ops
                    .data(self.id, op, &body)
                    .map(|complete| complete.map(Notice::Op));
            }
            FromSandbox::ModelRequest {
                request: number,
                method,
                path,
                headers,
                size,
            } => {
                let whole = self.models.open(number, method, path, headers, size)?;
                return Ok(whole.map(|request| Notice::Model { number, request }));
            }
            FromSandbox::ModelData { request: number } => {
                let whole = self.models.data(number, body)?;
                return Ok(whole.map(|request| Notice::Model { number, request }));
            }
            FromSandbox::Exited { stream, status } if self.command == Some(stream) => {
                self.command = None;
                Notice::Exited(status)
            }
            FromSandbox::Failed { stream, message } if self.waiting(stream) => {
                self.request = match self.request.take() {
                    Some(Request::Put) => Some(Request::FailedPut),
                    _ => None,
                };
                Notice::Failed(message)
            }
            FromSandbox::Done { stream } if self.waiting(stream) => {
                match self.request.take() {
                    Some(Request::Start) => self.command = Some(stream),
                    Some(Request::Confirm | Request::PutEnd) => {}
                    _ => return Err(broke("the sandbox confirmed an incomplete transfer")),
                }
                Notice::Done
            }
            FromSandbox::Entry { stream, entry } if self.collecting(stream) => Notice::Entry(entry),
            FromSandbox::Data { stream } if self.collecting(stream) => Notice::Data(body),
            FromSandbox::End { stream } if self.collecting(stream) => {
                self.request = None;
                Notice::End
            }
            // A cancellation can cross a frame the peer already sent.
            FromSandbox::Entry { stream, .. }
            | FromSandbox::Data { stream }
            | FromSandbox::End { stream }
            | FromSandbox::Done { stream }
            | FromSandbox::Failed { stream, .. }
                if (1..=self.retired).contains(&stream) =>
            {
                return Ok(None);
            }
            _ => return Err(broke("the sandbox sent a reply out of turn")),
        };
        Ok(Some(notice))
    }

    fn waiting(&self, stream: u32) -> bool {
        self.stream == stream && !matches!(self.request, None | Some(Request::FailedPut))
    }

    fn collecting(&self, stream: u32) -> bool {
        self.stream == stream && self.request == Some(Request::Collect)
    }

    pub fn eof(&self) -> io::Result<()> {
        match &self.decoder {
            Input::Hello(hello) => hello.eof(),
            Input::Refused => Ok(()),
            Input::Messages(frames) => frames.eof(),
        }
    }

    /// Enable ops at command release. An agent can send its first op before
    /// the confirmation that the command started reaches the gateway.
    pub fn start(&mut self, launch: Launch, limit: Option<OpPayloadLimit>) -> io::Result<Vec<u8>> {
        if self.command.is_some() {
            return Err(io::Error::other("a command is already running"));
        }
        let frame = self.open(Request::Start, |stream| ToSandbox::Start { stream, launch })?;
        self.limit = limit;
        Ok(frame)
    }

    /// The command's exit and the kill acknowledgement can arrive in either order.
    pub fn kill(&mut self) -> io::Result<Vec<u8>> {
        let command = self
            .command
            .ok_or_else(|| io::Error::other("no command is running"))?;
        self.open(Request::Confirm, |stream| ToSandbox::Kill {
            stream,
            command,
        })
    }

    pub fn freeze(&mut self) -> io::Result<Vec<u8>> {
        self.open(Request::Confirm, |stream| ToSandbox::Freeze { stream })
    }

    pub fn collect(&mut self, path: AbsolutePath) -> io::Result<Vec<u8>> {
        self.open(Request::Collect, |stream| ToSandbox::Collect {
            stream,
            path,
        })
    }

    pub fn put(&mut self, dir: AbsolutePath, root: Root) -> io::Result<Vec<u8>> {
        self.open(Request::Put, |stream| ToSandbox::Put { stream, dir, root })
    }

    /// A running command can share the channel. A request awaiting its reply cannot.
    pub fn pending(&self) -> bool {
        self.request.is_some()
    }

    fn open(
        &mut self,
        request: Request,
        make: impl FnOnce(u32) -> ToSandbox,
    ) -> io::Result<Vec<u8>> {
        if self.request.is_some() || !matches!(self.decoder, Input::Messages(_)) {
            return Err(io::Error::other("the session is not ready for a request"));
        }
        let stream = self
            .stream
            .checked_add(1)
            .ok_or_else(|| io::Error::other("session stream numbers exhausted"))?;
        let encoded = frame::encode(&make(stream), &[])?;
        self.stream = stream;
        self.request = Some(request);
        Ok(encoded)
    }

    fn putting(&self) -> io::Result<u32> {
        if self.request != Some(Request::Put) {
            return Err(io::Error::other("there is no open put"));
        }
        Ok(self.stream)
    }

    pub fn entry(&self, entry: Entry) -> io::Result<Vec<u8>> {
        frame::encode(
            &ToSandbox::Entry {
                stream: self.putting()?,
                entry,
            },
            &[],
        )
    }

    pub fn data(&self, bytes: &[u8]) -> io::Result<Vec<u8>> {
        frame::encode(
            &ToSandbox::Data {
                stream: self.putting()?,
            },
            bytes,
        )
    }

    pub fn data_from(&self, file: &mut io::Take<impl io::Read>) -> io::Result<Vec<u8>> {
        frame::encode_chunk(
            &ToSandbox::Data {
                stream: self.putting()?,
            },
            file,
        )
    }

    pub fn end(&mut self) -> io::Result<Vec<u8>> {
        self.putting()?;
        let end = self.end_frame()?;
        self.request = Some(Request::PutEnd);
        Ok(end)
    }

    /// After an early failure the sandbox still discards this stream until End.
    pub fn end_failed(&mut self) -> io::Result<Vec<u8>> {
        if self.request != Some(Request::FailedPut) {
            return Err(io::Error::other("no failed put awaits its end"));
        }
        self.request = None;
        self.end_frame()
    }

    /// Release a tree stream without awaiting the peer. Send the returned frame
    /// after any partial frame and before issuing another request.
    pub fn cancel_tree(&mut self) -> io::Result<Option<Vec<u8>>> {
        let end = match self.request {
            Some(Request::Put) => Some(self.end_frame()?),
            Some(Request::Collect) => Some(frame::encode(
                &ToSandbox::CancelCollect {
                    stream: self.stream,
                },
                &[],
            )?),
            Some(Request::PutEnd) => None,
            _ => return Err(io::Error::other("there is no open tree transfer")),
        };
        self.retired = self.stream;
        self.request = None;
        Ok(end)
    }

    fn end_frame(&self) -> io::Result<Vec<u8>> {
        frame::encode(
            &ToSandbox::End {
                stream: self.stream,
            },
            &[],
        )
    }

    pub fn reply(&self, incoming: IncomingOp, reply: OpReply) -> io::Result<Answer> {
        let IncomingOp {
            session,
            number,
            op,
        } = incoming;
        drop(op);
        match self.answer(session, number, reply) {
            Ok(frame) => Ok(Answer {
                frame,
                too_long: None,
            }),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                let refusal = OpReply::refused(format!("the reply was too long to send: {error}"));
                Ok(Answer {
                    frame: self.answer(session, number, refusal)?,
                    too_long: Some(error),
                })
            }
            Err(error) => Err(error),
        }
    }

    pub fn refuse(&self, refused: RefusedOp) -> io::Result<Vec<u8>> {
        let message = refused.message();
        let RefusedOp {
            session,
            number,
            call,
            ..
        } = refused;
        drop(call);
        self.answer(session, number, OpReply::refused(message))
    }

    fn answer(&self, session: u64, number: u32, reply: OpReply) -> io::Result<Vec<u8>> {
        if self.id != session || self.flight != Some(number) {
            return Err(io::Error::other("the reply belongs to another op"));
        }
        schema::sandbox::encode_reply(number, reply)
    }

    /// Call only after writing the last byte of a reply or refusal. Until then
    /// another op from the sandbox breaks the protocol.
    ///
    /// # Panics
    ///
    /// Panics if no operation is awaiting its reply.
    pub fn reply_sent(&mut self) {
        assert!(self.flight.is_some());
        self.flight = None;
    }

    pub fn model_response(
        &mut self,
        request: u32,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> io::Result<Vec<u8>> {
        let Some(exchange @ Exchange::Ready) = self.models.flight.get_mut(&request) else {
            return Err(io::Error::other("no model request awaits this response"));
        };
        if !(200..=999).contains(&status) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a final HTTP status",
            ));
        }
        let frame = frame::encode(
            &ToSandbox::ModelResponse {
                request,
                status,
                headers,
            },
            &[],
        )?;
        *exchange = Exchange::Streaming;
        Ok(frame)
    }

    pub fn model_data(&self, request: u32, bytes: &[u8]) -> io::Result<Vec<u8>> {
        if !matches!(self.models.flight.get(&request), Some(Exchange::Streaming)) {
            return Err(io::Error::other("no model response takes this data"));
        }
        frame::encode(&ToSandbox::ModelData { request }, bytes)
    }

    /// A cut can precede the head, for example when the headers exceed the frame limit.
    pub fn model_end(&mut self, request: u32, cut: bool) -> io::Result<Vec<u8>> {
        let exchange = match self.models.flight.get_mut(&request) {
            Some(exchange @ Exchange::Streaming) => exchange,
            Some(exchange @ Exchange::Ready) if cut => exchange,
            _ => return Err(io::Error::other("no model response can end this way")),
        };
        let frame = frame::encode(&ToSandbox::ModelEnd { request, cut }, &[])?;
        *exchange = Exchange::Ending;
        Ok(frame)
    }

    /// Release the number only after writing the last byte of `ModelEnd`.
    pub fn model_end_sent(&mut self, request: u32) -> io::Result<()> {
        if !matches!(self.models.flight.get(&request), Some(Exchange::Ending)) {
            return Err(io::Error::other("no model response awaits this end"));
        }
        self.models.flight.remove(&request);
        Ok(())
    }
}
