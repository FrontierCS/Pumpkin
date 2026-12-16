//! A stream owns one receiver until its last frame. A lease can replay the
//! recorded entries only after the receiver has accepted the whole source.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use schema::frame::MAX_BODY_BYTES;
use schema::sandbox::tree::{self, Limits, Modes, Receiver};
use schema::sandbox::{Entry, RelativePath};
use schema::workflow::Workflow;
use stdx::Context;

use super::Io;

pub(super) trait Destination {
    type Tree: tree::Destination;
    type Reader: Read;

    fn directory(&mut self, path: &Path) -> Result<Self::Tree, String>;
    fn readback(&self, path: &Path) -> Result<Vec<u8>, String>;
    fn staged(&self, path: &Path) -> io::Result<Self::Reader>;
    fn discard(&self, root: &Path) -> io::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    LeaseLog {
        slot: u64,
        lease: decision::LeaseId,
    },
    Collection {
        slot: u64,
        generation: u64,
    },
    Transfer {
        lease: decision::LeaseId,
        number: u64,
    },
}

pub(super) enum Part {
    Entry(Entry),
    Data(Vec<u8>),
}

pub(super) enum Task {
    Prepare(PathBuf),
    Open(PathBuf, Limits),
    Write(Vec<Part>),
    Finish(Option<RelativePath>),
    Next,
    Retire,
}

pub(super) struct Request {
    pub key: Key,
    pub task: Task,
}

pub(super) enum Reply {
    Prepared(Result<(), String>),
    Accepted,
    Collected(Result<Option<Vec<u8>>, String>),
    Staged { entries: u64, bytes: u64 },
    Part(Option<Part>),
    Invalid(String),
    Failed(String),
    Retired(Result<(), String>),
}

pub(super) struct Completion {
    pub key: Key,
    pub reply: Reply,
}

pub(super) struct Queue {
    limit: usize,
    next: u64,
    active: Option<Key>,
    waiting: VecDeque<Request>,
}

impl Queue {
    pub(super) fn new(workflow: &Workflow) -> Self {
        // Each session has at most one pending tree batch. Retire old streams
        // before opening new ones, so cleanup adds at most one earlier cohort.
        let sessions = workflow
            .capacity()
            .phases()
            .into_iter()
            .map(|phase| {
                phase.iter().fold(0usize, |total, (&role, slots)| {
                    let members = 1 + workflow.companions(role);
                    total.saturating_add(members.saturating_mul(slots.get() as usize))
                })
            })
            .max()
            .unwrap_or(0);
        Self {
            limit: sessions.saturating_mul(2),
            next: 0,
            active: None,
            waiting: VecDeque::new(),
        }
    }

    pub(super) fn collection(&mut self, slot: u64) -> Key {
        let generation = self.next;
        self.next += 1;
        Key::Collection { slot, generation }
    }

    pub(super) fn push(&mut self, key: Key, task: Task) {
        assert!(self.waiting.len() < self.limit);
        self.waiting.push_back(Request { key, task });
    }

    pub(super) fn retire(&mut self, key: Key) {
        // A cancelled stream has at most one queued frame. If its open is
        // still queued there is no writer to close and no staging to remove.
        if let Some(index) = self.waiting.iter().position(|request| request.key == key)
            && let Some(request) = self.waiting.remove(index)
            && matches!(request.task, Task::Open(..))
        {
            return;
        }
        assert!(self.waiting.len() < self.limit);
        self.waiting.push_front(Request {
            key,
            task: Task::Retire,
        });
    }

    pub(super) fn cancel_lease_log(&mut self, lease: decision::LeaseId) {
        self.waiting.retain(
            |request| !matches!(request.key, Key::LeaseLog { lease: id, .. } if id == lease),
        );
    }

    pub(super) fn keep(&mut self, sockets: &std::collections::BTreeSet<u64>) {
        self.waiting.retain(|request| {
            matches!(request.task, Task::Retire)
                || matches!(request.key, Key::Collection { slot, .. } if sockets.contains(&slot))
        });
    }

    pub(super) fn start(&mut self, io: &mut dyn Io) -> Result<Option<Completion>, String> {
        if self.active.is_none()
            && let Some(request) = self.waiting.pop_front()
        {
            let key = request.key;
            let completion = io.tree(request)?;
            self.active = Some(key);
            return Ok(completion);
        }
        Ok(None)
    }

    pub(super) fn completed(&mut self, key: Key) {
        assert_eq!(self.active.take(), Some(key));
    }

    pub(super) fn idle(&self) -> bool {
        self.active.is_none() && self.waiting.is_empty()
    }
}

pub(super) struct Service<D: Destination> {
    files: D,
    incoming: BTreeMap<Key, Incoming<D::Tree>>,
    staged: BTreeMap<Key, Staged<D::Reader>>,
}

struct Incoming<T: tree::Destination> {
    root: PathBuf,
    tree: Receiver<T>,
}

struct Staged<R> {
    root: PathBuf,
    entries: VecDeque<Entry>,
    bytes: u64,
    reading: Option<io::Take<R>>,
}

