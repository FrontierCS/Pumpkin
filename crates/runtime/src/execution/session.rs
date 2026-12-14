//! One connection's protocol. A put keeps the source bytes and encodes one frame
//! at a time so a blocked writer never holds a second copy of the whole tree.

use std::collections::VecDeque;
use std::io;
use std::vec::IntoIter;

use gateway::channel::{Channel, Notice};
use gateway::{IncomingOp, RefusedOp};
use schema::frame::{self, MAX_BODY_BYTES};
use schema::ir::AbsolutePath;
use schema::sandbox::op::OpReply;
use schema::sandbox::{
    Entry, HelloReply, Launch, MAX_MODEL_REQUESTS_IN_FLIGHT, OpPayloadLimit, Root, command_stdin,
    dir_mode, file_mode, pumpkin_dir, pumpkin_subdirs,
};
use schema::workflow::Agent;
use stdx::Context;

use super::{Bytes, Command, Part};
use crate::sandbox;

pub(super) struct Session {
    channel: Channel,
    limit: Option<OpPayloadLimit>,
    frames: VecDeque<Frame>,
    offset: usize,
    put: Option<Put>,
}

enum Frame {
    Message(Vec<u8>),
    Start {
        bytes: Vec<u8>,
        held: bool,
    },
    OpReply(Vec<u8>),
    JobEnded(Vec<u8>),
    Model {
        number: u32,
        part: Model,
        bytes: Vec<u8>,
    },
}

enum Model {
    Head(Option<u64>),
    Data(Option<u64>),
    Pending,
    End,
}

impl Frame {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Message(bytes)
            | Self::Start { bytes, .. }
            | Self::OpReply(bytes)
            | Self::JobEnded(bytes)
            | Self::Model { bytes, .. } => bytes,
        }
    }
}

struct Put {
    parts: IntoIter<Part>,
    file: Option<(Bytes, usize)>,
}

impl Session {
    pub(super) fn new(id: u64, limit: Option<OpPayloadLimit>, models: bool) -> Self {
        Self {
            channel: if models {
                Channel::with_models(id)
            } else {
                Channel::new(id)
            },
            limit,
            frames: VecDeque::new(),
            offset: 0,
            put: None,
        }
    }

    pub(super) fn receive(&mut self, bytes: &mut &[u8]) -> Result<Option<Notice>, String> {
        let notice = self.channel.receive(bytes)?;
        match notice {
            Some(Notice::Hello(_)) => {
                let welcome = frame::encode(&HelloReply::Accepted, &[])
                    .context("answering the sandbox's hello failed")?;
                self.queue(Frame::Message(welcome))?;
            }
            Some(Notice::Failed(_)) if self.put.take().is_some() => {
                // sandboxd ignores the remainder of a failed put until its End.
                // Finish any frame already in flight before sending that End.
                let end = self.channel.end_failed().context("ending the failed put")?;
                self.queue(Frame::Message(end))?;
            }
            _ => {}
        }
        Ok(notice)
    }

    pub(super) fn refuse_hello(&mut self, frame: Vec<u8>) -> Result<(), String> {
        self.queue(Frame::Message(frame))
    }

    pub(super) fn eof(&self) -> Result<(), String> {
        self.channel
            .eof()
            .context("the sandbox closed the connection in a frame")
    }

