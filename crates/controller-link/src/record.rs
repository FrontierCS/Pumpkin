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
enum Item {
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
        unread: Option<Unread>,
        writer: Option<String>,
    },
}

/// Why a copy ended without the whole record.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Unread {
    /// The controller couldn't read part of the record.
    Failed { message: String },
    /// The record lacks a file that the copy holds.
    Missing { file: Mutable },
}

impl Unread {
    fn advice(self) -> String {
        match self {
            Self::Failed { message } => format!(
                "{message}: the copy keeps the files that came whole. Once the controller can \
                 read the record, copy it again"
            ),
            Self::Missing { file } => {
                let name = file.name();
                format!(
                    "the controller's record has no {name}, though the copy holds one, which \
                     only a reap writes: remove {name} from the copy, or the whole copy, and \
                     copy the record again"
                )
            }
        }
    }
}

/// As in rsync's quick check, a file of the same size and modification time is already held.
// https://github.com/RsyncProject/rsync/blob/6118037350efb253fdcc11139f1f58a2582d5fe7/generator.c#L666-L690
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub size_bytes: u64,
    pub modified_seconds: i64,
}

/// A file that a reap can write once the driver has let go of the record.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub enum Mutable {
    /// The reap's receipts.
    #[serde(rename = "reaps.jsonl")]
    Receipts,
    /// The outcome of a lost run.
    #[serde(rename = "outcome.json")]
    Outcome,
}

impl Mutable {
    /// Each, in the order a copy places them: a reader takes a copy with an outcome as whole, so
    /// the outcome comes last.
    pub const ALL: [Self; 2] = [Self::Receipts, Self::Outcome];

    /// The file's name in the record.
    pub fn name(self) -> &'static str {
        match self {
            Self::Receipts => "reaps.jsonl",
            Self::Outcome => "outcome.json",
        }
    }

    fn of(path: &Path) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|file| path == Path::new(file.name()))
    }
}

/// A reap can run between the last frame and the acknowledgment. Only
/// files that a reap can write need to identify this version of the record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    receipts: Option<Sha256Digest>,
    outcome: Option<Sha256Digest>,
}

impl Revision {
    fn digest(&mut self, file: Mutable) -> &mut Option<Sha256Digest> {
        match file {
            Mutable::Receipts => &mut self.receipts,
            Mutable::Outcome => &mut self.outcome,
        }
    }

    pub fn matches<R: Read>(
        &self,
        mut open: impl FnMut(&Path) -> Result<Option<R>, String>,
    ) -> Result<bool, String> {
        let mut buffer = [0; 8192];
        let mut actual = Self::default();
        for file in Mutable::ALL {
            let name = file.name();
            *actual.digest(file) = if let Some(mut file) = open(Path::new(name))? {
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
        }
        Ok(actual == *self)
    }
}

pub struct Received {
    pub writer: Option<String>,
    pub revision: Revision,
}

fn decode_held(body: &[u8]) -> Result<BTreeMap<PathBuf, Stamp>, String> {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<(OsString, Stamp)>()
        .map(|entry| entry.map(|(path, stamp)| (PathBuf::from(path), stamp)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .context("reading the list of files the copy holds failed")
}

fn changes(
    mut files: BTreeMap<PathBuf, Stamp>,
    mut held: BTreeMap<PathBuf, Stamp>,
) -> impl Iterator<Item = (PathBuf, Stamp)> {
    // The acknowledgment hashes each mutable file as it arrives, so send them all again.
    for file in Mutable::ALL {
        held.remove(Path::new(file.name()));
    }
    // Send the outcome after the receipts, then the marker for a new copy.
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
    /// Whether this build reads the record's form.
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
        unread,
    } = source.entries()?;
    let mut unread = unread.map(|message| Unread::Failed { message });
    for file in Mutable::ALL {
        let path = Path::new(file.name());
        if held.contains_key(path) && !files.contains_key(path) && source.readable() {
            unread.get_or_insert(Unread::Missing { file });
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
            Err(message) => {
                unread.get_or_insert(Unread::Failed { message });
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
    let mut updates = BTreeMap::new();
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
                } else if refresh && let Some(mutable) = Mutable::of(path) {
                    updates.insert(mutable, complete);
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
                unread: Some(unread),
                ..
            } => return Ok(Err(unread.advice())),
            Item::Copied {
                unread: None,
                writer,
            } => {
                for (mutable, complete) in updates {
                    complete.place(dest, Path::new(mutable.name()))?;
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

fn contents(
    input: &mut impl Read,
    file: &mut impl Write,
    path: &Path,
    mut left: u64,
    revision: &mut Revision,
) -> Result<Result<(), String>, Unanswered> {
    let mut digest = Mutable::of(path).map(|mutable| (mutable, Sha256::new()));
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
    if let Some((mutable, hash)) = digest {
        *revision.digest(mutable) = Some(Sha256Digest::from(<[u8; 32]>::from(hash.finalize())));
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
