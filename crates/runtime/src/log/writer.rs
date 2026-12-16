//! Encode whole lines, then advance the record cursor at append completion.

use std::path::PathBuf;
use std::time::Duration;
use std::{io, mem};

use serde_json::Value;
use stdx::Context;

use super::{AssetPublished, Cursor, nanos};
use crate::record::Payload;

#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use disk::Log;

#[derive(Debug)]
pub(crate) enum Failure {
    Store(String),
    Append {
        error: io::Error,
        truncated: io::Result<()>,
    },
    Sync(io::Error),
    Lost(String),
}

pub(crate) trait Storage {
    fn now(&self) -> Duration;
    fn sink(&mut self) -> &mut impl Sink;
}

pub(crate) trait Sink {
    fn store(&mut self, payload: Payload) -> Result<(), String>;
    fn append(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
    fn size(&self) -> io::Result<u64>;
    fn truncate(&mut self, size: u64) -> io::Result<()>;
}

pub(crate) struct Encoder<S> {
    path: PathBuf,
    storage: S,
    written: Cursor,
    output: Output,
    pub(super) published: Vec<AssetPublished>,
}

#[derive(Default)]
enum Output {
    #[default]
    Direct,
    Building {
        next: Cursor,
        batch: Append,
    },
    Pending(Cursor),
    Failed,
}

pub(crate) struct Append {
    pub bytes: Vec<u8>,
    pub durable: bool,
    pub payload: Option<Payload>,
    prefix: u64,
    boundaries: Vec<u64>,
}

impl Append {
    fn new(prefix: u64) -> Self {
        Self {
            bytes: Vec::new(),
            durable: false,
            payload: None,
            prefix,
            boundaries: Vec::new(),
        }
    }

    pub(crate) fn write(self, sink: &mut impl Sink) -> Result<(), Failure> {
        // Even a live reader must never see a decision pointing to missing bytes.
        if let Some(payload) = self.payload {
            sink.store(payload).map_err(Failure::Store)?;
        }
        if let Err(error) = sink.append(&self.bytes) {
            let truncated = truncate(sink, self.prefix, self.boundaries);
            return Err(Failure::Append { error, truncated });
        }
        if self.durable {
            sink.sync().map_err(Failure::Sync)?;
        }
        Ok(())
    }
}

// A reader may already have buffered complete lines in a short write.
fn truncate(sink: &mut impl Sink, mut prefix: u64, boundaries: Vec<u64>) -> io::Result<()> {
    if !boundaries.is_empty() {
        let size = sink.size()?;
        if let Some(last) = boundaries.into_iter().rev().find(|&end| end <= size) {
            prefix = last;
        }
    }
    sink.truncate(prefix)
}

impl Cursor {
    fn append(
        &mut self,
        batch: &mut Append,
        mut record: Value,
        at: Duration,
    ) -> Result<(), String> {
        record["seq"] = self.lines.into();
        record["at_ns"] = nanos(at).into();
        let before = batch.bytes.len();
        if before != 0 {
            batch.boundaries.push(self.size);
        }
        serde_json::to_writer(&mut batch.bytes, &record).context("encoding a run log entry")?;
        batch.bytes.push(b'\n');
        self.size += (batch.bytes.len() - before) as u64;
        self.lines += 1;
        Ok(())
    }
}

impl<S: Storage> Encoder<S> {
    pub(crate) fn new(path: PathBuf, storage: S, published: Vec<AssetPublished>) -> Self {
        Self {
            path,
            storage,
            written: Cursor::default(),
            output: Output::Direct,
            published,
        }
    }

    pub(crate) fn begin_batch(&mut self) {
        assert!(
            matches!(self.output, Output::Direct),
            "only one log batch may be open or pending"
        );
        self.output = Output::Building {
            next: self.written,
            batch: Append::new(self.written.size),
        };
    }

    pub(crate) fn abort_batch(&mut self) {
        assert!(
            !matches!(self.output, Output::Pending(_)),
            "a submitted log batch must complete"
        );
        if matches!(self.output, Output::Building { .. }) {
            self.output = Output::Direct;
        }
    }

    /// A nonempty batch must complete before the driver acts on its entries.
    pub(crate) fn finish_batch(&mut self, payload: Option<Payload>) -> Option<Append> {
        let Output::Building { next, mut batch } = mem::take(&mut self.output) else {
            unreachable!("the owner finishes only a batch it began")
        };
        if batch.bytes.is_empty() {
            assert!(payload.is_none());
            return None;
        }
        batch.payload = payload;
        self.output = Output::Pending(next);
        Some(batch)
    }

    pub(crate) fn complete(&mut self, outcome: Result<(), Failure>) -> Result<(), String> {
        let Output::Pending(next) = mem::take(&mut self.output) else {
            unreachable!("only a submitted log batch can have a completion")
        };
        self.recorded(next, outcome)
    }

    fn recorded(&mut self, next: Cursor, outcome: Result<(), Failure>) -> Result<(), String> {
        let path = self.path.display();
        let synced = match outcome {
            Ok(()) => Ok(()),
            Err(Failure::Store(why)) => return Err(why),
            Err(Failure::Append { error, truncated }) => {
                self.output = Output::Failed;
                let why = format!(
                    "{path}: {error}. Usage and cost cover only the log before this failure"
                );
                return crate::failed_also(
                    Err(why),
                    truncated.context(format_args!("truncating {path}")),
                );
            }
            Err(Failure::Lost(why)) => {
                // The batch may be visible. Never reuse its sequence numbers.
                self.output = Output::Failed;
                return Err(format!("{path}: {why}"));
            }
            // A failed sync still follows a complete append. Cleanup can keep logging
            // at the next sequence number, and the final sync covers these lines.
            Err(Failure::Sync(error)) => Err(error),
        };
        self.written = next;
        synced.context(path)
    }

    pub(super) fn append(&mut self, record: Value) -> Result<(), String> {
        match &mut self.output {
            Output::Direct => {}
            Output::Building { next, batch } => {
                return next.append(batch, record, self.storage.now());
            }
            Output::Pending(_) => {
                unreachable!("the owner waits for the previous log batch before appending")
            }
            Output::Failed => {
                return Err(format!(
                    "{} stopped after a write failure",
                    self.path.display()
                ));
            }
        }
        let mut next = self.written;
        let mut batch = Append::new(next.size);
        next.append(&mut batch, record, self.storage.now())?;
        let result = batch.write(self.storage.sink());
        self.recorded(next, result)
    }

    pub(super) fn incomplete(&self) -> bool {
        matches!(self.output, Output::Failed)
    }

    pub(crate) fn sync(&mut self) -> Result<(), String> {
        match &mut self.output {
            Output::Building { batch, .. } => {
                batch.durable = true;
                return Ok(());
            }
            Output::Pending(_) => {
                unreachable!("the owner waits for the submitted batch's own sync")
            }
            Output::Direct | Output::Failed => {}
        }
        self.storage.sink().sync().context(self.path.display())
    }
}
