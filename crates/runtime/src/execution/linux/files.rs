use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::Scope;

use carrier::socket::Poll;

use super::super::{Load, Loaded, Ready};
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

pub(super) struct Files<'a> {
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
            cancelled,
            writer,
            reader,
            wake,
        })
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
