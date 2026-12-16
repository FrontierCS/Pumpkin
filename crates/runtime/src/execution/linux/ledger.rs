//! The writer serializes the ownership journal and verdict publication.
//! Each provider job waits for its own reply before writing again.
use std::ops::ControlFlow;
use std::path::Path;
use std::thread::Scope;

use carrier::socket::Poll;
use placement::Placed;

use super::super::ledger::{Reply, Request};
use super::worker::{Wake, Worker};
use crate::Entry;
use crate::record::claim::{Journal, Storage};

pub(super) struct Writer {
    worker: Worker<Request, (Reply, Vec<Entry>)>,
    wake: Wake,
}

impl Writer {
    pub(super) fn start<'scope>(
        scope: &'scope Scope<'scope, '_>,
        placed: &Placed,
        host: &'scope (impl crate::Host + Sync),
        dir: &'scope Path,
        mut journal: Journal<impl Storage + Send + 'scope>,
    ) -> Result<Self, String> {
        let wake = Wake::new(u64::MAX - 1)?;
        // One write per slot, plus one sweep receipt or verdict per run.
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
        let worker = Worker::start(
            scope,
            "record writer",
            &wake,
            limit,
            move |mut request: Request| {
                let mut logged = Vec::new();
                let reply = loop {
                    match request.write(
                        &mut journal,
                        &mut logged,
                        dir,
                        crate::record::disk_steps(host),
                    ) {
                        ControlFlow::Continue(next) => request = Request::Publish(next),
                        ControlFlow::Break(reply) => break reply,
                    }
                };
                (reply, logged)
            },
        )?;
        Ok(Self { worker, wake })
    }

    pub(super) fn watch(&self, poll: &mut Poll) -> Result<(), String> {
        self.wake.watch(poll)
    }

    pub(super) fn submit(&mut self, request: Request) -> Result<(), String> {
        self.worker.submit(request)
    }

    pub(super) fn idle(&self) -> bool {
        self.worker.idle()
    }

    pub(super) fn receive(
        &mut self,
        events: &mut Vec<u64>,
        entries: &mut Vec<Entry>,
    ) -> Result<Vec<Reply>, String> {
        self.wake.clear(events)?;
        let mut replies = Vec::new();
        while let Some((reply, logged)) = self.worker.receive()? {
            entries.extend(logged);
            replies.push(reply);
        }
        Ok(replies)
    }
}