impl<R: Read> Staged<R> {
    fn next(&mut self, files: &impl Destination<Reader = R>) -> Result<Option<Part>, String> {
        if let Some(reader) = &mut self.reading {
            let len = reader.limit().min(MAX_BODY_BYTES as u64);
            let mut bytes = vec![0; usize::try_from(len).map_err(|why| why.to_string())?];
            reader
                .read_exact(&mut bytes)
                .context("reading a staged file")?;
            if reader.limit() == 0 {
                self.reading = None;
            }
            return Ok(Some(Part::Data(bytes)));
        }
        let Some(entry) = self.entries.pop_front() else {
            return Ok(None);
        };
        if let Entry::File { path, size, .. } = &entry
            && *size != 0
        {
            let file = files
                .staged(&self.root.join(path.as_str()))
                .context(format_args!("{path} can't be read back on the host"))?;
            self.reading = Some(file.take(*size));
        }
        Ok(Some(Part::Entry(entry)))
    }
}

impl<D: Destination> Service<D> {
    pub(super) fn new(files: D) -> Self {
        Self {
            files,
            incoming: BTreeMap::new(),
            staged: BTreeMap::new(),
        }
    }

    pub(super) fn files(&self) -> &D {
        &self.files
    }

    pub(super) fn execute(&mut self, request: Request) -> Completion {
        let Request { key, task } = request;
        let reply = match task {
            Task::Prepare(path) => Reply::Prepared(self.files.directory(&path).map(drop)),
            Task::Open(root, limits) => self.open(key, root, limits),
            Task::Write(parts) => {
                for part in parts {
                    let reply = self.write(key, part);
                    if !matches!(reply, Reply::Accepted) {
                        return Completion { key, reply };
                    }
                }
                Reply::Accepted
            }
            Task::Finish(read) => self.finish(key, read),
            Task::Next => self
                .staged
                .get_mut(&key)
                .ok_or_else(|| "no staged source".to_owned())
                .and_then(|staged| staged.next(&self.files))
                .map_or_else(Reply::Failed, Reply::Part),
            Task::Retire => Reply::Retired(self.retire(key)),
        };
        Completion { key, reply }
    }

    fn open(&mut self, key: Key, root: PathBuf, limits: Limits) -> Reply {
        let destination = match self.files.directory(&root) {
            Ok(destination) => destination,
            Err(why) => return Reply::Failed(why),
        };
        let tree = Receiver::new(destination, limits, Modes::Umasked);
        if matches!(key, Key::Transfer { .. }) {
            super::register(
                &mut self.staged,
                key,
                Staged {
                    root: root.clone(),
                    entries: VecDeque::new(),
                    bytes: 0,
                    reading: None,
                },
            );
        }
        super::register(&mut self.incoming, key, Incoming { root, tree });
        Reply::Accepted
    }

    fn write(&mut self, key: Key, part: Part) -> Reply {
        let Some(incoming) = self.incoming.get_mut(&key) else {
            return Reply::Failed("no active tree receiver".into());
        };
        let result = match part {
            Part::Entry(entry) => {
                let result = incoming
                    .tree
                    .entry(&entry)
                    .map_err(|error| match error.kind() {
                        // Only an earlier entry can cause a path conflict in a fresh tree.
                        io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::AlreadyExists => {
                            io::Error::new(io::ErrorKind::InvalidData, error)
                        }
                        _ => error,
                    });
                if result.is_ok()
                    && let Some(staged) = self.staged.get_mut(&key)
                {
                    if let Entry::File { size, .. } = &entry {
                        staged.bytes += size;
                    }
                    // The host's umask may have narrowed these modes on disk.
                    staged.entries.push_back(entry);
                }
                result
            }
            Part::Data(bytes) => incoming.tree.data(&bytes),
        };
        match result {
            Ok(()) => Reply::Accepted,
            Err(why) if why.kind() == io::ErrorKind::InvalidData => Reply::Invalid(why.to_string()),
            Err(why) => Reply::Failed(why.to_string()),
        }
    }

    fn finish(&mut self, key: Key, read: Option<RelativePath>) -> Reply {
        let Some(Incoming { root, tree }) = self.incoming.remove(&key) else {
            return Reply::Failed("no tree to complete".into());
        };
        if let Err(why) = tree.finish() {
            return Reply::Invalid(why.to_string());
        }
        if let Some(staged) = self.staged.get(&key) {
            return Reply::Staged {
                entries: staged.entries.len() as u64,
                bytes: staged.bytes,
            };
        }
        Reply::Collected(
            read.map(|path| self.files.readback(&root.join(path.as_str())))
                .transpose(),
        )
    }

    fn retire(&mut self, key: Key) -> Result<(), String> {
        self.incoming.remove(&key);
        if let Some(staged) = self.staged.remove(&key) {
            drop(staged.reading);
            self.files
                .discard(&staged.root)
                .context(format_args!("{} can't be removed", staged.root.display()))?;
        }
        Ok(())
    }

    pub(super) fn close(&mut self) -> Vec<String> {
        self.incoming.clear();
        let mut notes = Vec::new();
        while let Some(&key) = self.staged.keys().next() {
            if let Err(why) = self.retire(key) {
                notes.push(why);
            }
        }
        notes
    }
}

// A lost notification can close the worker before it sees the final cleanup request.
impl<D: Destination> Drop for Service<D> {
    fn drop(&mut self) {
        self.close();
    }
}