    pub(super) fn output(&self) -> &[u8] {
        match self.frames.front() {
            Some(
                Frame::Model {
                    part: Model::Pending,
                    ..
                }
                | Frame::Start { held: true, .. },
            )
            | None => &[],
            Some(frame) => &frame.bytes()[self.offset..],
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.channel.pending()
    }

    // Completing even a partial frame would launch the command after cancellation.
    pub(super) fn unsent_start(&self) -> bool {
        self.frames
            .iter()
            .any(|frame| matches!(frame, Frame::Start { .. }))
    }

    pub(super) fn writing_start(&self) -> bool {
        matches!(self.frames.front(), Some(Frame::Start { held: false, .. }))
    }

    pub(super) fn hold_start(&mut self, hold: bool) {
        if let Some(Frame::Start { held, .. }) = self.frames.front_mut() {
            *held = hold;
        }
    }

    pub(super) fn flushed(&self) -> bool {
        self.frames.is_empty()
    }

    pub(super) fn tree(
        &mut self,
        frame: impl FnOnce(&mut Channel) -> io::Result<Vec<u8>>,
    ) -> Result<(), String> {
        let bytes = frame(&mut self.channel).map_err(|error| error.to_string())?;
        self.queue(Frame::Message(bytes))
    }

    pub(super) fn cancel_tree(&mut self) -> Result<(), String> {
        if let Some(frame) = self.channel.cancel_tree().context("closing a transfer")? {
            self.queue(Frame::Message(frame))?;
        }
        Ok(())
    }

    /// A short write keeps the upstream paused until the client takes the entire frame.
    pub(super) fn sent(&mut self, bytes: usize) -> Result<Option<u64>, String> {
        let Some(frame) = self.frames.front() else {
            return Err("there is no sandbox frame to send".into());
        };
        let len = frame.bytes().len();
        if bytes > len - self.offset {
            return Err("the write exceeded the remaining sandbox frame".into());
        }
        self.offset += bytes;
        if self.offset != len {
            return Ok(None);
        }
        let resume = match frame {
            Frame::Message(_) | Frame::Start { .. } | Frame::JobEnded(_) => None,
            Frame::OpReply(_) => {
                self.channel.reply_sent();
                None
            }
            Frame::Model { number, part, .. } => match part {
                Model::Head(resume) | Model::Data(resume) => *resume,
                Model::Pending => return Err("a model answer was sent before its record".into()),
                Model::End => {
                    self.channel
                        .model_end_sent(*number)
                        .context("completing the model response")?;
                    None
                }
            },
        };
        self.frames.pop_front();
        self.offset = 0;
        if self.frames.is_empty()
            && let Some(put) = &mut self.put
        {
            let next =
                if let Some(frame) = put.next(&self.channel).context("encoding a put failed")? {
                    frame
                } else {
                    self.put = None;
                    self.channel.end().context("ending the put failed")?
                };
            self.frames.push_back(Frame::Message(next));
        }
        Ok(resume)
    }

    pub(super) fn model_head(
        &mut self,
        number: u32,
        status: u16,
        headers: Vec<(String, String)>,
        resume: Option<u64>,
    ) -> Result<(), String> {
        let bytes = self
            .channel
            .model_response(number, status, headers)
            .context("starting the model response")?;
        self.queue(Frame::Model {
            number,
            part: Model::Head(resume),
            bytes,
        })
    }

    pub(super) fn model_data(
        &mut self,
        number: u32,
        bytes: &[u8],
        resume: Option<u64>,
    ) -> Result<(), String> {
        if self.frames.iter().any(|frame| {
            matches!(frame,
                Frame::Model { number: id, part: Model::Data(_) | Model::Head(Some(_)), .. }
                    if *id == number
            )
        }) {
            return Err("the previous model frame still awaits delivery".into());
        }
        let bytes = self
            .channel
            .model_data(number, bytes)
            .context("encoding the model response")?;
        self.queue(Frame::Model {
            number,
            part: Model::Data(resume),
            bytes,
        })
    }

    pub(super) fn model_end(&mut self, number: u32, cut: bool) -> Result<(), String> {
        let bytes = self
            .channel
            .model_end(number, cut)
            .context("ending the model response")?;
        self.queue(Frame::Model {
            number,
            part: Model::Pending,
            bytes,
        })
    }

    // Queue the end in order so a later freeze cannot overtake the response.
    pub(super) fn recorded(&mut self, request: u32) {
        for frame in &mut self.frames {
            if let Frame::Model { number, part, .. } = frame
                && *number == request
                && matches!(part, Model::Pending)
            {
                *part = Model::End;
                return;
            }
        }
    }

    pub(super) fn send(&mut self, command: Command) -> Result<(), String> {
        let frame = match command {
            Command::Put { dir, root, parts } => {
                let frame = self
                    .channel
                    .put(dir, root)
                    .context("starting the put failed")?;
                self.put = Some(Put {
                    parts: parts.into_iter(),
                    file: None,
                });
                frame
            }
            Command::Start(launch) => {
                let frame = self
                    .channel
                    .start(launch, self.limit)
                    .context("starting the command failed")?;
                return self.queue(Frame::Start {
                    bytes: frame,
                    held: false,
                });
            }
            Command::Kill => self.channel.kill().context("stopping the command failed")?,
            Command::Freeze => self
                .channel
                .freeze()
                .context("freezing the sandbox failed")?,
            Command::Collect(tree) => self
                .channel
                .collect(tree.path)
                .context("starting the collect failed")?,
        };
        self.queue(Frame::Message(frame))
    }

    pub(super) fn reply(
        &mut self,
        op: IncomingOp,
        reply: OpReply,
    ) -> Result<Option<std::io::Error>, String> {
        let answer = self
            .channel
            .reply(op, reply)
            .context("answering the op failed")?;
        self.queue(Frame::OpReply(answer.frame))?;
        Ok(answer.too_long)
    }

    pub(super) fn refuse(&mut self, op: RefusedOp) -> Result<(), String> {
        let frame = self.channel.refuse(op).context("refusing the op failed")?;
        self.queue(Frame::OpReply(frame))
    }

    pub(super) fn job_ended(&mut self, job: u64) -> Result<(), String> {
        let notice = schema::sandbox::ToSandbox::JobEnded { job };
        let frame = frame::encode(&notice, &[]).context("encoding job completion")?;
        // One notice per active grant, plus at most one behind an unsent
        // admission. The peer must read that reply to free the single op slot.
        self.frames.push_back(Frame::JobEnded(frame));
        Ok(())
    }

    fn queue(&mut self, frame: Frame) -> Result<(), String> {
        // A partial frame, an op reply, the end of a failed put and the next
        // request can coexist with a head, one body chunk and an end per model request.
        let model = matches!(frame, Frame::Model { .. });
        let limit = if model {
            3 * MAX_MODEL_REQUESTS_IN_FLIGHT
        } else {
            4
        };
        if self.frames.len() >= limit
            && self
                .frames
                .iter()
                .filter(|queued| match queued {
                    Frame::Model { .. } => model,
                    Frame::Message(_) | Frame::Start { .. } | Frame::OpReply(_) => !model,
                    Frame::JobEnded(_) => false,
                })
                .count()
                >= limit
        {
            return Err("the sandbox sent another request before reading its replies".into());
        }
        self.frames.push_back(frame);
        Ok(())
    }
}

impl Put {
    fn next(&mut self, channel: &Channel) -> std::io::Result<Option<Vec<u8>>> {
        if let Some((bytes, offset)) = &mut self.file {
            let end = (*offset + MAX_BODY_BYTES).min(bytes.len());
            let data = channel.data(&bytes[*offset..end])?;
            *offset = end;
            if end == bytes.len() {
                self.file = None;
            }
            return Ok(Some(data));
        }
        let entry = match self.parts.next() {
            Some(Part::Dir(path, mode)) => Entry::Dir { path, mode },
            Some(Part::File(path, mode, bytes)) => {
                let size = bytes.len() as u64;
                if size != 0 {
                    self.file = Some((bytes, 0));
                }
                Entry::File { path, mode, size }
            }
            None => return Ok(None),
        };
        channel.entry(entry).map(Some)
    }
}

pub(super) fn setup(agent: Option<&Agent>) -> VecDeque<Command> {
    let put = |dir, parts| Command::Put {
        dir,
        root: Root::Kept,
        parts,
    };
    let dirs = pumpkin_subdirs()
        .into_iter()
        .map(|dir| Part::Dir(dir, dir_mode()));
    let mut commands = VecDeque::from([put(pumpkin_dir(), dirs.collect())]);
    if let Some(agent) = agent {
        let dirs = agent
            .dirs
            .iter()
            .map(|dir| Part::Dir(dir.path.relative(), dir.mode));
        let files = agent.files.iter().map(|file| {
            Part::File(
                file.path.relative(),
                file.mode,
                Bytes::from(file.content.as_bytes()),
            )
        });
        commands.push_back(put(AbsolutePath::root(), dirs.chain(files).collect()));
        if let Some(text) = &agent.stdin {
            let stdin = Part::File(command_stdin(), file_mode(), Bytes::from(text.as_bytes()));
            commands.push_back(put(pumpkin_dir(), vec![stdin]));
        }
    }
    commands
}

pub(super) fn launch(agent: &Agent) -> Launch {
    Launch {
        stdin: agent
            .stdin
            .as_ref()
            .map(|_| pumpkin_dir().join(&command_stdin())),
        ..sandbox::launch(&agent.command)
    }
}
