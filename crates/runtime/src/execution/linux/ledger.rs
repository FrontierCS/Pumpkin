//! The writer serializes the ownership journal and verdict publication.
//! Each provider job waits for its own reply before writing again.
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use carrier::socket::Poll;
use placement::Placed;
use rustix::event::{EventfdFlags, eventfd};
use stdx::Context as _;

use super::super::ledger::{Reply, Request};
use crate::record::claim::{Journal, Storage};
use crate::{Entry, Stopped};

const WAKE: u64 = u64::MAX - 1;

pub(super) struct Writer {
    requests: Sender<Request>,
    replies: Receiver<(Reply, Vec<Entry>)>,
    wake: File,
    pending: usize,
    limit: usize,
}

pub(super) fn with(
    placed: &Placed,
    host: &(impl crate::Host + Sync),
    dir: &Path,
    mut journal: Journal<impl Storage + Send>,
    run: impl FnOnce(Writer) -> Result<(), Stopped>,
) -> Result<(), Stopped> {
    let wake = File::from(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("opening the record notification")?,
    );
    let mut signal = wake
        .try_clone()
        .context("sharing the record notification")?;
    // Do not preallocate for the declared capacity. A slot can have
    // one write outstanding, plus one sweep receipt or verdict per run.
    let limit = placed
        .workflow()
        .capacity()
        .phases()
        .into_iter()
        .map(|phase| {
            phase
                .values()
                .fold(1usize, |n, slots| n.saturating_add(slots.get() as usize))
        })
        .max()
        .unwrap_or(1);
    let (requests, operations) = mpsc::channel::<Request>();
    let (completed, replies) = mpsc::channel();
    thread::scope(|scope| {
        thread::Builder::new()
            .name("record".into())
            .spawn_scoped(scope, move || {
                for mut request in operations {
                    let mut logged = Vec::new();
                    let reply = loop {
                        match request.write(
                            &mut journal,
                            placed,
                            &mut logged,
                            dir,
                            crate::record::disk_steps(host),
                        ) {
                            ControlFlow::Continue(next) => request = Request::Publish(next),
                            ControlFlow::Break(reply) => break reply,
                        }
                    };
                    if completed.send((reply, logged)).is_err()
                        || signal.write_all(&1u64.to_ne_bytes()).is_err()
                    {
                        break;
                    }
                }
            })
            .context("starting the record writer")?;
        run(Writer {
            requests,
            replies,
            wake,
            pending: 0,
            limit,
        })
    })
}

impl Writer {
    pub(super) fn watch(&self, poll: &mut Poll) -> Result<(), String> {
        poll.watch(WAKE, &self.wake)
            .context("watching the record writer")
    }

    pub(super) fn submit(&mut self, request: Request) -> Result<(), String> {
        assert!(self.pending < self.limit);
        self.requests
            .send(request)
            .map_err(|_| "record writer stopped")?;
        self.pending += 1;
        Ok(())
    }

    pub(super) fn idle(&self) -> bool {
        self.pending == 0
    }

    pub(super) fn receive(
        &mut self,
        events: &mut Vec<u64>,
        entries: &mut Vec<Entry>,
    ) -> Result<Vec<Reply>, String> {
        if events.extract_if(.., |id| *id == WAKE).count() != 0 {
            match self.wake.read_exact(&mut [0; 8]) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => result.context("reading the record notification")?,
            }
        }
        let mut replies = Vec::new();
        loop {
            match self.replies.try_recv() {
                Ok((reply, logged)) => {
                    self.pending -= 1;
                    entries.extend(logged);
                    replies.push(reply);
                }
                Err(TryRecvError::Empty) => return Ok(replies),
                Err(TryRecvError::Disconnected) => return Err("record writer stopped".into()),
            }
        }
    }
}
