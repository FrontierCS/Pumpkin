//! One append-only record of the sandboxes a run might own. A completed
//! checkpoint must survive a torn write of the next one.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};

use schema::ir::{Name, Sha256Digest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const FILE: &str = "sandboxes.jsonl";

// A missing last record must not look like reserved space. Each append
// replaces this marker and installs a new one after the checksummed data.
const END: [u8; PAGE] = {
    let mut page = EMPTY;
    page[0] = b'\t';
    page
};

// Avoid rewriting earlier checkpoints on a short write. Alignment does not
// imply atomicity. A damaged frame or a gap prevents a successful sweep.
const PAGE: usize = 4096;
const RESERVED: usize = 32 * PAGE;
const MAX: usize = schema::frame::MAX_BODY_BYTES;
const PREFIX: usize = 68; // ["<64 hex digits>",
const EMPTY: [u8; PAGE] = {
    let mut page = [b' '; PAGE];
    page[PAGE - 1] = b'\n';
    page
};

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Receipt {
    Launch {
        provider: Name,
        launch: Name,
    },
    Pending {
        provider: Name,
        id: String,
        operation: Value,
    },
    Created {
        provider: Name,
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        delete: Option<Deletion>,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Deletion {
    Failed,
    Deleted,
}

impl Receipt {
    pub fn deleted(&self) -> Option<bool> {
        match self {
            Self::Launch { .. } | Self::Pending { .. } => None,
            Self::Created { delete, .. } => Some(*delete == Some(Deletion::Deleted)),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    slot: String,
    receipt: Option<Receipt>,
}

pub struct Snapshot {
    pub slots: BTreeMap<String, Receipt>,
    offset: u64,
}

/// Reserve the first pages before publishing a new run. The caller must
/// sync the file and its directory before issuing any launch.
pub fn initialize(mut file: impl Write) -> io::Result<()> {
    file.write_all(&END)?;
    for _ in 1..RESERVED / PAGE {
        file.write_all(&EMPTY)?;
    }
    Ok(())
}

fn digest(run: &str, offset: u64, bytes: &[u8]) -> Sha256Digest {
    let hash = Sha256::new_with_prefix(run.as_bytes())
        .chain_update(offset.to_le_bytes())
        .chain_update(bytes)
        .finalize();
    Sha256Digest::from(<[u8; 32]>::from(hash))
}

fn damaged(offset: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid ownership journal at byte {offset}"),
    )
}

fn entry(run: &str, offset: u64, frame: &mut Vec<u8>, file: &mut impl Read) -> io::Result<Update> {
    while frame.last() != Some(&b'\n') {
        let at = frame.len();
        if at >= MAX {
            return Err(damaged(offset));
        }
        frame.resize(at + PAGE, 0);
        file.read_exact(&mut frame[at..])?;
    }
    let hash = digest(run, offset, &frame[PREFIX..]);
    if &frame[..2] != b"[\""
        || &frame[2..PREFIX - 2] != hash.hex().as_bytes()
        || &frame[PREFIX - 2..PREFIX] != b"\","
        || frame[frame.len() - 2] != b']'
    {
        return Err(damaged(offset));
    }
    serde_json::from_slice(&frame[PREFIX..frame.len() - 2]).map_err(Into::into)
}

pub const REDO: &str = "sandboxes.next";
pub const REDO_RESERVE: usize = size_of::<u64>() + 2 * PAGE;

/// The previous END and the staged append are the only possible sources
/// for bytes at a torn tail. A valid frame from another offset cannot repair it.
pub fn repair(
    run: &str,
    mut file: impl Read + Seek,
    mut staged: impl Read,
    install: impl FnOnce(u64, &[u8]) -> io::Result<()>,
) -> io::Result<Snapshot> {
    let mut start = [0; 8];
    staged.read_exact(&mut start)?;
    let offset = u64::from_le_bytes(start);
    let mut frame = Vec::new();
    entry(run, offset, &mut frame, &mut staged)?;
    let mut marker = [0; PAGE];
    staged.read_exact(&mut marker)?;
    if marker != END || !offset.is_multiple_of(PAGE as u64) {
        return Err(damaged(offset));
    }
    frame.extend_from_slice(&marker);
    let end = offset
        .checked_add(frame.len() as u64)
        .ok_or_else(|| damaged(offset))?;
    let size = file.seek(SeekFrom::End(0))?;
    let prior = (offset + PAGE as u64).max(RESERVED as u64);
    if size < prior || size > end.max(prior) {
        return Err(damaged(offset));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut tail = Vec::new();
    file.by_ref().take(size - offset).read_to_end(&mut tail)?;
    for (i, &byte) in tail.iter().enumerate() {
        let original = if i < PAGE {
            END[i]
        } else if offset + (i as u64) < prior {
            EMPTY[i % PAGE]
        } else {
            0
        };
        if original != byte && frame.get(i) != Some(&byte) {
            return Err(damaged(offset));
        }
    }
    file.rewind()?;
    let rest = tail.get(frame.len()..).unwrap_or_default();
    let restored = file.take(offset).chain(frame.as_slice()).chain(rest);
    let snapshot = Snapshot::read(run, restored)?;
    if snapshot.offset + PAGE as u64 != end {
        return Err(damaged(offset));
    }
    install(offset, &frame)?;
    Ok(snapshot)
}

/// Progress follows a verified prefix. Only a full snapshot may authorize cleanup.
#[derive(Default)]
pub struct Follow {
    pub slots: BTreeMap<String, Receipt>,
    offset: u64,
}

impl From<Snapshot> for Follow {
    fn from(snapshot: Snapshot) -> Self {
        Self {
            slots: snapshot.slots,
            offset: snapshot.offset,
        }
    }
}

impl Follow {
    pub fn advance(&mut self, run: &str, mut file: impl Read + Seek) -> io::Result<()> {
        file.seek(SeekFrom::Start(self.offset))?;
        self.scan(run, &mut file, true)
    }

    fn scan(&mut self, run: &str, file: &mut impl Read, live: bool) -> io::Result<()> {
        let mut frame = Vec::new();
        let mut cursor = self.offset;
        let mut ended = false;
        loop {
            let mut first = [0];
            if file.read(&mut first)? == 0 || live && first[0] == END[0] {
                break;
            }
            frame.clear();
            frame.push(first[0]);
            frame.resize(PAGE, 0);
            file.read_exact(&mut frame[1..])?;
            if ended && frame != EMPTY {
                return Err(damaged(cursor));
            }
            if frame == END {
                ended = true;
            }
            if ended {
                cursor += PAGE as u64;
                continue;
            }
            assert_eq!(cursor, self.offset);
            let update = entry(run, cursor, &mut frame, file)?;
            match update.receipt {
                None => {
                    self.slots.remove(&update.slot);
                }
                Some(receipt) => {
                    self.slots.insert(update.slot, receipt);
                }
            }
            cursor += frame.len() as u64;
            self.offset = cursor;
        }
        if !live && (!ended || cursor < RESERVED as u64) {
            return Err(damaged(cursor));
        }
        Ok(())
    }
}

impl Snapshot {
    pub fn read(run: &str, mut file: impl Read) -> io::Result<Self> {
        let mut state = Follow::default();
        state.scan(run, &mut file, false)?;
        Ok(Self {
            slots: state.slots,
            offset: state.offset,
        })
    }

    pub fn writer(&self, run: &str) -> Writer {
        Writer {
            run: run.to_owned(),
            next: Some(self.offset),
            frame: Vec::with_capacity(2 * PAGE),
        }
    }
}

/// The owner has exclusive append rights until it drops the run lock.
pub struct Writer {
    run: String,
    next: Option<u64>,
    frame: Vec<u8>,
}

impl Writer {
    /// Use only while creating a fresh run. Reopening requires a verified snapshot.
    pub fn new(run: &str) -> Self {
        Self {
            run: run.to_owned(),
            next: Some(0),
            frame: Vec::with_capacity(2 * PAGE),
        }
    }

    /// The offset of the next update, also unique across a verified reopen.
    /// A failed write leaves the journal without an append position.
    pub fn next_offset(&self) -> Option<u64> {
        self.next
    }

    /// Only a fully written frame advances the cursor. A sync error must
    /// still leave the next slot available to record a known rollback.
    pub fn append(
        &mut self,
        slot: &str,
        receipt: Option<Receipt>,
        write: impl FnOnce(u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let offset = self
            .next
            .ok_or_else(|| io::Error::other("ownership journal write failed"))?;
        self.frame.clear();
        self.frame.resize(PREFIX, 0);
        let update = Update {
            slot: slot.to_owned(),
            receipt,
        };
        serde_json::to_writer(&mut self.frame, &update)?;
        if self.frame.len() > MAX - 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "oversized ownership receipt",
            ));
        }
        let len = (self.frame.len() + 2).next_multiple_of(PAGE);
        self.frame.resize(len - 2, b' ');
        self.frame.extend_from_slice(b"]\n");
        let hash = digest(&self.run, offset, &self.frame[PREFIX..]);
        write!(&mut self.frame[..PREFIX], "[\"{}\",", hash.hex())?;
        self.frame.extend_from_slice(&END);
        self.next = None;
        write(offset, &self.frame)?;
        self.next = Some(offset + len as u64);
        Ok(())
    }
}
