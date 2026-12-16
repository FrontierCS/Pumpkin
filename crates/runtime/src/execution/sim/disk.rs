//! A driver crash preserves visible names. A machine crash can lose an unsynced link.
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ownership::{Receipt, Snapshot};
use schema::ir::Name;
use stdx::Context as _;

use super::{Memory, Observation, SimulationFault, World};
use crate::execution::cleanup::Receipts;
use crate::execution::ledger;
use crate::log::Sink;
use crate::record::claim::{Claim, Journal, Ownership, Storage};
use crate::record::reaps::{self, REAPS};
use crate::record::replace::{self, OUTCOME, Step};
use crate::sandbox::sweep::Deletions;
use crate::{Stopped, record};

pub(super) struct Disk {
    pub(super) dispatched: usize,
    pub(super) crashed: bool,
    run: provider::RunTag,
    files: BTreeMap<PathBuf, Vec<u8>>,
    journal: Journal<Buffer>,
    fail_sync: Option<String>,
    publication: Write,
}

struct Buffer {
    redo: Vec<u8>,
    bytes: Vec<u8>,
    pending: Option<(usize, Vec<u8>)>,
    fault: Option<Fault>,
}

enum Fault {
    ShortWrite,
    TearAllocation,
    RejectAllocation,
    RejectRepair,
    Poisoned,
    LostSync,
}

impl Storage for Buffer {
    fn stage(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut redo = io::Cursor::new(&mut self.redo);
        redo.write_all(&offset.to_le_bytes())?;
        redo.write_all(bytes)
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        assert!(self.pending.is_none());
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        self.fault = match self.fault {
            Some(Fault::ShortWrite | Fault::TearAllocation) => {
                let tear_again = matches!(self.fault, Some(Fault::TearAllocation));
                let count = if tear_again { 1 } else { bytes.len() / 3 };
                let limit = start + count;
                self.bytes.resize(self.bytes.len().max(limit), 0);
                self.bytes[start..limit].copy_from_slice(&bytes[..count]);
                tear_again.then_some(Fault::ShortWrite)
            }
            Some(Fault::RejectAllocation) => Some(Fault::RejectRepair),
            Some(Fault::RejectRepair) => Some(Fault::Poisoned),
            Some(Fault::Poisoned) => unreachable!("a failed repair must stop further writes"),
            None | Some(Fault::LostSync) => {
                self.pending = Some((start, bytes.to_vec()));
                return Ok(());
            }
        };
        Err(io::Error::other("recording the allocated sandbox failed"))
    }

    fn sync(&mut self) -> io::Result<()> {
        if matches!(self.fault, Some(Fault::LostSync)) {
            self.fault = None;
            self.pending = None;
            return Err(io::Error::other("failed to sync the withdrawal"));
        }
        if let Some((offset, bytes)) = self.pending.take() {
            let end = offset + bytes.len();
            self.bytes.resize(self.bytes.len().max(end), 0);
            self.bytes[offset..end].copy_from_slice(&bytes);
        }
        Ok(())
    }
}

impl Disk {
    pub(super) fn new(run: &provider::RunTag) -> Self {
        let mut bytes = Vec::new();
        assert!(ownership::initialize(&mut bytes).is_ok());
        let storage = Buffer {
            redo: vec![0; ownership::REDO_RESERVE],
            bytes,
            pending: None,
            fault: None,
        };
        Self {
            dispatched: 0,
            crashed: false,
            run: run.clone(),
            files: {
                let build =
                    serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "commit": null });
                let header = record::header(&build, &[]);
                BTreeMap::from([
                    ("record.json".into(), format!("{header:#}\n").into_bytes()),
                    ("driver.pid".into(), b"4242\n".to_vec()),
                    ("driver.log".into(), Vec::new()),
                ])
            },
            journal: Journal {
                storage,
                writer: ownership::Writer::new(run.as_str()),
            },
            fail_sync: None,
            publication: Write::New,
        }
    }
}

enum Write {
    New,
    Dirty(PathBuf, Vec<u8>),
    Synced(PathBuf, Vec<u8>),
    Linked(PathBuf, PathBuf),
    Installed(PathBuf),
    Durable,
}

impl Disk {
    fn step(
        files: &mut BTreeMap<PathBuf, Vec<u8>>,
        pending: &mut Write,
        step: Step<'_>,
    ) -> Result<(), String> {
        *pending = match (std::mem::replace(pending, Write::New), step) {
            (Write::New, Step::CreateNew(path, _)) if files.contains_key(path) => {
                return Err("the temporary verdict already exists".into());
            }
            (Write::New, Step::Write(path, bytes) | Step::CreateNew(path, bytes)) => {
                Write::Dirty(path.to_owned(), bytes.to_vec())
            }
            (Write::Dirty(path, bytes), Step::SyncFile(sync)) if path == sync => {
                Write::Synced(path, bytes)
            }
            (Write::Synced(path, bytes), Step::Link(from, to)) if path == from => {
                if files.contains_key(to) {
                    return Err("the verdict was already published".into());
                }
                files.insert(to.to_owned(), bytes);
                Write::Linked(path, to.to_owned())
            }
            (Write::Linked(path, to), Step::Remove(from)) if path == from => Write::Installed(to),
            (Write::Synced(path, bytes), Step::Rename(from, to)) if path == from => {
                files.insert(to.to_owned(), bytes);
                Write::Installed(to.to_owned())
            }
            (Write::Installed(path), Step::SyncDir(parent)) if path.parent() == Some(parent) => {
                Write::Durable
            }
            _ => return Err("invalid record write order".into()),
        };
        Ok(())
    }

