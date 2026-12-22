//! `io_uring`, which performs each operation in the kernel and says when it is done.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use std::{io, ptr};

use io_uring::squeue::Entry;
use io_uring::types::{self, SubmitArgs};
use io_uring::{IoUring, opcode};
use rustix::event::PollFlags;
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrAny, SocketFlags, SocketType, ipproto};
use rustix::process::PidfdFlags;

use crate::Machine;
use crate::backend::Backend;
use crate::ops::{Action, Fd, Got, Op, Ops, Pending, canceled, file, handle, number, numbered};

// As many as libxev's loop queues before it has to enter the kernel:
// https://github.com/mitchellh/libxev/blob/451a2bc03644c2b70fb28a808313d12989bfa8e3/src/loop.zig#L12-L16
const ENTRIES: u32 = 256;

/// Marks the completion of a cancel, which says nothing that the canceled operation doesn't.
const CANCEL: u64 = u64::MAX;

/// Has a read or a write go by the file's own position, if it has one.
const NO_OFFSET: u64 = u64::MAX;

/// Dropping it ends what is pending and waits until the kernel no longer uses its buffers.
pub struct Uring<T> {
    ring: IoUring,
    /// What the kernel completed that no poll has taken up yet.
    completed: VecDeque<(u64, i32)>,
    ops: Ops<T, OwnedFd, Held>,
}

#[derive(Default)]
pub struct Held {
    /// The socket of a connect, or the pidfd of the child whose exit the operation waits for.
    fd: Option<OwnedFd>,
    /// Boxed, as the kernel reads it from where it was when the operation was queued.
    address: Option<Box<SocketAddrAny>>,
    canceled: bool,
}

impl<T> Machine for Uring<T> {
    fn new() -> io::Result<Self> {
        let ring = IoUring::new(ENTRIES)?;
        if !ring.params().is_feature_ext_arg() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this kernel's io_uring takes no timeout for a wait: expected Linux 5.11 or later",
            ));
        }
        Ok(Self {
            ring,
            completed: VecDeque::new(),
            ops: Ops::default(),
        })
    }

    fn adopt(&mut self, fd: OwnedFd) -> io::Result<Fd> {
        Ok(handle(fd))
    }
}

impl<T> Backend for Uring<T> {
    type Tag = T;
    type File = OwnedFd;
    type Held = Held;

    fn ops(&mut self) -> &mut Ops<T, OwnedFd, Held> {
        &mut self.ops
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn start(&mut self, op: Op) {
        let Pending { action, held, .. } = self.ops.performing(op);
        match entry(action, held) {
            Ok(entry) => self.queue(&entry.user_data(number(op))),
            Err(error) => self.ops.finish(op, Err(error.into())),
        }
    }

    fn stop(&mut self, op: Op) {
        self.ops.performing(op).held.canceled = true;
        self.queue(
            &opcode::AsyncCancel::new(number(op))
                .build()
                .user_data(CANCEL),
        );
    }

    fn poll(&mut self, wait: Option<Duration>) {
        self.enter(if self.completed.is_empty() {
            wait
        } else {
            Some(Duration::ZERO)
        });
        // One at a time, as restarting an operation can add to them.
        while let Some((op, result)) = self.completed.pop_front() {
            if op != CANCEL {
                self.complete(numbered(op), result);
            }
        }
    }
}

impl<T> Uring<T> {
    fn queue(&mut self, entry: &Entry) {
        // SAFETY: what the entry points to is the operation's buffer or its boxed address. Both
        // stay where they are while the operation is pending, though what owns them may move, and
        // `ops` keeps the operation, untouched, until the kernel completes it. A loop that is
        // dropped waits for that first.
        #[expect(
            unsafe_code,
            reason = "the kernel uses the memory that an entry points to"
        )]
        while unsafe { self.ring.submission().push(entry) }.is_err() {
            self.enter(Some(Duration::ZERO));
        }
    }

    /// Submits what is queued, waits up to `wait` for a completion, and takes those there are.
    fn enter(&mut self, wait: Option<Duration>) {
        let submitter = self.ring.submitter();
        let entered = match wait {
            None => submitter.submit_and_wait(1),
            Some(Duration::ZERO) => submitter.submit(),
            Some(wait) => {
                let time = types::Timespec::from(wait);
                submitter.submit_with_args(1, &SubmitArgs::new().timespec(&time))
            }
        };
        match entered.map_err(|error| Errno::from_io_error(&error).ok_or(error)) {
            // The wait ended early, or the kernel has no room until its completions are taken.
            Ok(_) | Err(Ok(Errno::TIME | Errno::INTR | Errno::BUSY | Errno::AGAIN)) => {}
            Err(error) => unreachable!("entering this loop's own ring failed: {error:?}"),
        }
        let completed = self.ring.completion();
        (self.completed).extend(completed.map(|entry| (entry.user_data(), entry.result())));
    }

    fn complete(&mut self, op: Op, result: i32) {
        let Pending { action, held, .. } = self.ops.performing(op);
        let result = match usize::try_from(result) {
            Ok(result) => Ok(got(action, held, result)),
            Err(_) => match Errno::from_raw_os_error(-result) {
                Errno::INTR if held.canceled => Err(canceled()),
                Errno::INTR => return self.start(op),
                error => Err(error.into()),
            },
        };
        self.ops.finish(op, result);
    }
}

