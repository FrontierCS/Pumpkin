//! Validate the source before opening the destination. A rejected tree must
//! leave even a destination marked for replacement untouched.

use std::collections::{BTreeSet, VecDeque};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

use decision::{Caller, Direction, Event, LeaseId};
use gateway::channel::Notice;
use schema::ir::AbsolutePath;
use schema::sandbox::Root;
use schema::sandbox::op::TransferEnd;
use schema::sandbox::tree::Limits;
use schema::workflow::ContainerId;

use super::{Incoming, Io, Owner, Slot, Stage, leases, trees};
use crate::sandbox::ENTRIES;

pub(super) type Transfers = VecDeque<Transfer>;

pub(super) struct Transfer {
    lease: LeaseId,
    number: u64,
    holder: u64,
    source: u64,
    sink: u64,
    from: AbsolutePath,
    to: AbsolutePath,
    root: Root,
    by: Duration,
    staging: PathBuf,
    phase: Phase,
    count: u64,
    bytes: u64,
}

enum Phase {
    Waiting(Limits),
    Collecting,
    Collected,
    Putting,
    Reading,
    Confirm,
}

impl Transfer {
    fn key(&self) -> trees::Key {
        trees::Key::Transfer {
            lease: self.lease,
            number: self.number,
        }
    }

    fn stream(&self) -> Option<u64> {
        match self.phase {
            Phase::Waiting(_) | Phase::Collected => None,
            Phase::Collecting => Some(self.source),
            Phase::Putting | Phase::Reading | Phase::Confirm => Some(self.sink),
        }
    }

    fn failure(&self, reason: &str) -> String {
        if matches!(self.phase, Phase::Waiting(_) | Phase::Collecting) {
            return format!("collecting {} failed: {reason}", self.from);
        }
        let (place, rule) = if self.sink == self.holder {
            ("here", ", which must not exist")
        } else if self.root == Root::New {
            (
                "in the runner",
                ", which must not exist: give `--replace` to replace it",
            )
        } else {
            ("in the runner", "")
        };
        let to = &self.to;
        format!(
            "putting the tree at {to} {place} failed: {reason}: the tree's root becomes {to}{rule}"
        )
    }

    fn advance(&mut self, trees: &mut trees::Queue, slot: &mut Slot<'_>) -> Result<(), String> {
        let key = self.key();
        match self.phase {
            Phase::Waiting(limits) => {
                slot.session.collect(self.from.clone())?;
                slot.collector.stage(key);
                trees.push(key, trees::Task::Open(self.staging.clone(), limits));
                self.phase = Phase::Collecting;
            }
            Phase::Collected => {
                slot.session.put_staged(self.to.clone(), self.root)?;
                self.phase = Phase::Putting;
            }
            Phase::Putting => {
                trees.push(key, trees::Task::Next(slot.session.staged_writer()?));
                self.phase = Phase::Reading;
            }
            Phase::Collecting | Phase::Reading | Phase::Confirm => {}
        }
        Ok(())
    }
}