    fn replace(&mut self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
        let mut pending = Write::New;
        replace::replace(dir, name, bytes, |step| {
            Self::step(&mut self.files, &mut pending, step)
        })
    }

    fn snapshot(&self) -> Result<Snapshot, String> {
        Snapshot::read(self.run.as_str(), &self.journal.storage.bytes[..]).context(ownership::FILE)
    }

    pub(super) fn restart(&mut self) -> Result<(), String> {
        self.publication = Write::New;
        self.journal.storage.pending = None;
        assert!(matches!(
            self.journal.storage.fault.take(),
            None | Some(Fault::Poisoned)
        ));
        let snapshot = self.snapshot().or_else(|why| {
            let disk = &mut self.journal.storage;
            let mut next = disk.bytes.clone();
            let restored = ownership::repair(
                self.run.as_str(),
                io::Cursor::new(&disk.bytes),
                &disk.redo[..],
                |offset, bytes| {
                    let at = usize::try_from(offset).map_err(io::Error::other)?;
                    next.resize(next.len().max(at + bytes.len()), 0);
                    next[at..at + bytes.len()].copy_from_slice(bytes);
                    Ok(())
                },
            )
            .map_err(|_| why)?;
            disk.bytes = next;
            Ok::<_, String>(restored)
        })?;
        self.journal.writer = snapshot.writer(self.run.as_str());
        Ok(())
    }

    pub(super) fn check_dispatch(&self, which: super::Which, placed: &placement::Placed) {
        let slot = which.record_dir(placed.workflow());
        let Ok(launch) = self.snapshot() else {
            unreachable!("the driver dispatched with an unreadable ownership journal")
        };
        assert!(
            matches!(launch.slots.get(&slot),Some(Receipt::Launch{launch,provider})
            if *launch == which.name() && *provider == placed.placement(which.role()).provider),
            "launch intent must be durable before dispatch for {slot}"
        );
    }

    pub(super) fn fail_write(&mut self) {
        self.journal.storage.fault = Some(Fault::ShortWrite);
    }

    pub(super) fn tear_allocation(&mut self) {
        self.journal.storage.fault = Some(Fault::TearAllocation);
    }

    pub(super) fn reject_allocation(&mut self) {
        self.journal.storage.fault = Some(Fault::RejectAllocation);
    }

    pub(super) fn poisoned(&self) -> bool {
        matches!(self.journal.storage.fault, Some(Fault::Poisoned))
    }

    pub(super) fn fail_removal_sync(&mut self, slot: String) {
        assert!(self.fail_sync.replace(slot).is_none());
    }

    pub(super) fn withdrawing(&mut self, slot: &str) {
        if self.fail_sync.as_deref() == Some(slot) {
            self.fail_sync = None;
            self.journal.storage.fault = Some(Fault::LostSync);
        }
    }

    pub(super) fn claims(&self) -> Result<Vec<Ownership>, String> {
        Ownership::outstanding(self.run.as_str(), self.snapshot()?, self.receipts())
    }

    pub(super) fn receipts(&self) -> &[u8] {
        self.files.get(Path::new(REAPS)).map_or(&[], Vec::as_slice)
    }

