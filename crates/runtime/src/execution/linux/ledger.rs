//! The writer serializes access to the redo file. Only the driver owns
//! provider jobs, and each job waits for its own reply before writing again.
use std::fs::File;
use std::io::{self, Read as _, Write as _};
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

pub(super) fn with<T>(
    placed: &Placed,
    mut journal: Journal<impl Storage + Send>,
    run: impl FnOnce(Writer) -> Result<T, Stopped>,
) -> Result<T, Stopped> {
    let wake = File::from(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("opening the ownership notification")?,
    );
    let mut signal = wake
        .try_clone()
        .context("sharing the ownership notification")?;
    // Do not preallocate for the declared capacity. A slot can have
    // one write outstanding and a sweep can have one receipt.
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
            .name("ownership".into())
            .spawn_scoped(scope, move || {
                for request in operations {
                    let mut logged = Vec::new();
                    let reply = request.write(&mut journal, placed, &mut logged);
                    if completed.send((reply, logged)).is_err()
                        || signal.write_all(&1u64.to_ne_bytes()).is_err()
                    {
                        break;
                    }
                }
            })
            .context("starting the ownership writer")?;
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
            .context("watching the ownership writer")
    }

    pub(super) fn submit(&mut self, request: Request) -> Result<(), String> {
        assert!(self.pending < self.limit);
        self.requests
            .send(request)
            .map_err(|_| "ownership writer stopped")?;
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
                result => result.context("reading the ownership notification")?,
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
                Err(TryRecvError::Disconnected) => return Err("ownership writer stopped".into()),
            }
        }
    }
}
