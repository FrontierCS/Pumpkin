//! Drive a real sandboxd over a Unix socket in provider tests.

use std::collections::VecDeque;
use std::io::{self, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use carrier::socket::SocketListener;
use gateway::channel::{Channel, Notice};
use schema::frame;
use schema::ir::{AbsolutePath, Mode};
use schema::sandbox::tree::{Limits, Modes, Receiver};
use schema::sandbox::{
    Entry, ExitStatus, FromSandbox, HelloReply, Launch, OpPayloadLimit, RelativePath, Root,
    ToSandbox, dir_mode, pumpkin_dir, pumpkin_subdirs,
};
use stdx::Deadline;
use stdx::net::Until;
use stdx::time::{self, Machine};

pub enum Put<'a> {
    Dir(RelativePath, Mode),
    File(RelativePath, Mode, &'a [u8]),
}

pub struct Client {
    pub channel: Channel,
    connection: UnixStream,
    ops: Option<OpPayloadLimit>,
    buffered: Vec<u8>,
    waiting: VecDeque<Notice>,
    probe: u32,
}

pub fn open(
    listener: SocketListener,
    by: Duration,
    ops: Option<OpPayloadLimit>,
    models: bool,
) -> io::Result<Client> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let until = deadline(by);
    let connection = loop {
        let left = until.remaining().ok_or(io::ErrorKind::TimedOut)?;
        stdx::net::wait_readable(&listener, left)?;
        match listener.accept() {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            result => break result?,
        }
    };
    drop(listener);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut client = Client {
        channel: if models {
            Channel::with_models(id)
        } else {
            Channel::new(id)
        },
        connection,
        ops,
        buffered: Vec::new(),
        waiting: VecDeque::new(),
        probe: u32::MAX,
    };
    match client.receive(by)? {
        Notice::Hello(_) => client.send(&frame::encode(&HelloReply::Accepted, &[])?, by)?,
        Notice::RefusedHello { frame, reason } => {
            client.send(&frame, by)?;
            return Err(io::Error::other(reason));
        }
        other => panic!("expected a hello, got {other:?}"),
    }
    Ok(client)
}

fn deadline(by: Duration) -> Deadline {
    Deadline::after(time::left(&Machine, by).unwrap_or_default())
}

impl Client {
    pub fn send(&self, frame: &[u8], by: Duration) -> io::Result<()> {
        Until::new(&self.connection, deadline(by)).write_all(frame)
    }

    fn receive(&mut self, by: Duration) -> io::Result<Notice> {
        let mut wire = Until::new(&self.connection, deadline(by));
        loop {
            if self.buffered.is_empty() {
                let mut bytes = [0; 16 * 1024];
                let count = wire.read(&mut bytes)?;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.buffered.extend_from_slice(&bytes[..count]);
            }
            let mut input = self.buffered.as_slice();
            let notice = self.channel.receive(&mut input).map_err(io::Error::other)?;
            self.buffered.drain(..self.buffered.len() - input.len());
            if let Some(notice) = notice {
                return Ok(notice);
            }
        }
    }

    pub fn next(&mut self, by: Duration) -> io::Result<Notice> {
        match self.waiting.pop_front() {
            Some(notice) => Ok(notice),
            None => self.receive(by),
        }
    }

    pub(crate) fn confirm(&mut self, frame: &[u8], by: Duration) -> io::Result<()> {
        self.send(frame, by)?;
        loop {
            match self.receive(by)? {
                Notice::Done => return Ok(()),
                Notice::Failed(why) => return Err(io::Error::other(why)),
                event @ (Notice::Exited(_) | Notice::Model { .. } | Notice::Op(_)) => {
                    self.waiting.push_back(event);
                }
                other => panic!("expected a confirmation, got {other:?}"),
            }
        }
    }

    pub fn start(&mut self, launch: Launch, by: Duration) -> io::Result<()> {
        let start = self.channel.start(launch, self.ops)?;
        self.confirm(&start, by)
    }

    pub fn freeze(&mut self, by: Duration) -> io::Result<()> {
        let freeze = self.channel.freeze()?;
        self.confirm(&freeze, by)
    }

    pub fn set_up(&mut self, by: Duration) -> io::Result<()> {
        let dirs = pumpkin_subdirs()
            .into_iter()
            .map(|dir| Put::Dir(dir, dir_mode()));
        self.put(&pumpkin_dir(), Root::Kept, dirs, by)
    }

    pub fn put<'a>(
        &mut self,
        dir: &AbsolutePath,
        root: Root,
        entries: impl IntoIterator<Item = Put<'a>>,
        by: Duration,
    ) -> io::Result<()> {
        let put = self.channel.put(dir.clone(), root)?;
        self.send(&put, by)?;
        let writer = self.channel.put_frames()?;
        for entry in entries {
            let (entry, bytes) = match entry {
                Put::Dir(path, mode) => (Entry::Dir { path, mode }, &[][..]),
                Put::File(path, mode, bytes) => (
                    Entry::File {
                        path,
                        mode,
                        size: bytes.len() as u64,
                    },
                    bytes,
                ),
            };
            self.send(&writer.entry(entry)?, by)?;
            let mut file = bytes.take(bytes.len() as u64);
            while file.limit() != 0 {
                self.send(&writer.data_from(&mut file)?, by)?;
            }
        }
        let end = self.channel.end()?;
        self.confirm(&end, by)
    }

    pub fn collect(
        &mut self,
        path: &AbsolutePath,
        into: &Path,
        limits: Limits,
        by: Duration,
    ) -> io::Result<()> {
        std::fs::create_dir(into)?;
        let mut tree = Receiver::new(into.to_owned(), limits, Modes::Umasked);
        let collect = self.channel.collect(path.clone())?;
        self.send(&collect, by)?;
        loop {
            match self.receive(by)? {
                Notice::Entry(entry) => tree.entry(&entry)?,
                Notice::Data(data) => tree.data(&data)?,
                Notice::End => return tree.finish(),
                Notice::Failed(why) => return Err(io::Error::other(why)),
                other => panic!("expected a tree, got {other:?}"),
            }
        }
    }

    /// Sandboxd accepts a second command while the driver has one running.
    pub fn probe(&mut self, launch: Launch, by: Duration) -> io::Result<ExitStatus> {
        // Probes count down so their streams stay separate from the channel's.
        let stream = self.probe;
        self.probe -= 1;
        assert!(self.buffered.is_empty() && self.waiting.is_empty());
        let mut wire = Until::new(&self.connection, deadline(by));
        frame::write(&mut wire, &ToSandbox::Start { stream, launch }, &[])?;
        match frame::read(&mut wire)? {
            Some((
                FromSandbox::Failed {
                    stream: id,
                    message,
                },
                _,
            )) if id == stream => return Err(io::Error::other(message)),
            Some((FromSandbox::Done { stream: id }, _)) if id == stream => {}
            other => panic!("expected a probe confirmation, got {other:?}"),
        }
        match frame::read(&mut wire)? {
            Some((FromSandbox::Exited { stream: id, status }, _)) if id == stream => Ok(status),
            other => panic!("expected the probe's exit, got {other:?}"),
        }
    }
}
