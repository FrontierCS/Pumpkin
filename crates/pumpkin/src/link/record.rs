//! The wire format and publication order of a controller record copy.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use schema::ir::Mode;
use serde::{Deserialize, Serialize};
use stdx::Context as _;

use super::stream::{self, Unanswered};

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Item {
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
pub(crate) struct Stamp {
    pub(crate) size_bytes: u64,
    pub(crate) modified_seconds: i64,
}

pub(crate) const MUTABLE: [&str; 4] = [
    ownership::FILE,
    ownership::REDO,
    "reaps.jsonl",
    "outcome.json",
];

pub(crate) fn decode_held(body: &[u8]) -> Result<BTreeMap<PathBuf, Stamp>, String> {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<(OsString, Stamp)>()
        .map(|entry| entry.map(|(path, stamp)| (PathBuf::from(path), stamp)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .context("reading the list of files the copy holds failed")
}

pub(crate) fn changes(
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

pub(crate) trait Destination {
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

pub(crate) fn transfer<R: Read>(
    dest: &mut impl Destination,
    progress: &mut dyn FnMut(),
    request: impl FnOnce(&[u8]) -> Result<R, Unanswered>,
) -> Result<Result<Option<String>, String>, Unanswered> {
    use Unanswered::Failed;
    // Even a cut can leave complete files behind. Recompute the list on every attempt.
    let mut input = request(&dest.held())?;
    let mut marker = None;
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
                if let Err(message) = contents(&mut input, &mut file, path, stamp.size_bytes)? {
                    return Ok(Err(message));
                }
                if path == Path::new("record.json") {
                    marker = Some((file, stamp, mode));
                } else if dest.place(path, file, stamp, mode).map_err(Failed)? != Some(stamp) {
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
                if let Some((file, stamp, mode)) = marker {
                    dest.place(Path::new("record.json"), file, stamp, mode)
                        .map_err(Failed)?;
                } else if !dest.has_record() {
                    return Err(Failed("the copy ended without its record.json".to_owned()));
                }
                return Ok(Ok(writer));
            }
        }
    }
}

fn contents(
    input: &mut impl Read,
    file: &mut impl Write,
    path: &Path,
    mut left: u64,
) -> Result<Result<(), String>, Unanswered> {
    while left > 0 {
        match stream::item::<Item>(input)? {
            Ok((Item::Data, body)) if !body.is_empty() && body.len() as u64 <= left => {
                file.write_all(&body)
                    .context(path.display())
                    .map_err(Unanswered::Failed)?;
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
