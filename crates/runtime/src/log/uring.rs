//! One file operation in flight. A log batch waits for at most the current
//! payload open or read, then syncs its model files before appending.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use io_uring::{IoUring, opcode, squeue, types};

use super::Failure;
use crate::Entry;
use crate::model::Written;
use crate::record::Stored;

mod load;
use load::Load;

pub(crate) enum Completion {
    Pending,
    Appended,
    Loaded(decision::JobId, Result<Box<[u8]>, String>),
}

pub(crate) struct Files {
    // Drop an unsubmitted queue entry before the allocation it points to.
    ring: IoUring,
    file: File,
    pending: Option<Operation>,
    waiting: Option<Batch>,
    loads: VecDeque<Load>,
    notes: Vec<Entry>,
}

enum Operation {
    Load(Load),
    Model {
        current: Written,
        batch: Batch,
    },
    Append {
        line: Vec<u8>,
        written: usize,
        durable: bool,
    },
    Sync,
}

struct Batch {
    models: std::vec::IntoIter<Written>,
    line: Vec<u8>,
    durable: bool,
}

impl Batch {
    fn next(mut self) -> Option<Operation> {
        if let Some(current) = self.models.next() {
            return Some(Operation::Model {
                current,
                batch: self,
            });
        }
        if self.line.is_empty() {
            return self.durable.then_some(Operation::Sync);
        }
        Some(Operation::Append {
            line: self.line,
            written: 0,
            durable: self.durable,
        })
    }
}

impl AsFd for Files {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.ring.as_fd()
    }
}

