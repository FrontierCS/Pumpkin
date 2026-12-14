use std::fs::{File, TryLockError};
use std::io::{self, BufReader};
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use ownership::{FILE, Follow, REDO, Snapshot, Writer};
use stdx::Context as _;

use super::{Journal, Storage};
use crate::read_error::{ReadError, failed, open_required};
use crate::{Durable, Host};

pub(crate) struct Disk<'h, H> {
    host: &'h H,
    file: File,
    redo: File,
}

fn run(root: &Path) -> Result<&str, ReadError> {
    root.file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| ReadError::Form("invalid run name".into()))
}

fn malformed(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    )
}

fn failure(path: &Path, why: io::Error) -> ReadError {
    if malformed(why.kind()) {
        ReadError::Form(format!("{}: {why}", path.display()))
    } else {
        failed(path.display())(why)
    }
}

pub(crate) fn snapshot(root: &Path) -> Result<Snapshot, ReadError> {
    let path = root.join(FILE);
    let file = open_required(&path)?;
    Snapshot::read(run(root)?, BufReader::new(file)).map_err(|why| failure(&path, why))
}

pub(crate) fn recover(root: &Path) -> Result<Snapshot, ReadError> {
    let path = root.join(FILE);
    let file = File::options()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(failed(path.display()))?;
    let run = run(root)?;
    let state = match Snapshot::read(run, BufReader::new(&file)) {
        Ok(state) => state,
        Err(why) if !malformed(why.kind()) => return Err(failure(&path, why)),
        Err(why) => {
            let stage = open_required(&root.join(REDO))?;
            ownership::repair(run, BufReader::new(&file), stage, |offset, bytes| {
                file.write_all_at(bytes, offset)
            })
            .map_err(|error| {
                if malformed(error.kind()) {
                    failure(&path, why)
                } else {
                    ReadError::Failed(format!("{}: {why}. Repair failed: {error}", path.display()))
                }
            })?
        }
    };
    // Confirm even a complete tail before erasing provider evidence. A repair
    // must sync its writing descriptor to observe delayed writeback errors.
    file.sync_data().map_err(failed(path.display()))?;
    Ok(state)
}

pub(crate) fn follow(root: &Path, state: &mut Follow) -> Result<(), ReadError> {
    let pid = open_required(&root.join("driver.pid"))?;
    let dir = open_required(root)?;
    for lock in [&dir, &pid] {
        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return follow_live(root, state),
            Err(TryLockError::Error(e)) => return Err(failure(root, e)),
        }
    }
    // Once the writer is gone a prefix can no longer stand in for a complete record.
    *state = snapshot(root)?.into();
    Ok(())
}

fn follow_live(root: &Path, state: &mut Follow) -> Result<(), ReadError> {
    let path = root.join(FILE);
    match state.advance(run(root)?, open_required(&path)?) {
        Ok(()) => Ok(()),
        // The next poll retries the same offset if the writer is filling the last page.
        Err(e) if malformed(e.kind()) => Ok(()),
        Err(e) => Err(failure(&path, e)),
    }
}

impl<'h, H: Host> Disk<'h, H> {
    pub(crate) fn initialize(host: &H, root: &Path) -> Result<(), String> {
        let path = root.join(FILE);
        let redo = root.join(REDO);
        let stage = File::create_new(&redo).context(redo.display())?;
        stage
            .write_all_at(&[0; ownership::REDO_RESERVE], 0)
            .context(redo.display())?;
        host.sync(&stage, Durable::All).context(redo.display())?;
        let file = File::create_new(&path).context(path.display())?;
        ownership::initialize(&file)
            .and_then(|()| host.sync(&file, Durable::All))
            .context(path.display())
    }

    pub(crate) fn open(host: &'h H, root: &Path, writer: Writer) -> Result<Journal<Self>, String> {
        let path = root.join(FILE);
        let file = File::options()
            .write(true)
            .open(&path)
            .context(path.display())?;
        let redo = root.join(REDO);
        let redo = File::options()
            .write(true)
            .open(&redo)
            .context(redo.display())?;
        Ok(Journal {
            writer,
            storage: Self { host, file, redo },
        })
    }
}

impl<H: Host> Storage for Disk<'_, H> {
    fn stage(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.redo.write_all_at(&offset.to_le_bytes(), 0)?;
        self.redo.write_all_at(bytes, 8)?;
        self.host.sync(&self.redo, Durable::Data)
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all_at(bytes, offset)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.host.sync(&self.file, Durable::Data)
    }
}
