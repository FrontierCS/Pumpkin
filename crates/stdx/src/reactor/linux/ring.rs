use std::collections::BTreeMap;
use std::io;
use std::ops::Bound::{Excluded, Unbounded};
use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;

use io_uring::{IoUring, opcode, squeue, types};
use rustix::event::PollFlags;
use rustix::io::Errno;

use super::{BATCH, Interest};

const REMOVAL: u64 = 0;

pub(super) struct Ring {
    queue: IoUring,
    // Cancellations can race posted events. Each poll gets a fresh tag, even
    // if its token is reused. Tags past submitted form the FIFO of polls
    // still to arm, including those just made ready.
    last: u64,
    submitted: u64,
    requests: BTreeMap<u64, u64>,
    watches: BTreeMap<u64, Watch>,
}

struct Watch {
    tag: u64,
    interest: Interest,
}

impl Ring {
    pub(super) fn new() -> io::Result<Self> {
        let queue = IoUring::new(BATCH)?;
        if !queue.params().is_feature_nodrop() || !queue.params().is_feature_ext_arg() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the poll ring needs reliable completions and timed waits",
            ));
        }
        Ok(Self {
            queue,
            last: 0,
            submitted: 0,
            requests: BTreeMap::new(),
            watches: BTreeMap::new(),
        })
    }

    pub(super) fn arm(&mut self, id: u64, interest: Interest) -> io::Result<()> {
        if let Some(watch) = self.watches.get(&id) {
            if watch.interest == interest {
                return Ok(());
            }
            self.cancel(watch.tag)?;
        }
        self.schedule(id, interest)
    }

    fn schedule(&mut self, id: u64, interest: Interest) -> io::Result<()> {
        let tag = self
            .last
            .checked_add(1)
            .ok_or_else(|| io::Error::other("poll request IDs exhausted"))?;
        self.last = tag;
        self.watches.insert(id, Watch { tag, interest });
        self.requests.insert(tag, id);
        Ok(())
    }

    pub(super) fn remove(&mut self, id: u64) -> io::Result<()> {
        let tag = self.watches[&id].tag;
        self.cancel(tag)?;
        self.watches.remove(&id);
        Ok(())
    }

    fn cancel(&mut self, tag: u64) -> io::Result<()> {
        if tag <= self.submitted {
            let entry = opcode::PollRemove::new(tag).build().user_data(REMOVAL);
            submit(&mut self.queue, [entry])?;
        }
        self.requests.remove(&tag);
        Ok(())
    }

    pub(super) fn wait(
        &mut self,
        sources: &BTreeMap<u64, impl AsFd>,
        timeout: Duration,
    ) -> io::Result<Vec<u64>> {
        let batch = self.queue.submission().capacity();
        if self.queue.completion().len() < batch {
            let pending = self.requests.range((Excluded(self.submitted), Unbounded));
            let entries = pending.take(batch).map(|(&tag, &id)| {
                let flags = match self.watches[&id].interest {
                    Interest::Read => PollFlags::IN,
                    Interest::Write => PollFlags::OUT,
                    Interest::Both => PollFlags::IN | PollFlags::OUT,
                };
                let fd = types::Fd(sources[&id].as_fd().as_raw_fd());
                self.submitted = tag;
                opcode::PollAdd::new(fd, u32::from(flags.bits()))
                    .build()
                    .user_data(tag)
            });
            submit(&mut self.queue, entries)?;
        }
        let more = self
            .requests
            .last_key_value()
            .is_some_and(|(&tag, _)| tag > self.submitted);
        if !more && self.queue.completion().is_empty() {
            let timeout = types::Timespec::from(timeout.min(Duration::from_secs(i64::MAX as u64)));
            let args = types::SubmitArgs::new().timespec(&timeout);
            if let Err(error) = self.queue.submitter().submit_with_args(1, &args)
                && !matches!(
                    Errno::from_io_error(&error),
                    Some(Errno::TIME | Errno::INTR)
                )
            {
                return Err(error);
            }
        }
        let mut ready = Vec::new();
        for event in self.queue.completion().take(batch) {
            let tag = event.user_data();
            let result = event.result();
            if tag == REMOVAL {
                if result < 0
                    && !matches!(
                        Errno::from_raw_os_error(-result),
                        Errno::NOENT | Errno::ALREADY
                    )
                {
                    return Err(io::Error::from_raw_os_error(-result));
                }
            } else if let Some(id) = self.requests.remove(&tag) {
                if result < 0 {
                    return Err(io::Error::from_raw_os_error(-result));
                }
                ready.push(id);
            }
        }
        if self.queue.completion().overflow() != 0 || self.queue.submission().dropped() != 0 {
            return Err(io::Error::other("the poll ring dropped an event"));
        }
        for &id in &ready {
            self.schedule(id, self.watches[&id].interest)?;
        }
        Ok(ready)
    }
}

#[expect(
    unsafe_code,
    reason = "io_uring requires callers to guarantee the lifetime of request data"
)]
fn submit(queue: &mut IoUring, entries: impl IntoIterator<Item = squeue::Entry>) -> io::Result<()> {
    if !queue.submission().is_empty() {
        return Err(io::Error::other("a previous poll failed to submit"));
    }
    {
        let mut sq = queue.submission();
        for entry in entries {
            // SAFETY: PollAdd and PollRemove carry only integers. No user
            // memory is borrowed. Never resubmit leftover descriptor numbers.
            unsafe { sq.push(&entry) }.map_err(io::Error::other)?;
        }
    }
    while !queue.submission().is_empty() {
        match queue.submit() {
            Ok(0) => return Err(io::Error::other("the poll ring made no progress")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
    Ok(())
}