impl Files {
    pub(crate) fn new(file: &File) -> io::Result<Self> {
        let ring = IoUring::new(1)?;
        if !ring.params().is_feature_rw_cur_pos() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the log needs io_uring writes at the current file position",
            ));
        }
        Ok(Self {
            ring,
            file: file.try_clone()?,
            pending: None,
            waiting: None,
            loads: VecDeque::new(),
            notes: Vec::new(),
        })
    }

    pub(crate) fn submit(
        &mut self,
        line: Vec<u8>,
        durable: bool,
        models: Vec<Written>,
    ) -> Result<(), Failure> {
        let batch = Batch {
            line,
            durable,
            models: models.into_iter(),
        };
        if self.active() {
            assert!(
                matches!(self.pending, Some(Operation::Load(_))) && self.waiting.is_none(),
                "the log waits for each append before the next"
            );
            self.waiting = Some(batch);
        } else if let Some(op) = batch.next() {
            self.write(op)?;
        }
        Ok(())
    }

    pub(crate) fn load(&mut self, job: decision::JobId, stored: Stored) -> Result<(), String> {
        // A target waits for its load before requesting another one.
        self.loads.push_back(Load::new(job, stored)?);
        Ok(())
    }

    pub(crate) fn cancel(&mut self, job: decision::JobId) {
        self.loads.retain(|load| load.job != job);
        if let Some(Operation::Load(load)) = &mut self.pending
            && load.job == job
        {
            load.cancelled = true;
        }
    }

    pub(crate) fn start_read(&mut self) -> io::Result<()> {
        if self.pending.is_none()
            && let Some(load) = self.loads.pop_front()
        {
            self.issue(Operation::Load(load))?;
        }
        Ok(())
    }

    pub(crate) fn notes(&mut self) -> Vec<Entry> {
        std::mem::take(&mut self.notes)
    }

    fn write(&mut self, op: Operation) -> Result<(), Failure> {
        let failure = if matches!(op, Operation::Sync) {
            Failure::Sync
        } else {
            Failure::Append
        };
        self.issue(op).map_err(failure)
    }

    #[expect(
        unsafe_code,
        reason = "the ring borrows owned buffers until completion"
    )]
    fn issue(&mut self, mut op: Operation) -> io::Result<()> {
        if self.pending.is_some() || self.dropped() {
            return Err(io::Error::other("file ring is unavailable"));
        }
        let fd = types::Fd(match &op {
            Operation::Model { current, .. } => current.file.as_raw_fd(),
            _ => self.file.as_raw_fd(),
        });
        let entry = match &mut op {
            Operation::Load(load) => load.entry(),
            Operation::Append { line, written, .. } => {
                let bytes = &line[*written..];
                let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                // -1 uses the cloned file's O_APPEND open file description.
                opcode::Write::new(fd, bytes.as_ptr(), len)
                    .offset(u64::MAX)
                    .build()
            }
            Operation::Sync | Operation::Model { .. } => opcode::Fsync::new(fd)
                .flags(types::FsyncFlags::DATASYNC)
                .build(),
        };
        let entry = entry.flags(squeue::Flags::ASYNC);
        self.pending = Some(op);
        // SAFETY: Files owns the descriptor, pathname or buffer until the sole
        // completion is consumed, including on cancellation and drop. There is
        // no SQ polling and only this function can submit the published entry.
        unsafe { self.ring.submission().push(&entry) }.map_err(io::Error::other)?;
        loop {
            let submitted = self.ring.submit();
            // An interrupted call may have consumed the entry. Never push it
            // twice. A failed, unconsumed entry stays pinned until ring drop.
            if self.ring.submission().is_empty() {
                return Ok(());
            }
            match submitted {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::other("the file request was not submitted"));
                }
            }
        }
    }

    pub(crate) fn complete(&mut self) -> Result<Completion, Failure> {
        self.advance(false)
    }

    pub(crate) fn finish(&mut self) -> Result<bool, Failure> {
        self.loads.clear();
        if let Some(Operation::Load(load)) = &mut self.pending {
            load.cancelled = true;
        }
        while self.active() {
            if matches!(self.advance(true)?, Completion::Appended) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn active(&mut self) -> bool {
        self.pending.is_some() && self.ring.submission().is_empty()
    }

    fn dropped(&mut self) -> bool {
        self.ring.completion().overflow() != 0 || self.ring.submission().dropped() != 0
    }

    fn advance(&mut self, wait: bool) -> Result<Completion, Failure> {
        if !self.active() {
            return Ok(Completion::Pending);
        }
        let Some(result) = self.result(wait) else {
            return Ok(Completion::Pending);
        };
        let Some(op) = self.pending.take() else {
            unreachable!("only an active request has a completion")
        };
        let next = match op {
            Operation::Load(load) => {
                let completion = load.complete(result, &mut self.loads);
                if let Some(op) = self.waiting.take().and_then(Batch::next) {
                    self.write(op)?;
                }
                return Ok(completion);
            }
            _ if result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted) =>
            {
                Some(op)
            }
            Operation::Model { current, batch } => {
                if let Err(error) = result {
                    self.notes.push(current.failure(&error));
                }
                batch.next()
            }
            Operation::Sync => return result.map(|_| Completion::Appended).map_err(Failure::Sync),
            Operation::Append {
                line,
                written,
                durable,
            } => {
                let count = result.map_err(Failure::Append)?;
                if count == 0 {
                    return Err(Failure::Append(io::ErrorKind::WriteZero.into()));
                }
                assert!(
                    count <= line.len() - written,
                    "the kernel wrote past the end of the log buffer"
                );
                let written = written + count;
                if written == line.len() {
                    durable.then_some(Operation::Sync)
                } else {
                    Some(Operation::Append {
                        line,
                        written,
                        durable,
                    })
                }
            }
        };
        if let Some(next) = next {
            self.write(next)?;
            Ok(Completion::Pending)
        } else {
            Ok(Completion::Appended)
        }
    }

    fn result(&mut self, wait: bool) -> Option<io::Result<usize>> {
        loop {
            if let Some(entry) = self.ring.completion().next() {
                let n = entry.result();
                return Some(usize::try_from(n).map_err(|_| io::Error::from_raw_os_error(-n)));
            }
            // The ring starts empty and has room for our sole request and its
            // one completion. A drop can only mean this request was discarded
            // or finished without a report. Never reuse that ring.
            if self.dropped() {
                return Some(Err(io::Error::other("the file ring dropped an entry")));
            }
            if !wait {
                return None;
            }
            // A wait error doesn't release the buffer. Poll the ring descriptor
            // to avoid spinning if the kernel keeps rejecting the wait.
            if let Err(error) = self.ring.submit_and_wait(1)
                && error.kind() != io::ErrorKind::Interrupted
            {
                let _ = stdx::net::wait_readable(&self.ring, crate::LOOK);
            }
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if self.active()
            && let Some(result) = self.result(true)
            && let Some(Operation::Load(load)) = self.pending.take()
        {
            load.discard(result);
        }
    }
}