impl Owner<'_> {
    #[expect(clippy::too_many_arguments, reason = "the fields of Action::Transfer")]
    pub(super) fn transfer(
        &mut self,
        io: &mut dyn Io,
        lease: LeaseId,
        holder: Caller,
        transfer: u64,
        container: ContainerId,
        direction: Direction,
        max_bytes: NonZeroU64,
    ) -> Result<(), String> {
        let Some(runner) = self.leases.get(&lease) else {
            return Ok(());
        };
        let member = runner.slot_for(container);
        let slot = self.slots.get(&member).ok_or("missing runner sandbox")?;
        if !matches!(slot.stage, Stage::Lease(leases::Runner::Idle)) {
            return Ok(());
        }
        let Some(holder) = self.caller(holder) else {
            let end = TransferEnd::Failed("the holder's session ended".into());
            self.transferred(io, lease, transfer, end);
            return Ok(());
        };
        let (source, from, sink, to, root) = match direction {
            Direction::Put { tree, to, replace } => {
                let root = if replace { Root::Replaced } else { Root::New };
                (holder, tree, member, to, root)
            }
            Direction::Get { from, to } => (member, from, holder, to, Root::New),
        };
        let staging = PathBuf::from(slot.which.record_dir(self.workflow())).join("transfer");
        self.transfers.push_back(Transfer {
            lease,
            number: transfer,
            holder,
            source,
            from,
            sink,
            to,
            root,
            staging,
            by: runner.collect,
            phase: Phase::Waiting(Limits {
                bytes: max_bytes.get(),
                entries: ENTRIES,
            }),
            count: 0,
            bytes: 0,
        });
        Ok(())
    }

    pub(super) fn transfer_due(&self) -> Duration {
        self.transfers
            .iter()
            .map(|t| t.by)
            .min()
            .unwrap_or(Duration::MAX)
    }

    pub(super) fn advance_transfers(&mut self, io: &mut dyn Io) -> Result<(), String> {
        // One stream per session. The core serializes a lease, but several
        // leases can request the same holder's channel at once.
        let mut held = BTreeSet::new();
        let mut index = 0;
        while let Some(transfer) = self.transfers.get_mut(index) {
            if io.now() >= transfer.by {
                let why =
                    transfer.failure("the sandbox didn't answer before the request's deadline");
                self.abort_transfer(io, index, why)?;
                continue;
            }
            if held.insert(transfer.holder) {
                let id = match transfer.phase {
                    Phase::Waiting(_) => {
                        match self.slots.get(&transfer.holder).map(|slot| &slot.stage) {
                            Some(Stage::Agent | Stage::Running(_)) => {}
                            Some(Stage::Launching {
                                retiring: false, ..
                            }) => {
                                index += 1;
                                continue;
                            }
                            _ => {
                                self.abort_transfer(
                                    io,
                                    index,
                                    "the holder's session ended".into(),
                                )?;
                                continue;
                            }
                        }
                        transfer.source
                    }
                    Phase::Collected | Phase::Putting => transfer.sink,
                    Phase::Collecting | Phase::Reading | Phase::Confirm => {
                        index += 1;
                        continue;
                    }
                };
                let slot = self.slots.get_mut(&id).ok_or("no transfer endpoint")?;
                if slot.session.flushed() && (transfer.stream().is_some() || !slot.busy()) {
                    if let Err(error) = transfer.advance(&mut self.trees, slot) {
                        let why = transfer.failure(&error);
                        self.abort_transfer(io, index, why)?;
                        continue;
                    }
                    slot.interest(io, id)?;
                }
            }
            index += 1;
        }
        Ok(())
    }

    pub(super) fn transfer_ready(
        &mut self,
        io: &mut dyn Io,
        key: trees::Key,
        reply: trees::Reply,
    ) -> Result<(), String> {
        let Some(index) = self.transfers.iter().position(|t| t.key() == key) else {
            return Ok(());
        };
        let transfer = &mut self.transfers[index];
        if io.now() >= transfer.by {
            let why = transfer.failure("the sandbox didn't answer before the request's deadline");
            return self.abort_transfer(io, index, why);
        }
        let id = transfer
            .stream()
            .ok_or("tree completion without a transfer stream")?;
        let slot = self.slots.get_mut(&id).ok_or("missing transfer endpoint")?;
        match (&transfer.phase, reply) {
            (Phase::Collecting, trees::Reply::Accepted) => slot.collector.accepted()?,
            (Phase::Collecting, trees::Reply::Staged { entries, bytes }) => {
                slot.collector.finish();
                transfer.count = entries;
                transfer.bytes = bytes;
                transfer.phase = Phase::Collected;
            }
            (Phase::Reading, trees::Reply::Frame(part)) => {
                let last = part.is_none();
                if let Err(why) = slot.session.queue_part(part) {
                    let why = transfer.failure(&why);
                    return self.abort_transfer(io, index, why);
                }
                transfer.phase = if last { Phase::Confirm } else { Phase::Putting };
                return slot.interest(io, id);
            }
            (_, trees::Reply::Invalid(why)) => {
                return self.disconnected(
                    io,
                    id,
                    format!("the sandbox sent a malformed tree: {why}"),
                );
            }
            (_, trees::Reply::Failed(why)) => {
                let why = transfer.failure(&why);
                return self.abort_transfer(io, index, why);
            }
            _ => return Err("unexpected transfer completion".into()),
        }
        self.resume_input(io, id)
    }

    pub(super) fn transfer_notice(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        notice: Notice,
    ) -> Result<Option<Notice>, String> {
        let Some(index) = self.transfers.iter().position(|t| t.stream() == Some(id)) else {
            return Ok(Some(notice));
        };
        let transfer = &mut self.transfers[index];
        let end = match notice {
            Notice::Failed(why) => TransferEnd::Failed(transfer.failure(&why)),
            Notice::Done => TransferEnd::Moved {
                entries: transfer.count,
                bytes: transfer.bytes,
            },
            other => return Ok(Some(other)),
        };
        self.complete_transfer(io, index, end)?;
        Ok(None)
    }

    pub(super) fn cut_transfer(&mut self, io: &mut dyn Io, lease: LeaseId) -> Result<(), String> {
        if let Some(index) = self.transfers.iter().position(|t| t.lease == lease) {
            let transfer = &self.transfers[index];
            let why = match transfer.phase {
                Phase::Waiting(_) | Phase::Collecting => {
                    transfer.failure("stopped before the tree was whole")
                }
                _ => format!("{} holds only part of the tree", transfer.to),
            };
            self.abort_transfer(
                io,
                index,
                format!("the lease's end cut the transfer short: {why}"),
            )?;
        }
        Ok(())
    }

    pub(super) fn drop_transfers(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        reason: &str,
    ) -> Result<(), String> {
        while let Some(index) = self
            .transfers
            .iter()
            .position(|t| t.source == id || t.sink == id)
        {
            let why = self.transfers[index].failure(reason);
            self.abort_transfer(io, index, why)?;
        }
        Ok(())
    }

    fn abort_transfer(&mut self, io: &mut dyn Io, index: usize, why: String) -> Result<(), String> {
        if let Some(id) = self.transfers[index].stream() {
            let slot = self.slots.get_mut(&id).ok_or("no transfer endpoint")?;
            if slot.session.pending() {
                slot.session.cancel_tree()?;
            }
            slot.interest(io, id)?;
        }
        self.complete_transfer(io, index, TransferEnd::Failed(why))
    }

    fn complete_transfer(
        &mut self,
        io: &mut dyn Io,
        index: usize,
        end: TransferEnd,
    ) -> Result<(), String> {
        let transfer = self
            .transfers
            .remove(index)
            .ok_or("no transfer to complete")?;
        if !matches!(transfer.phase, Phase::Waiting(_)) {
            self.trees.retire(transfer.key());
        }
        self.transferred(io, transfer.lease, transfer.number, end);
        if matches!(transfer.phase, Phase::Collecting)
            && let Some(slot) = self.slots.get_mut(&transfer.source)
        {
            slot.collector.finish();
            self.resume_input(io, transfer.source)?;
        }
        Ok(())
    }

    fn transferred(&mut self, io: &dyn Io, lease: LeaseId, transfer: u64, end: TransferEnd) {
        self.events.push_back((
            io.now(),
            Incoming::Decision(Event::TransferEnded {
                lease,
                transfer,
                end,
            }),
        ));
    }
}
