//! Wake the execution poller when a blocking file operation completes.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use carrier::socket::Poll;
use rustix::event::{EventfdFlags, eventfd};
use stdx::Context as _;

pub(super) struct Wake {
    token: u64,
    file: File,
}

impl Wake {
    pub(super) fn new(token: u64) -> Result<Self, String> {
        let file = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("opening the record notification")?;
        Ok(Self {
            token,
            file: file.into(),
        })
    }

    pub(super) fn watch(&self, poll: &mut Poll) -> Result<(), String> {
        poll.watch(self.token, &self.file)
            .context("watching the record notification")
    }

    pub(super) fn clear(&mut self, events: &mut Vec<u64>) -> Result<(), String> {
        if events.extract_if(.., |id| *id == self.token).count() != 0 {
            match self.file.read_exact(&mut [0; 8]) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => result.context("reading the record notification")?,
            }
        }
        Ok(())
    }
}

pub(super) struct Worker<Q, R> {
    requests: Sender<Q>,
    replies: Receiver<R>,
    pending: usize,
    limit: usize,
    name: &'static str,
}

impl<Q: Send, R: Send> Worker<Q, R> {
    pub(super) fn start<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        name: &'static str,
        wake: &Wake,
        limit: usize,
        mut handle: impl FnMut(Q) -> R + Send + 'scope,
    ) -> Result<Self, String>
    where
        Q: 'scope,
        R: 'scope,
    {
        let mut signal = wake
            .file
            .try_clone()
            .context("sharing the record notification")?;
        let (requests, operations) = mpsc::channel();
        let (completed, replies) = mpsc::channel();
        thread::Builder::new()
            .name(name.into())
            .spawn_scoped(scope, move || {
                for request in operations {
                    if completed.send(handle(request)).is_err()
                        || signal.write_all(&1u64.to_ne_bytes()).is_err()
                    {
                        break;
                    }
                }
            })
            .context(format_args!("starting the {name}"))?;
        Ok(Self {
            requests,
            replies,
            pending: 0,
            limit,
            name,
        })
    }

    pub(super) fn submit(&mut self, request: Q) -> Result<(), String> {
        // Limit outstanding work without preallocating for the declared capacity.
        assert!(self.pending < self.limit);
        self.requests
            .send(request)
            .map_err(|_| format!("{} stopped", self.name))?;
        self.pending += 1;
        Ok(())
    }

    pub(super) fn idle(&self) -> bool {
        self.pending == 0
    }

    pub(super) fn receive(&mut self) -> Result<Option<R>, String> {
        if self.pending == 0 {
            return Ok(None);
        }
        match self.replies.try_recv() {
            Ok(reply) => {
                self.pending -= 1;
                Ok(Some(reply))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.pending = 0;
                Err(format!("{} stopped before replying", self.name))
            }
        }
    }

    pub(super) fn finish(&mut self) -> Result<R, String> {
        assert_eq!(self.pending, 1);
        self.pending = 0;
        self.replies
            .recv()
            .map_err(|_| format!("{} stopped before replying", self.name))
    }
}
