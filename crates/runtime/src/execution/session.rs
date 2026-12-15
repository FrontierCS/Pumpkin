//! One connection's protocol. A put keeps the source bytes and encodes one frame
//! at a time so a blocked writer never holds a second copy of the whole tree.

use std::collections::VecDeque;
use std::io::{self, Cursor, Read};
use std::vec::IntoIter;

use gateway::channel::{Channel, Notice};
use gateway::{RefusedOp, ReplyTo};
use schema::frame;
use schema::ir::AbsolutePath;
use schema::sandbox::op::OpReply;
use schema::sandbox::{
    Entry, HelloReply, Launch, MAX_MODEL_REQUESTS_IN_FLIGHT, OpPayloadLimit, RelativePath, Root,
    command_stdin, dir_mode, file_mode, pumpkin_dir, pumpkin_subdirs,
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

struct Frame {
    bytes: Vec<u8>,
    kind: Kind,
}

enum Kind {
    Message,
    Start { held: bool },
    OpReply,
    JobEnded,
    Model(u32, Model),
}

enum Model {
    Head(Option<u64>),
    Data(Option<u64>),
    Pending,
    End,
}

enum Put {
    Inline(IntoIter<Part>, Option<io::Take<Cursor<Bytes>>>),
    Staged(Option<io::Take<Box<dyn Read>>>),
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
                self.queue(Kind::Message, welcome)?;
            }
            Some(Notice::Failed(_)) if self.put.take().is_some() => {
                // sandboxd ignores the remainder of a failed put until its End.
                // Finish any frame already in flight before sending that End.
                let end = self.channel.end_failed().context("ending the failed put")?;
                self.queue(Kind::Message, end)?;
            }
            _ => {}
        }
        Ok(notice)
    }

    pub(super) fn refuse_hello(&mut self, frame: Vec<u8>) -> Result<(), String> {
        self.queue(Kind::Message, frame)
    }

    pub(super) fn eof(&self) -> Result<(), String> {
        self.channel
            .eof()
            .context("the sandbox closed the connection in a frame")
    }

    pub(super) fn output(&self) -> &[u8] {
        let Some(frame) = self.frames.front() else {
            return &[];
        };
        match frame.kind {
            Kind::Model(_, Model::Pending) | Kind::Start { held: true } => &[],
            _ => &frame.bytes[self.offset..],
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.channel.pending()
    }

    // Completing even a partial frame would launch the command after cancellation.
    pub(super) fn unsent_start(&self) -> bool {
        self.frames
            .iter()
            .any(|frame| matches!(frame.kind, Kind::Start { .. }))
    }

    pub(super) fn writing_start(&self) -> bool {
        self.frames
            .front()
            .is_some_and(|frame| matches!(frame.kind, Kind::Start { held: false }))
    }

    pub(super) fn hold_start(&mut self, hold: bool) {
        if let Some(frame) = self.frames.front_mut()
            && let Kind::Start { held } = &mut frame.kind
        {
            *held = hold;
        }
    }

    pub(super) fn flushed(&self) -> bool {
        self.frames.is_empty()
    }

    pub(super) fn collect(&mut self, path: AbsolutePath) -> Result<(), String> {
        let bytes = self
            .channel
            .collect(path)
            .context("starting the collect failed")?;
        self.queue(Kind::Message, bytes)
    }

    pub(super) fn put_staged(&mut self, dir: AbsolutePath, root: Root) -> Result<(), String> {
        self.put(dir, root, Put::Staged(None))
    }

    fn put(&mut self, dir: AbsolutePath, root: Root, put: Put) -> Result<(), String> {
        let frame = self
            .channel
            .put(dir, root)
            .context("starting the put failed")?;
        self.put = Some(put);
        self.queue(Kind::Message, frame)
    }

    pub(super) fn staged_frame(
        &mut self,
        entries: &mut VecDeque<Entry>,
        open: impl FnOnce(&RelativePath) -> Result<Box<dyn Read>, String>,
    ) -> Result<bool, String> {
        let Some(Put::Staged(file)) = &mut self.put else {
            return Err("there is no staged put".into());
        };
        let next = put_frame(&self.channel, file, |file| {
            let entry = entries.pop_front();
            if let Some(Entry::File { path, size, .. }) = &entry
                && *size != 0
            {
                *file = Some(open(path)?.take(*size));
            }
            Ok(entry)
        })?;
        self.queue_part(next)
    }

    fn queue_part(&mut self, next: Option<Vec<u8>>) -> Result<bool, String> {
        let more = next.is_some();
        let frame = if let Some(bytes) = next {
            bytes
        } else {
            self.put = None;
            self.channel.end().context("ending the put failed")?
        };
        self.queue(Kind::Message, frame)?;
        Ok(more)
    }

    pub(super) fn cancel_tree(&mut self) -> Result<(), String> {
        self.put = None;
        if let Some(frame) = self.channel.cancel_tree().context("closing a transfer")? {
            self.queue(Kind::Message, frame)?;
        }
        Ok(())
    }

    /// A short write keeps the upstream paused until the client takes the entire frame.
    pub(super) fn sent(&mut self, bytes: usize) -> Result<Option<u64>, String> {
        let Some(frame) = self.frames.front() else {
            return Err("there is no sandbox frame to send".into());
        };
        let len = frame.bytes.len();
        if bytes > len - self.offset {
            return Err("the write exceeded the remaining sandbox frame".into());
        }
        self.offset += bytes;
        if self.offset != len {
            return Ok(None);
        }
        let resume = match frame.kind {
            Kind::Message | Kind::Start { .. } | Kind::JobEnded => None,
            Kind::OpReply => {
                self.channel.reply_sent();
                None
            }
            Kind::Model(_, Model::Head(resume) | Model::Data(resume)) => resume,
            Kind::Model(_, Model::Pending) => {
                return Err("a model answer was sent before its record".into());
            }
            Kind::Model(number, Model::End) => {
                self.channel
                    .model_end_sent(number)
                    .context("completing the model response")?;
                None
            }
        };
        self.frames.pop_front();
        self.offset = 0;
        if self.frames.is_empty()
            && let Some(Put::Inline(parts, file)) = &mut self.put
        {
            let next = put_frame(&self.channel, file, |file| {
                Ok(parts.next().map(|part| part.entry(file)))
            })
            .context("encoding a put failed")?;
            self.queue_part(next)?;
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
        self.queue(Kind::Model(number, Model::Head(resume)), bytes)
    }

    pub(super) fn model_data(
        &mut self,
        number: u32,
        bytes: &[u8],
        resume: Option<u64>,
    ) -> Result<(), String> {
        if self
            .frames
            .iter()
            .any(|frame| matches!(frame.kind, Kind::Model(id, Model::Data(_) | Model::Head(Some(_))) if id == number))
        {
            return Err("the previous model frame still awaits delivery".into());
        }
        let bytes = self
            .channel
            .model_data(number, bytes)
            .context("encoding the model response")?;
        self.queue(Kind::Model(number, Model::Data(resume)), bytes)
    }

    pub(super) fn model_end(&mut self, number: u32, cut: bool) -> Result<(), String> {
        let bytes = self
            .channel
            .model_end(number, cut)
            .context("ending the model response")?;
        self.queue(Kind::Model(number, Model::Pending), bytes)
    }

    // Queue the end in order so a later freeze cannot overtake the response.
    pub(super) fn recorded(&mut self, request: u32) {
        for frame in &mut self.frames {
            if matches!(frame.kind, Kind::Model(id, Model::Pending) if id == request) {
                frame.kind = Kind::Model(request, Model::End);
                return;
            }
        }
    }

    pub(super) fn send(&mut self, command: Command) -> Result<(), String> {
        let frame = match command {
            Command::Put { dir, root, parts } => {
                return self.put(dir, root, Put::Inline(parts.into_iter(), None));
            }
            Command::Start(launch) => {
                let frame = self
                    .channel
                    .start(launch, self.limit)
                    .context("starting the command failed")?;
                return self.queue(Kind::Start { held: false }, frame);
            }
            Command::Kill => self.channel.kill().context("stopping the command failed")?,
            Command::Freeze => self
                .channel
                .freeze()
                .context("freezing the sandbox failed")?,
            Command::Collect(tree) => return self.collect(tree.path),
        };
        self.queue(Kind::Message, frame)
    }

    pub(super) fn reply(
        &mut self,
        to: ReplyTo,
        reply: OpReply,
    ) -> Result<Option<std::io::Error>, String> {
        let answer = self
            .channel
            .reply(to, reply)
            .context("answering the op failed")?;
        self.queue(Kind::OpReply, answer.frame)?;
        Ok(answer.too_long)
    }

    pub(super) fn refuse(&mut self, op: RefusedOp) -> Result<(), String> {
        let frame = self.channel.refuse(op).context("refusing the op failed")?;
        self.queue(Kind::OpReply, frame)
    }

    pub(super) fn job_ended(&mut self, job: u64) -> Result<(), String> {
        let notice = schema::sandbox::ToSandbox::JobEnded { job };
        let bytes = frame::encode(&notice, &[]).context("encoding job completion")?;
        // One notice per active grant, plus at most one behind an unsent
        // admission. The peer must read that reply to free the single op slot.
        self.frames.push_back(Frame {
            kind: Kind::JobEnded,
            bytes,
        });
        Ok(())
    }

    fn queue(&mut self, kind: Kind, bytes: Vec<u8>) -> Result<(), String> {
        // A partial frame, an op reply, the end of a failed put and the next
        // request can coexist with a head, one body chunk and an end per model request.
        let model = matches!(kind, Kind::Model(..));
        let limit = if model {
            3 * MAX_MODEL_REQUESTS_IN_FLIGHT
        } else {
            4
        };
        if self.frames.len() >= limit
            && self
                .frames
                .iter()
                .filter(|queued| match queued.kind {
                    Kind::Model(..) => model,
                    Kind::Message | Kind::Start { .. } | Kind::OpReply => !model,
                    Kind::JobEnded => false,
                })
                .count()
                >= limit
        {
            return Err("the sandbox sent another request before reading its replies".into());
        }
        self.frames.push_back(Frame { bytes, kind });
        Ok(())
    }
}

impl Part {
    fn entry(self, file: &mut Option<io::Take<Cursor<Bytes>>>) -> Entry {
        match self {
            Self::Dir(path, mode) => Entry::Dir { path, mode },
            Self::File(path, mode, bytes) => {
                let size = bytes.len() as u64;
                if size != 0 {
                    *file = Some(Cursor::new(bytes).take(size));
                }
                Entry::File { path, mode, size }
            }
        }
    }
}

fn put_frame<R: Read>(
    channel: &Channel,
    file: &mut Option<io::Take<R>>,
    entry: impl FnOnce(&mut Option<io::Take<R>>) -> Result<Option<Entry>, String>,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(reader) = file {
        let frame = channel.data_from(reader).context("reading a file")?;
        if reader.limit() == 0 {
            *file = None;
        }
        return Ok(Some(frame));
    }
    entry(file)?
        .map(|entry| channel.entry(entry))
        .transpose()
        .map_err(|error| error.to_string())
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
