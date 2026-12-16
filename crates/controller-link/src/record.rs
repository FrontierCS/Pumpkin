//! The wire format and publication order of a controller record copy.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use schema::frame;
use schema::ir::{Mode, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stdx::Context as _;

use super::stream::{self, Unanswered};

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    Directory {
        path: OsString,
    },
    File {
        path: OsString,
        stamp: Stamp,
        mode: Mode,
    },
    /// Bytes of the preceding file, up to the length it named.
    Data,
    Copied {
        unread: Option<String>,
        writer: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub size_bytes: u64,
    pub modified_seconds: i64,
}

pub const MUTABLE: [&str; 4] = [
    ownership::FILE,
    ownership::REDO,
    "reaps.jsonl",
    "outcome.json",
];

/// A reap can run between the last frame and the acknowledgment. Only
/// files that a reap can write need to identify this version of the record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision([Option<Sha256Digest>; MUTABLE.len()]);

impl Revision {
    pub fn matches<R: Read>(
        &self,
        mut open: impl FnMut(&Path) -> Result<Option<R>, String>,
    ) -> Result<bool, String> {
        let mut buffer = [0; 8192];
        for (name, expected) in MUTABLE.into_iter().zip(&self.0) {
            let actual = if let Some(mut file) = open(Path::new(name))? {
                let mut hash = Sha256::new();
                loop {
                    let n = file.read(&mut buffer).context(name)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&buffer[..n]);
                }
                Some(Sha256Digest::from(<[u8; 32]>::from(hash.finalize())))
            } else {
                None
            };
            if actual != *expected {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub struct Received {
    pub writer: Option<String>,
    pub revision: Revision,
}

pub fn decode_held(body: &[u8]) -> Result<BTreeMap<PathBuf, Stamp>, String> {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<(OsString, Stamp)>()
        .map(|entry| entry.map(|(path, stamp)| (PathBuf::from(path), stamp)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .context("reading the list of files the copy holds failed")
}

pub fn changes(
    mut files: BTreeMap<PathBuf, Stamp>,
    mut held: BTreeMap<PathBuf, Stamp>,
) -> impl Iterator<Item = (PathBuf, Stamp)> {
    // A reap can change a file within the same second without changing its size.
    for name in MUTABLE {
        held.remove(Path::new(name));
    }
    // Publish a refreshed outcome after its receipts, then make a new copy visible last.
    let report = files.remove_entry(Path::new("outcome.json"));
    let marker = files.remove_entry(Path::new("record.json"));
    files
        .into_iter()
        .chain(report)
        .chain(marker)
        .filter(move |(name, stamp)| held.get(name) != Some(stamp))
}

#[derive(Default)]
pub struct Entries {
    pub dirs: Vec<PathBuf>,
    pub files: BTreeMap<PathBuf, Stamp>,
    pub unread: Option<String>,
}

/// A record whose driver has let go of it. Names are relative to its root.
pub trait Source {
    type File: Read;

    fn root(&self) -> &Path;
    fn entries(&self) -> Result<Entries, String>;
    /// Only require this build's ownership files when it can read the record.
    fn readable(&self) -> bool;
    fn open(&self, name: &Path, stamp: Stamp) -> Result<(Self::File, Mode), String>;
    /// Check for changes before sending the last bytes that would publish this file.
    fn verify(&self, name: &Path, file: &Self::File, stamp: Stamp) -> Result<(), String>;
    fn writer(&self) -> Option<String>;
}

/// Send an ended record, leaving out immutable files that the copy holds.
pub fn send(output: &mut impl Write, source: &impl Source, body: &[u8]) -> Result<(), String> {
    let root = source.root();
    let held = decode_held(body)?;
    let Entries {
        dirs,
        files,
        mut unread,
    } = source.entries()?;
    for name in MUTABLE {
        let path = Path::new(name);
        let required = held.contains_key(path) || matches!(name, ownership::FILE | ownership::REDO);
        if required && !files.contains_key(path) && source.readable() {
            unread.get_or_insert_with(|| format!("{} is missing", root.join(path).display()));
        }
    }
    let record = Path::new("record.json");
    let refresh = held.contains_key(record);
    if !files.contains_key(record) && unread.is_none() {
        return Err(format!(
            "{} has no record.json to copy: expected a run's record",
            root.display()
        ));
    }
    for path in dirs {
        wrote(
            output,
            &Item::Directory {
                path: path.into_os_string(),
            },
        )?;
    }
    for (name, stamp) in changes(files, held) {
        let publishes = name == record || refresh && name == Path::new("outcome.json");
        if publishes && unread.is_some() {
            continue;
        }
        match source.open(&name, stamp) {
            Ok((file, mode)) => send_file(output, source, &name, stamp, mode, file)?,
            Err(error) => {
                unread.get_or_insert(error);
            }
        }
    }
    let writer = source.writer();
    wrote(output, &Item::Copied { unread, writer })
}

fn send_file<S: Source>(
    output: &mut impl Write,
    source: &S,
    name: &Path,
    stamp: Stamp,
    mode: Mode,
    file: S::File,
) -> Result<(), String> {
    wrote(
        output,
        &Item::File {
            path: name.as_os_str().to_owned(),
            stamp,
            mode,
        },
    )?;
    let mut file = file.take(stamp.size_bytes);
    while file.limit() > 0 {
        let chunk = frame::encode_chunk(&Item::Data, &mut file)
            .map_err(|error| format!("{}: {error}", source.root().join(name).display()))?;
        if file.limit() == 0 {
            source.verify(name, file.get_ref(), stamp)?;
        }
        output
            .write_all(&chunk)
            .and_then(|()| output.flush())
            .context(WRITE_ERROR)?;
    }
    Ok(())
}

const WRITE_ERROR: &str = "writing the record to the client failed";

fn wrote(output: &mut impl Write, head: &Item) -> Result<(), String> {
    frame::write(output, head, &[]).context(WRITE_ERROR)
}

pub trait Destination {
    type File: Write;

    fn held(&self) -> Vec<u8>;

    fn directory(&mut self, path: &Path) -> Result<(), String>;
    fn create(&mut self) -> Result<Self::File, String>;
    fn place(
        &mut self,
        path: &Path,
        file: Self::File,
        stamp: Stamp,
        mode: Mode,
    ) -> Result<Option<Stamp>, String>;
    fn has_record(&self) -> bool;
}

struct Complete<F> {
    file: F,
    stamp: Stamp,
    mode: Mode,
}

impl<F: Write> Complete<F> {
    fn place(self, dest: &mut impl Destination<File = F>, path: &Path) -> Result<bool, Unanswered> {
        let previous = dest
            .place(path, self.file, self.stamp, self.mode)
            .map_err(Unanswered::Failed)?;
        Ok(previous != Some(self.stamp))
    }
}

pub fn transfer<R: Read>(
    dest: &mut impl Destination,
    progress: &mut dyn FnMut(),
    request: impl FnOnce(&[u8]) -> Result<R, Unanswered>,
) -> Result<Result<Received, String>, Unanswered> {
    use Unanswered::Failed;
    // Even a cut can leave complete files behind. Recompute the list on every attempt.
    let mut input = request(&dest.held())?;
    let refresh = dest.has_record();
    let mut updates = [const { None }; MUTABLE.len()];
    let mut marker = None;
    let mut revision = Revision::default();
    loop {
        let (item, body) = match stream::item::<Item>(&mut input)? {
            Ok(item) => item,
            Err(message) => return Ok(Err(message)),
        };
        if !body.is_empty() || marker.is_some() && !matches!(item, Item::Copied { .. }) {
            return Err(Failed(
                "expected record.json last, then the end of the copy, and data only in file parts"
                    .to_owned(),
            ));
        }
        match item {
            Item::Directory { path } => {
                dest.directory(relative(&path).map_err(Failed)?)
                    .map_err(Failed)?;
            }
            Item::File { path, stamp, mode } => {
                let path = relative(&path).map_err(Failed)?;
                let mut file = dest.create().map_err(Failed)?;
                if let Err(message) =
                    contents(&mut input, &mut file, path, stamp.size_bytes, &mut revision)?
                {
                    return Ok(Err(message));
                }
                let complete = Complete { file, stamp, mode };
                if path == Path::new("record.json") {
                    marker = Some(complete);
                } else if refresh && let Some(index) = mutable_index(path) {
                    updates[index] = Some(complete);
                } else if complete.place(dest, path)? {
                    progress();
                }
            }
            Item::Data => {
                return Err(Failed(
                    "file data arrived before its name and size".to_owned(),
                ));
            }
            Item::Copied {
                unread: Some(message),
                ..
            } => {
                return Ok(Err(format!(
                    "{message}: the copy keeps the files that came whole. Once the controller can read the record, copy it again"
                )));
            }
            Item::Copied {
                unread: None,
                writer,
            } => {
                // New deletion receipts can settle the previous journal even
                // though the new journal contains another outstanding ID.
                for (name, update) in MUTABLE.into_iter().zip(updates) {
                    if let Some(complete) = update {
                        complete.place(dest, Path::new(name))?;
                    }
                }
                if let Some(complete) = marker {
                    complete.place(dest, Path::new("record.json"))?;
                } else if !refresh {
                    return Err(Failed("the copy ended without its record.json".to_owned()));
                }
                return Ok(Ok(Received { writer, revision }));
            }
        }
    }
}

fn mutable_index(path: &Path) -> Option<usize> {
    MUTABLE.iter().position(|name| path == Path::new(name))
}

fn contents(
    input: &mut impl Read,
    file: &mut impl Write,
    path: &Path,
    mut left: u64,
    revision: &mut Revision,
) -> Result<Result<(), String>, Unanswered> {
    let mut digest = mutable_index(path).map(|index| (index, Sha256::new()));
    while left > 0 {
        match stream::item::<Item>(input)? {
            Ok((Item::Data, body)) if !body.is_empty() && body.len() as u64 <= left => {
                file.write_all(&body)
                    .context(path.display())
                    .map_err(Unanswered::Failed)?;
                if let Some((_, hash)) = &mut digest {
                    hash.update(&body);
                }
                left -= body.len() as u64;
            }
            Ok(_) => {
                return Err(Unanswered::Failed(format!(
                    "expected 1 to {left} more bytes of the file being copied"
                )));
            }
            Err(message) => return Ok(Err(message)),
        }
    }
    if let Some((index, hash)) = digest {
        revision.0[index] = Some(Sha256Digest::from(<[u8; 32]>::from(hash.finalize())));
    }
    Ok(Ok(()))
}

fn relative(name: &OsStr) -> Result<&Path, String> {
    let path = Path::new(name);
    if name.is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!(
            "`{}` is not a path below the run's record",
            name.display()
        ));
    }
    Ok(path)
}
