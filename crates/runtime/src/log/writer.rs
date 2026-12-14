//! Encode whole lines, then advance the record cursor at append completion.

use std::path::PathBuf;
use std::time::Duration;
use std::{fmt, io, mem};

use serde_json::Value;
use stdx::Context;

use super::{AssetPublished, Cursor, nanos};

#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use disk::Log;

#[derive(Debug)]
pub(crate) enum Failure {
    Append(io::Error),
    Sync(io::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Append(error) => write!(f, "appending to the log failed: {error}"),
            Self::Sync(error) => write!(f, "syncing the log failed: {error}"),
        }
    }
}

pub(crate) trait Storage {
    fn now(&self) -> Duration;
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
        bytes: Vec<u8>,
        batch: Batch,
        durable: bool,
    },
    Pending(Batch),
    Failed,
}

struct Batch {
    next: Cursor,
    // A short write can expose complete lines to a live reader before the
    // failed line. Keep the byte offsets between lines until completion.
    boundaries: Vec<u64>,
}

impl Cursor {
    fn append(
        &mut self,
        bytes: &mut Vec<u8>,
        mut record: Value,
        at: Duration,
    ) -> Result<(), String> {
        record["seq"] = self.lines.into();
        record["at_ns"] = nanos(at).into();
        let before = bytes.len();
        serde_json::to_writer(&mut *bytes, &record).context("encoding a run log entry")?;
        bytes.push(b'\n');
        self.size += (bytes.len() - before) as u64;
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
            bytes: Vec::new(),
            batch: Batch {
                next: self.written,
                boundaries: Vec::new(),
            },
            durable: false,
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
    pub(crate) fn finish_batch(&mut self) -> (Vec<u8>, bool) {
        let Output::Building {
            bytes,
            batch,
            durable,
        } = mem::take(&mut self.output)
        else {
            unreachable!("the owner finishes only a batch it began")
        };
        if !bytes.is_empty() {
            self.output = Output::Pending(batch);
        }
        (bytes, durable)
    }

    pub(crate) fn complete(&mut self, outcome: Result<(), Failure>) -> Result<(), String> {
        let Output::Pending(batch) = mem::take(&mut self.output) else {
            unreachable!("only a submitted log batch can have a completion")
        };
        // A failed sync still follows a complete append. Cleanup can keep logging
        // at the next sequence number, and the run's final sync covers these lines.
        let synced = match outcome {
            Ok(()) => Ok(()),
            Err(Failure::Append(error)) => {
                return self.append_failed(&error, &batch.boundaries);
            }
            Err(Failure::Sync(error)) => Err(error),
        };
        self.written = batch.next;
        synced.context(self.path.display())
    }

    pub(super) fn append(&mut self, record: Value) -> Result<(), String> {
        match &mut self.output {
            Output::Direct => {}
            Output::Building { bytes, batch, .. } => {
                if !bytes.is_empty() {
                    batch.boundaries.push(batch.next.size);
                }
                return batch.next.append(bytes, record, self.storage.now());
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
        let mut line = Vec::new();
        next.append(&mut line, record, self.storage.now())?;
        if let Err(error) = self.storage.append(&line) {
            return self.append_failed(&error, &[]);
        }
        self.written = next;
        Ok(())
    }

    fn append_failed(&mut self, error: &io::Error, boundaries: &[u64]) -> Result<(), String> {
        // A reader may already have buffered the prefix. Never replace it with bytes
        // from a later event, even when the truncate succeeds.
        self.output = Output::Failed;
        let path = self.path.display();
        let mut truncate = || {
            let mut prefix = self.written.size;
            if !boundaries.is_empty() {
                let size = self.storage.size()?;
                if let Some(&last) = boundaries.iter().rev().find(|&&end| end <= size) {
                    prefix = last;
                }
            }
            self.storage.truncate(prefix)
        };
        let truncated = truncate().context(format_args!("truncating {path}"));
        let why = format!("{path}: {error}. Usage and cost cover only the log before this failure");
        crate::failed_also(Err(why), truncated)
    }

    pub(crate) fn incomplete(&self) -> bool {
        matches!(self.output, Output::Failed)
    }

    pub(super) fn sync(&mut self) -> Result<(), String> {
        match &mut self.output {
            Output::Building { durable, .. } => {
                *durable = true;
                return Ok(());
            }
            Output::Pending(_) => {
                unreachable!("the owner waits for the submitted batch's own sync")
            }
            Output::Direct | Output::Failed => {}
        }
        self.storage.sync().context(self.path.display())
    }
}
