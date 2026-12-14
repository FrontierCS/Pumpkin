use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};

use io_uring::{opcode, squeue, types};
use rustix::fs::{CWD, OFlags};
use stdx::Context as _;

use super::Completion;
use crate::record::{PayloadRead, Stored};

pub(super) struct Load {
    pub(super) job: decision::JobId,
    pub(super) cancelled: bool,
    stored: Stored,
    stage: Stage,
    payload: PayloadRead,
}

enum Stage {
    Open(CString),
    Read(File),
}

impl Load {
    pub(super) fn new(job: decision::JobId, stored: Stored) -> Result<Self, String> {
        let payload = PayloadRead::new(&stored)?;
        let path = CString::new(stored.path.as_os_str().as_encoded_bytes())
            .map_err(|error| format!("{}: {error}", stored.path.display()))?;
        Ok(Self {
            job,
            cancelled: false,
            stored,
            stage: Stage::Open(path),
            payload,
        })
    }

    pub(super) fn entry(&mut self) -> squeue::Entry {
        match &mut self.stage {
            Stage::Open(path) => {
                let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
                opcode::OpenAt::new(types::Fd(CWD.as_raw_fd()), path.as_ptr())
                    .flags(flags.bits().cast_signed())
                    .build()
            }
            Stage::Read(file) => {
                let offset = self.payload.offset();
                let next = self.payload.buffer();
                let len = u32::try_from(next.len()).unwrap_or(u32::MAX);
                opcode::Read::new(types::Fd(file.as_raw_fd()), next.as_mut_ptr(), len)
                    .offset(offset)
                    .build()
            }
        }
    }

    pub(super) fn complete(
        mut self,
        result: io::Result<usize>,
        queue: &mut VecDeque<Self>,
    ) -> Completion {
        if self.cancelled {
            self.discard(result);
            return Completion::Pending;
        }
        let done = match (result, &self.stage) {
            (result, Stage::Read(_)) => self.payload.complete(&self.stored, result),
            (Err(error), Stage::Open(_)) if error.kind() == io::ErrorKind::Interrupted => None,
            (Err(error), Stage::Open(_)) => Some(Err(error).context(self.stored.path.display())),
            (Ok(fd), Stage::Open(_)) => {
                self.stage = Stage::Read(opened(fd));
                None
            }
        };
        if let Some(verified) = done {
            Completion::Loaded(self.job, verified.map(Vec::into_boxed_slice))
        } else {
            queue.push_front(self);
            Completion::Pending
        }
    }

    pub(super) fn discard(self, result: io::Result<usize>) {
        if let (Stage::Open(_), Ok(fd)) = (self.stage, result) {
            drop(opened(fd));
        }
    }
}

#[expect(
    unsafe_code,
    reason = "a successful OpenAt completion transfers a descriptor"
)]
fn opened(fd: usize) -> File {
    let Ok(fd) = i32::try_from(fd) else {
        unreachable!("the completion result was a nonnegative i32")
    };
    // SAFETY: This is the sole completion of OpenAt, with no fixed file slot.
    // Its fresh descriptor belongs to the caller even if the slot was cancelled.
    unsafe { File::from_raw_fd(fd) }
}
