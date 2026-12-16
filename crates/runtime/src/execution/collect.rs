//! A collection waits for each batch before consuming more socket input.

use std::collections::BTreeSet;
use std::mem;
use std::path::PathBuf;

use gateway::channel::Notice;
use schema::sandbox::{RelativePath, log_dir, out_dir, pumpkin_dir};
use schema::workflow::Workflow;

use super::trees::{self, Key, Part, Queue, Task};
use super::{Collection, Incoming, Io, Owner, Reply, Which};
use crate::sandbox::PUMPKIN;

pub(super) struct Collector {
    slot: u64,
    root: PathBuf,
    state: State,
    pub buffered: Vec<u8>,
    pub following: Option<Box<Result<Notice, String>>>,
}

enum State {
    Idle,
    Receiving(Key, Option<RelativePath>),
    Writing(Key, Option<RelativePath>),
    Finishing(Key),
    // Drain the remaining frames after a local failure so a shared target
    // can still answer the next request.
    Draining(String),
}

impl Collector {
    pub(super) fn new(slot: u64, which: Which, workflow: &Workflow) -> Self {
        Self {
            slot,
            root: PathBuf::from(which.record_dir(workflow)),
            state: State::Idle,
            buffered: Vec::new(),
            following: None,
        }
    }

    pub(super) fn retarget(&mut self, which: Which, workflow: &Workflow) {
        assert!(!self.busy());
        self.root = PathBuf::from(which.record_dir(workflow));
    }

    pub(super) fn busy(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    pub(super) fn blocked(&self) -> bool {
        matches!(self.state, State::Writing(..) | State::Finishing(_))
    }

    pub(super) fn begin(
        &mut self,
        queue: &mut Queue,
        collection: &Collection,
    ) -> Result<(), String> {
        if self.busy() {
            return Err("a collection is already in progress".into());
        }
        let root = self.root.join(collection.into.as_str());
        let key = queue.collection(self.slot);
        queue.push(key, Task::Open(root, collection.limits));
        self.state = State::Writing(key, collection.read.clone());
        Ok(())
    }

    pub(super) fn stage(&mut self, key: Key) {
        assert!(!self.busy());
        self.state = State::Writing(key, None);
    }

    pub(super) fn part(
        &mut self,
        queue: &mut Queue,
        part: Option<Vec<Part>>,
    ) -> Result<Option<Reply>, String> {
        match mem::replace(&mut self.state, State::Idle) {
            State::Draining(why) => {
                if part.is_none() {
                    return Ok(Some(Reply::Failed(why)));
                }
                self.state = State::Draining(why);
            }
            State::Receiving(key, read) => {
                if let Some(part) = part {
                    queue.push(key, Task::Write(part));
                    self.state = State::Writing(key, read);
                } else {
                    queue.push(key, Task::Finish(read));
                    self.state = State::Finishing(key);
                }
            }
            _ => return Err("the sandbox sent a tree outside a collection".into()),
        }
        Ok(None)
    }

    pub(super) fn waiting(&self, key: Key) -> bool {
        matches!(self.state, State::Writing(id, _) | State::Finishing(id) if id == key)
    }

    pub(super) fn accepted(&mut self) -> Result<(), String> {
        let State::Writing(key, read) = mem::replace(&mut self.state, State::Idle) else {
            return Err("unexpected tree write completion".into());
        };
        self.state = State::Receiving(key, read);
        Ok(())
    }

    pub(super) fn finish(&mut self) {
        // The decoder may already have consumed the end of a cancelled
        // collection. An unrelated op in the same read still needs delivery.
        if matches!(
            self.following.as_deref(),
            Some(Ok(Notice::End | Notice::Failed(_)))
        ) {
            self.following = None;
        }
        self.state = State::Idle;
    }

    pub(super) fn cancel(&mut self, queue: &mut Queue) {
        self.retire(queue);
        self.finish();
    }

    fn retire(&self, queue: &mut Queue) {
        if let State::Writing(key, _) | State::Receiving(key, _) | State::Finishing(key) =
            self.state
            && matches!(key, Key::Collection { .. })
        {
            queue.retire(key);
        }
    }
}

impl Owner<'_> {
    pub(super) fn start_trees(&mut self, io: &mut dyn Io) -> Result<(), String> {
        while let Some(done) = self.trees.start(io)? {
            self.tree_ready(io, done, None)?;
        }
        Ok(())
    }

    pub(super) fn tree_ready(
        &mut self,
        io: &mut dyn Io,
        done: trees::Completion,
        keeping: Option<&BTreeSet<u64>>,
    ) -> Result<(), String> {
        let trees::Completion { key, reply } = done;
        self.trees.completed(key);
        if let trees::Reply::Retired(result) = reply {
            if let Err(why) = result {
                self.entries.push(crate::Entry::Note(why));
            }
            return Ok(());
        }
        if let Key::LeaseLog { slot: id, lease } = key {
            if !self
                .leases
                .get(&lease)
                .is_some_and(super::leases::Lease::open)
            {
                return Ok(());
            }
            let trees::Reply::Prepared(result) = reply else {
                return Err("unexpected lease log completion".into());
            };
            if let Err(why) = result {
                return self.disconnected(
                    io,
                    id,
                    format!("the lease's log can't be made in the record: {why}"),
                );
            }
            self.slots.get_mut(&id).ok_or("missing runner")?.by = self.core.hard_end();
            self.events.push_back((
                io.now(),
                Incoming::Decision(decision::Event::LeaseReady { lease }),
            ));
            return Ok(());
        }
        let Key::Collection { slot: id, .. } = key else {
            return self.transfer_ready(io, key, reply);
        };
        if keeping.is_some_and(|keep| !keep.contains(&id)) {
            return Ok(());
        }
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        if !slot.collector.waiting(key) || (keeping.is_some() && io.now() >= slot.by) {
            return Ok(());
        }
        match reply {
            trees::Reply::Accepted => slot.collector.accepted()?,
            trees::Reply::Invalid(why) => {
                return self.disconnected(
                    io,
                    id,
                    format!("the sandbox sent a malformed tree: {why}"),
                );
            }
            trees::Reply::Failed(why) => {
                slot.collector.retire(&mut self.trees);
                if matches!(slot.collector.state, State::Finishing(_)) {
                    slot.collector.finish();
                    self.reply(io, id, Reply::Failed(why))?;
                } else {
                    slot.collector.state = State::Draining(why);
                }
            }
            trees::Reply::Collected(bytes) => {
                slot.collector.finish();
                self.reply(io, id, bytes.map_or_else(Reply::Failed, Reply::Collected))?;
            }
            _ => return Err("unexpected collection completion".into()),
        }
        self.resume_input(io, id)
    }
}

pub(super) fn out() -> Collection {
    directory(out_dir())
}

pub(super) fn log() -> Collection {
    directory(log_dir())
}

fn directory(into: RelativePath) -> Collection {
    Collection {
        path: pumpkin_dir().join(&into),
        into,
        limits: PUMPKIN,
        read: None,
    }
}