    pub(super) fn write(
        &mut self,
        request: ledger::Request,
        logged: &mut Vec<crate::Entry>,
        storage: &Memory,
    ) -> ControlFlow<ledger::Reply, replace::Publication> {
        request.write(&mut self.journal, logged, Path::new(""), |step| {
            match step {
                Step::SyncFile(_) if storage.inject(SimulationFault::Publish) => {
                    return Err("the verdict could not be published".into());
                }
                Step::Link(..) if storage.inject(SimulationFault::LoseVerdictFile) => {
                    self.crashed = true;
                    return Err("the driver stopped before linking the verdict".into());
                }
                Step::SyncDir(_) if storage.inject(SimulationFault::CrashBeforeVerdictSync) => {
                    self.crashed = true;
                    return Err("the driver stopped before syncing the directory".into());
                }
                Step::SyncDir(_) if storage.inject(SimulationFault::FailVerdictDirectory) => {
                    return Err("the verdict directory could not be synced".into());
                }
                _ => {}
            }
            Self::step(&mut self.files, &mut self.publication, step)?;
            match &self.publication {
                Write::Linked(_, to) => {
                    storage.observe(Observation::VerdictLinked);
                    if storage.inject(SimulationFault::LoseLinkedVerdict) {
                        assert!(self.files.remove(to).is_some());
                        self.crashed = true;
                        return Err("the machine stopped before syncing the directory".into());
                    }
                }
                Write::Durable => {
                    storage.observe(Observation::Published);
                    if storage.inject(SimulationFault::LoseVerdictDirectory) {
                        self.crashed = true;
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }

    pub(super) fn published(&self) -> bool {
        matches!(self.publication, Write::Durable)
    }

    pub(super) fn verdict(&self) -> Option<&[u8]> {
        self.files.get(Path::new(OUTCOME)).map(Vec::as_slice)
    }

    pub(super) fn finish(&mut self, outcome: &serde_json::Value) -> Result<(), String> {
        self.replace(Path::new(""), OUTCOME, format!("{outcome:#}\n").as_bytes())
    }

    pub(super) fn complete(
        &mut self,
        workflow: &schema::workflow::Workflow,
        outcome: Result<&decision::Outcome, &Stopped>,
        cleanup_error: Option<&Stopped>,
    ) -> Result<(), String> {
        let path = Path::new(record::replace::OUTCOME);
        if let Ok(value) = outcome {
            assert_eq!(
                self.verdict(),
                Some(record::publication(workflow, value)?.as_slice())
            );
        }
        let saved = self
            .verdict()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|error| error.to_string())?;
        if self.crashed {
            if cleanup_error.is_none()
                && let Some(mut value) = saved
                && record::State::parse(path, &value)?.pending()
            {
                record::completion(&mut value, None)?;
                self.finish(&value)?;
            }
        } else {
            let ended = match cleanup_error {
                Some(error) => Err(error),
                None => outcome,
            };
            let recorded = crate::log::outcome_json(workflow, ended);
            self.finish(&record::final_report(path, saved, recorded)?)?;
        }
        Ok(())
    }

    pub(super) fn before_reap(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let journal = &self.journal.storage;
        with_journal(
            self.files.clone(),
            journal.bytes.clone(),
            journal.redo.clone(),
        )
    }

    pub(super) fn into_files(self) -> BTreeMap<PathBuf, Vec<u8>> {
        let journal = self.journal.storage;
        with_journal(self.files, journal.bytes, journal.redo)
    }
}

fn with_journal(
    mut files: BTreeMap<PathBuf, Vec<u8>>,
    bytes: Vec<u8>,
    redo: Vec<u8>,
) -> BTreeMap<PathBuf, Vec<u8>> {
    files.insert(ownership::FILE.into(), bytes);
    files.insert(ownership::REDO.into(), redo);
    files
}

impl Receipts for World<'_> {
    fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        self.disk.journal.persist(claim)
    }

    fn discover(&mut self, provider: &Name, id: &provider::SandboxId) -> Result<String, String> {
        self.disk.journal.discover(provider, id)
    }

    fn record(&mut self, name: &Name, batch: &Deletions) -> Result<(), String> {
        let disk = &mut self.disk;
        let previous = disk.receipts().to_vec();
        let run = disk.run.clone();
        reaps::append(
            run.as_str(),
            previous,
            self.storage.clock.now(),
            name,
            batch,
            |text| disk.replace(Path::new(""), REAPS, text),
        )?;
        Ok(())
    }
}

impl crate::log::Storage for &Memory {
    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn sink(&mut self) -> &mut impl Sink {
        self
    }
}

impl Sink for &Memory {
    fn store(&mut self, payload: record::Payload) -> Result<(), String> {
        if record::reference(&payload.bytes) != payload.reference {
            return Err("the stored output does not match its reference".into());
        }
        let mut payloads = self.payloads.borrow_mut();
        let mut files = BTreeMap::new();
        let mut pending = Write::New;
        let dir = Path::new("payloads");
        let digest = &payload.reference.digest;
        payload.store(
            dir,
            |_| Ok(payloads.contains_key(digest)),
            |step| {
                if matches!(step, Step::SyncFile(_)) && self.inject(SimulationFault::Payload) {
                    return Err("the payload file could not be synced".into());
                }
                Disk::step(&mut files, &mut pending, step)
            },
        )?;
        if let std::collections::btree_map::Entry::Vacant(slot) = payloads.entry(digest.clone()) {
            assert!(matches!(pending, Write::Durable));
            let bytes = files
                .remove(&dir.join(digest.hex()))
                .ok_or("the payload is missing")?;
            slot.insert(bytes.into_boxed_slice());
        }
        self.observe(Observation::Stored(payload.reference));
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.payloads.borrow().is_empty() && self.inject(SimulationFault::Append) {
            self.bytes
                .borrow_mut()
                .extend_from_slice(&bytes[..bytes.len() - 1]);
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.bytes.borrow_mut().extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        if !self.payloads.borrow().is_empty() && self.inject(SimulationFault::Sync) {
            self.observe(Observation::SyncFailed {
                durable: self.durable.get(),
            });
            return Err(io::Error::other("the output receipt could not be synced"));
        }
        self.durable.set(self.bytes.borrow().len());
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.borrow().len() as u64)
    }

    fn truncate(&mut self, size: u64) -> io::Result<()> {
        let len = usize::try_from(size).map_err(io::Error::other)?;
        let before = self.bytes.borrow().len();
        self.bytes.borrow_mut().truncate(len);
        self.observe(Observation::Truncated { before, after: len });
        Ok(())
    }
}
