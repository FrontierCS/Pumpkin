//! Recovery sees only files whose data and directory entry both survived.
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ownership::{Receipt, Snapshot};
use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use stdx::Context as _;

use super::Memory;
use crate::execution::cleanup::Receipts;
use crate::record::claim::{Claim, Journal, Ownership, Storage};
use crate::record::reaps::{self, REAPS};
use crate::record::replace::{self, OUTCOME, Step};
use crate::{Stopped, record};

pub(super) struct Disk {
    run: provider::RunTag,
    files: BTreeMap<PathBuf, Vec<u8>>,
    pub(super) journal: Journal<Buffer>,
    fail_sync: Option<String>,
}

pub(super) struct Buffer {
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
            run: run.clone(),
            files: BTreeMap::new(),
            journal: Journal {
                storage,
                writer: ownership::Writer::new(run.as_str()),
            },
            fail_sync: None,
        }
    }
}

enum Write {
    New,
    Dirty(PathBuf, Vec<u8>),
    Synced(PathBuf, Vec<u8>),
    Linked(PathBuf, PathBuf, Vec<u8>),
    Installed(PathBuf, Vec<u8>),
    Durable,
}

impl Disk {
    fn steps(
        &mut self,
        mut lose_link: impl FnMut() -> bool,
    ) -> impl FnMut(Step<'_>) -> Result<(), String> {
        let mut pending = Write::New;
        move |step| {
            pending = match (std::mem::replace(&mut pending, Write::New), step) {
                (Write::New, Step::CreateNew(path, _)) if self.files.contains_key(path) => {
                    return Err("the temporary verdict already exists".into());
                }
                (Write::New, Step::Write(path, bytes) | Step::CreateNew(path, bytes)) => {
                    Write::Dirty(path.to_owned(), bytes.to_vec())
                }
                (Write::Dirty(path, bytes), Step::SyncFile(sync)) if path == sync => {
                    Write::Synced(path, bytes)
                }
                (Write::Synced(path, bytes), Step::Link(from, to)) if path == from => {
                    if self.files.contains_key(to) {
                        return Err("the verdict was already published".into());
                    }
                    if lose_link() {
                        return Err("the machine stopped before syncing the directory".into());
                    }
                    Write::Linked(path, to.to_owned(), bytes)
                }
                (Write::Linked(path, to, bytes), Step::Remove(from)) if path == from => {
                    Write::Installed(to, bytes)
                }
                (Write::Synced(path, bytes), Step::Rename(from, to)) if path == from => {
                    Write::Installed(to.to_owned(), bytes)
                }
                (Write::Installed(path, bytes), Step::SyncDir(parent))
                    if path.parent() == Some(parent) =>
                {
                    self.files.insert(path, bytes);
                    Write::Durable
                }
                _ => return Err("invalid record write order".into()),
            };
            Ok(())
        }
    }

    fn replace(&mut self, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
        replace::replace(dir, name, bytes, self.steps(|| false))
    }

    fn snapshot(&self) -> Result<Snapshot, String> {
        Snapshot::read(self.run.as_str(), &self.journal.storage.bytes[..]).context(ownership::FILE)
    }

    pub(super) fn restart(&mut self) -> Result<(), String> {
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

    pub(super) fn checkpoint(
        &mut self,
        slot: &str,
        next: Option<&Claim>,
        previous: Option<&Claim>,
    ) -> Result<(), String> {
        if next.is_none() && self.fail_sync.as_deref() == Some(slot) {
            self.fail_sync = None;
            self.journal.storage.fault = Some(Fault::LostSync);
        }
        self.journal.checkpoint(slot, next, previous)
    }

    pub(super) fn claims(&self) -> Result<Vec<Ownership>, String> {
        Ownership::outstanding(self.run.as_str(), self.snapshot()?, self.receipts())
    }

    pub(super) fn receipts(&self) -> &[u8] {
        self.files.get(Path::new(REAPS)).map_or(&[], Vec::as_slice)
    }

    pub(super) fn publish(
        &mut self,
        bytes: &[u8],
        lose_link: impl FnMut() -> bool,
    ) -> Result<(), String> {
        replace::publish(Path::new(""), bytes, self.steps(lose_link))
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
        crashed: bool,
    ) -> Result<(), String> {
        let path = Path::new(record::replace::OUTCOME);
        if let Some(bytes) = self.verdict()
            && let Ok(value) = outcome
        {
            assert_eq!(bytes, record::publication(workflow, value)?);
        }
        let saved = self
            .verdict()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|error| error.to_string())?;
        if crashed {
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

    pub(super) fn into_files(mut self) -> BTreeMap<PathBuf, Vec<u8>> {
        let build = serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "commit": null });
        let header = record::header(&build, &[]);
        self.files
            .insert("record.json".into(), format!("{header:#}\n").into_bytes());
        self.files.insert("driver.pid".into(), b"4242\n".to_vec());
        self.files.insert("driver.log".into(), Vec::new());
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

impl Receipts for Rc<Memory> {
    fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        self.disk.borrow_mut().journal.persist(claim)
    }

    fn record(
        &mut self,
        name: &Name,
        ids: &[SandboxId],
        result: &Result<(), Undeleted>,
    ) -> Result<(), String> {
        let mut disk = self.disk.borrow_mut();
        let previous = disk.receipts().to_vec();
        let run = disk.run.clone();
        reaps::append(
            run.as_str(),
            previous,
            self.clock.now(),
            name,
            ids,
            result,
            |text| disk.replace(Path::new(""), REAPS, text),
        )?;
        Ok(())
    }
}
