use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::Scope;

use carrier::socket::Poll;

use super::super::{Load, Loaded, Ready, live, trees};
use super::worker::{Wake, Worker};
use crate::log::{Append, Failure, Sink};
use crate::model::Written;
use crate::record::Stored;
use crate::{Durable, Entry, Host};

struct Write {
    models: Vec<Written>,
    batch: Option<Append>,
}

struct WrittenBatch {
    notes: Vec<Entry>,
    result: Result<(), Failure>,
}

enum TreeWork {
    Run(trees::Request),
    Close,
}

enum TreeReply {
    Done(trees::Completion),
    Closed(Vec<String>),
}

pub(super) struct Files<'a> {
    trees: Worker<TreeWork, TreeReply>,
    cancelled: &'a AtomicBool,
    writer: Worker<Write, WrittenBatch>,
    reader: Worker<Load, Loaded>,
    wake: Wake,
}

impl<'scope> Files<'scope> {
    pub(super) fn start(
        scope: &'scope Scope<'scope, '_>,
        poll: &mut Poll,
        host: &'scope (impl Host + Sync),
        mut sink: impl Sink + Send + 'scope,
        dir: &Path,
        cancelled: &'scope AtomicBool,
    ) -> Result<Self, String> {
        let wake = Wake::new(u64::MAX)?;
        wake.watch(poll)?;
        let writer = Worker::start(scope, "log writer", &wake, 1, move |write: Write| {
            let mut notes = Vec::new();
            for model in write.models {
                if let Err(error) = host.sync(&model.file, Durable::Data) {
                    notes.push(model.failure(&error));
                }
            }
            let result = write.batch.map_or(Ok(()), |batch| batch.write(&mut sink));
            WrittenBatch { notes, result }
        })?;
        let mut store = trees::Service::new(live::Files(dir.to_owned()));
        let trees = Worker::start(scope, "tree storage", &wake, 1, move |work| match work {
            TreeWork::Run(request) => TreeReply::Done(store.execute(request)),
            TreeWork::Close => TreeReply::Closed(store.close()),
        })?;
        let dir = dir.join("payloads");
        let reader = Worker::start(scope, "payload reader", &wake, 1, move |load: Load| {
            let stored = Stored::in_dir(&dir, load.payload);
            Loaded {
                job: load.job,
                result: stored
                    .read(|| cancelled.load(Ordering::Relaxed))
                    .map(Vec::into_boxed_slice),
            }
        })?;
        Ok(Self {
            trees,
            cancelled,
            writer,
            reader,
            wake,
        })
    }

    pub(super) fn tree(
        &mut self,
        request: trees::Request,
    ) -> Result<Option<trees::Completion>, String> {
        self.trees.submit(TreeWork::Run(request))?;
        self.take_tree()
    }

    pub(super) fn append(&mut self, batch: Append, models: Vec<Written>) -> Result<(), String> {
        self.writer.submit(Write {
            models,
            batch: Some(batch),
        })
    }

    pub(super) fn load(&mut self, load: Load) -> Result<(), String> {
        self.cancelled.store(false, Ordering::Relaxed);
        self.reader.submit(load)
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn take_tree(&mut self) -> Result<Option<trees::Completion>, String> {
        match self.trees.receive()? {
            Some(TreeReply::Done(reply)) => Ok(Some(reply)),
            Some(TreeReply::Closed(_)) => Err("tree storage closed unexpectedly".into()),
            None => Ok(None),
        }
    }

    pub(super) fn tree_ready(
        &mut self,
        events: &mut Vec<u64>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        self.wake.clear(events)?;
        if let Some(reply) = self.take_tree()? {
            ready.push(Ready::Tree(reply));
        }
        Ok(())
    }

    pub(super) fn receive(
        &mut self,
        events: &mut Vec<u64>,
        ready: &mut Vec<Ready>,
        entries: &mut Vec<Entry>,
    ) -> Result<(), String> {
        self.wake.clear(events)?;
        if !events.is_empty() {
            return Err("unrecognized execution poll token".into());
        }
        if let Some(done) = self.take_tree()? {
            ready.push(Ready::Tree(done));
        }
        if let Some(loaded) = self.reader.receive()? {
            ready.push(Ready::Loaded(loaded));
        }
        // Complete the log first so an error handling any other event cannot
        // discard an append acknowledgment.
        let result = match self.writer.receive() {
            Ok(Some(done)) => {
                entries.extend(done.notes);
                done.result
            }
            Ok(None) => return Ok(()),
            Err(why) => Err(Failure::Lost(why)),
        };
        ready.insert(0, Ready::Appended(result));
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        late: &mut Option<Result<(), Failure>>,
        models: Vec<Written>,
        entries: &mut Vec<Entry>,
    ) -> Result<(), String> {
        if !self.writer.idle() {
            *late = Some(match self.writer.finish() {
                Ok(done) => {
                    entries.extend(done.notes);
                    done.result
                }
                Err(why) => Err(Failure::Lost(why)),
            });
        }
        let closed = self.close_trees(entries);
        crate::failed_also(closed, self.sync_models(models, entries))
    }

    fn close_trees(&mut self, entries: &mut Vec<Entry>) -> Result<(), String> {
        if !self.trees.idle()
            && let TreeReply::Done(trees::Completion {
                reply: trees::Reply::Retired(Err(why)),
                ..
            }) = self.trees.finish()?
        {
            entries.push(Entry::Note(why));
        }
        self.trees.submit(TreeWork::Close)?;
        let TreeReply::Closed(notes) = self.trees.finish()? else {
            return Err("the tree storage did not close".into());
        };
        entries.extend(notes.into_iter().map(Entry::Note));
        Ok(())
    }

    fn sync_models(
        &mut self,
        models: Vec<Written>,
        entries: &mut Vec<Entry>,
    ) -> Result<(), String> {
        if !models.is_empty() {
            self.writer.submit(Write {
                models,
                batch: None,
            })?;
            entries.extend(self.writer.finish()?.notes);
        }
        Ok(())
    }
}