impl<T> Drop for Uring<T> {
    fn drop(&mut self) {
        let pending: Vec<Op> = self.ops.performed().map(|(op, _)| op).collect();
        for op in pending {
            self.stop(op);
        }
        while self.ops.performed().next().is_some() {
            self.poll(None);
        }
    }
}

/// What has the kernel perform `action`, with what `action` needs open for it.
fn entry(action: &mut Action<OwnedFd>, held: &mut Held) -> rustix::io::Result<Entry> {
    Ok(match action {
        Action::Read { fd, buffer } => {
            let room = buffer.spare_capacity_mut();
            let (to, len) = (room.as_mut_ptr().cast(), len(room.len()));
            (opcode::Read::new(raw(file(fd)), to, len).offset(NO_OFFSET)).build()
        }
        Action::Write { fd, buffer, from } => {
            let left = &buffer[*from..];
            let write = opcode::Write::new(raw(file(fd)), left.as_ptr(), len(left.len()));
            write.offset(NO_OFFSET).build()
        }
        Action::Accept { listener } => {
            let accept = opcode::Accept::new(raw(file(listener)), ptr::null_mut(), ptr::null_mut());
            accept
                .flags(SocketFlags::CLOEXEC.bits().cast_signed())
                .build()
        }
        Action::Connect { address } => {
            let family = match address {
                SocketAddr::V4(_) => AddressFamily::INET,
                SocketAddr::V6(_) => AddressFamily::INET6,
            };
            let (stream, tcp) = (SocketType::STREAM, Some(ipproto::TCP));
            let socket = rustix::net::socket_with(family, stream, SocketFlags::CLOEXEC, tcp)?;
            let socket = held.fd.insert(socket);
            let address = (held.address).insert(Box::new(SocketAddrAny::from(*address)));
            let (at, len) = (address.as_ptr().cast(), address.addr_len());
            opcode::Connect::new(raw(socket), at, len).build()
        }
        // A pidfd is readable once its process has exited, which libxev waits for too:
        // https://github.com/mitchellh/libxev/blob/451a2bc03644c2b70fb28a808313d12989bfa8e3/src/watcher/process.zig#L81-L93
        Action::Exited { child } => {
            let pidfd = rustix::process::pidfd_open(*child, PidfdFlags::empty())?;
            let readable = u32::from(PollFlags::IN.bits());
            opcode::PollAdd::new(raw(held.fd.insert(pidfd)), readable).build()
        }
        Action::Timeout { .. } => unreachable!("a timeout is not the kernel's to perform"),
    })
}

/// What `action` got, which the kernel completed with `result`.
#[expect(
    unsafe_code,
    reason = "only the kernel's word says what it wrote and opened"
)]
fn got(action: &mut Action<OwnedFd>, held: &mut Held, result: usize) -> Got<OwnedFd> {
    match action {
        Action::Read { buffer, .. } => {
            // SAFETY: the kernel wrote `result` bytes from the buffer's end on, into the spare
            // capacity that it was given.
            unsafe { buffer.set_len(buffer.len() + result) };
            Got::Bytes(result)
        }
        Action::Write { .. } => Got::Bytes(result),
        Action::Accept { .. } => {
            let Ok(fd) = RawFd::try_from(result) else {
                unreachable!("the kernel accepted a connection as descriptor {result}")
            };
            // SAFETY: the kernel opened this descriptor for this operation alone.
            Got::Opened(unsafe { OwnedFd::from_raw_fd(fd) })
        }
        Action::Connect { .. } => {
            let Some(socket) = held.fd.take() else {
                unreachable!("a connect holds its socket until it completes")
            };
            Got::Opened(socket)
        }
        Action::Exited { .. } | Action::Timeout { .. } => Got::Nothing,
    }
}

fn raw(fd: &OwnedFd) -> types::Fd {
    types::Fd(fd.as_raw_fd())
}

/// As much of `len` as one operation can move.
fn len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
