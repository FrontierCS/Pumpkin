//! Validate the source before opening the destination. A rejected tree must
//! leave even a destination marked for replacement untouched.

use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

use decision::{Caller, Direction, Event, LeaseId};
use gateway::channel::{Channel, Notice};
use schema::ir::AbsolutePath;
use schema::sandbox::op::TransferEnd;
use schema::sandbox::tree::{self, Limits, Modes, Receiver};
use schema::sandbox::{Entry, Root};
use schema::workflow::ContainerId;
use stdx::Context;

use super::{Destination, Incoming, Io, Owner, Session, Stage, collect, leases};
use crate::sandbox::ENTRIES;

pub(super) type Transfers<T> = VecDeque<Transfer<T>>;

pub(super) struct Transfer<T: tree::Destination> {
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
    phase: Phase<T>,
    entries: VecDeque<Entry>,
    count: u64,
    bytes: u64,
}

enum Phase<T: tree::Destination> {
    Waiting(Limits),
    Collecting(Receiver<T>),
    Collected,
    Entry,
    Data(io::Take<Box<dyn Read>>),
    Confirm,
}

impl<T: tree::Destination> Transfer<T> {
    fn stream(&self) -> Option<u64> {
        match self.phase {
            Phase::Waiting(_) | Phase::Collected => None,
            Phase::Collecting(_) => Some(self.source),
            Phase::Entry | Phase::Data(_) | Phase::Confirm => Some(self.sink),
        }
    }

    fn failure(&self, reason: &str) -> String {
        if matches!(self.phase, Phase::Waiting(_) | Phase::Collecting(_)) {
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

    fn receive(&mut self, part: Notice) -> io::Result<()> {
        match (&mut self.phase, part) {
            (Phase::Collecting(tree), Notice::Entry(entry)) => {
                collect::receive_entry(tree, &entry)?;
                if let Entry::File { size, .. } = &entry {
                    self.bytes += size;
                }
                self.count += 1;
                // Preserve source order and modes even if the staging umask differs.
                self.entries.push_back(entry);
                Ok(())
            }
            (Phase::Collecting(tree), Notice::Data(bytes)) => tree.data(&bytes),
            (phase, Notice::End) => {
                let Phase::Collecting(tree) = std::mem::replace(phase, Phase::Collected) else {
                    return Err(io::Error::other("no source tree is in progress"));
                };
                tree.finish()
            }
            _ => Err(io::Error::other("expected a tree frame")),
        }
    }

    fn advance(
        &mut self,
        files: &mut impl Destination<Tree = T>,
        session: &mut Session,
    ) -> Result<(), String> {
        match &mut self.phase {
            Phase::Waiting(limits) => {
                let tree = files.directory(&self.staging)?;
                let receiver = Receiver::new(tree, *limits, Modes::Umasked);
                session.tree(|channel| channel.collect(self.from.clone()))?;
                self.phase = Phase::Collecting(receiver);
            }
            Phase::Collected => {
                session.tree(|channel| channel.put(self.to.clone(), self.root))?;
                self.phase = Phase::Entry;
            }
            Phase::Entry => {
                if let Some(entry) = self.entries.pop_front() {
                    if let Entry::File { path, size, .. } = &entry
                        && *size != 0
                    {
                        let reader = files
                            .staged(&self.staging.join(path.as_str()))
                            .context(format_args!("{path} can't be read back on the host"))?;
                        self.phase = Phase::Data(reader.take(*size));
                    }
                    session.tree(|channel| channel.entry(entry))?;
                } else {
                    session.tree(Channel::end)?;
                    self.phase = Phase::Confirm;
                }
            }
            Phase::Data(file) => {
                session
                    .tree(|channel| channel.data_from(file))
                    .context("reading a staged file")?;
                if file.limit() == 0 {
                    self.phase = Phase::Entry;
                }
            }
            Phase::Collecting(_) | Phase::Confirm => {}
        }
        Ok(())
    }
}

impl<D: Destination> Owner<'_, D> {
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
        let holder = match holder {
            Caller::Agent(agent) => self.agents.get(&agent),
            Caller::Job(job) => self.jobs.get(&job),
        };
        let Some(&holder) = holder else {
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
            entries: VecDeque::new(),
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
                    Phase::Collected | Phase::Entry | Phase::Data(_) => transfer.sink,
                    Phase::Collecting(_) | Phase::Confirm => {
                        index += 1;
                        continue;
                    }
                };
                let slot = self.slots.get_mut(&id).ok_or("no transfer endpoint")?;
                if slot.session.flushed()
                    && (transfer.stream().is_some() || !slot.session.pending())
                {
                    if let Err(error) = transfer.advance(&mut self.destinations, &mut slot.session)
                    {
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
            Notice::Entry(_) | Notice::Data(_) | Notice::End => {
                if let Err(error) = transfer.receive(notice) {
                    if error.kind() == io::ErrorKind::InvalidData {
                        self.disconnected(
                            io,
                            id,
                            format!("the sandbox sent a malformed tree: {error}"),
                        )?;
                    } else {
                        let why = transfer.failure(&error.to_string());
                        self.abort_transfer(io, index, why)?;
                    }
                }
                return Ok(None);
            }
            Notice::Failed(why) => {
                if matches!(transfer.phase, Phase::Entry | Phase::Data(_)) {
                    let slot = self.slots.get_mut(&id).ok_or("no transfer endpoint")?;
                    slot.session.tree(Channel::end_failed)?;
                    slot.interest(io, id)?;
                }
                TransferEnd::Failed(transfer.failure(&why))
            }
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
                Phase::Waiting(_) | Phase::Collecting(_) => {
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
            slot.session.cancel_tree()?;
            slot.interest(io, id)?;
        }
        self.complete_transfer(io, index, TransferEnd::Failed(why))
    }

    fn complete_transfer(
        &mut self,
        io: &dyn Io,
        index: usize,
        end: TransferEnd,
    ) -> Result<(), String> {
        let transfer = self
            .transfers
            .remove(index)
            .ok_or("no transfer to complete")?;
        self.discard_transfer(&transfer);
        self.transferred(io, transfer.lease, transfer.number, end);
        Ok(())
    }

    pub(super) fn discard_transfers(&mut self) {
        while let Some(transfer) = self.transfers.pop_front() {
            self.discard_transfer(&transfer);
        }
    }

    fn discard_transfer(&mut self, transfer: &Transfer<D::Tree>) {
        if !matches!(transfer.phase, Phase::Waiting(_))
            && let Err(error) = self.destinations.discard(&transfer.staging)
        {
            self.entries.push(crate::Entry::Note(format!(
                "{} can't be removed: {error}",
                transfer.staging.display()
            )));
        }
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
