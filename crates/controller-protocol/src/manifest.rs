//! A task's tree as the client sends it to the controller: by content.
//!
//! It goes to a store there of files named by their SHA-256, which keeps each for every later
//! send, whatever task, repository or commit names it.
//!
//! The client hashes each tree into a manifest, asks which blobs the controller lacks, and sends
//! the rest by offset. The controller's store admits each complete blob by its SHA-256, as
//! Bazel's remote execution finds missing blobs before a resumable write:
//! <https://github.com/bazelbuild/remote-apis/blob/c2c07e3d718d3d490a4958344d9c3e47de0bfaf3/build/bazel/remote/execution/v2/remote_execution.proto#L350-L362>.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::iter;
use std::path::Path;

use schema::ir::Sha256Digest;
use schema::sandbox::RelativePath;
use sha2::{Digest as _, Sha256};
use stdx::Context as _;

// The first line of a manifest; any change to what a line holds
// changes it. The job runs the client's build to make its tree, but the prune reads every
// manifest in the store, and keeps every blob while one is of a form it can't read.
const FORM: &str = "pumpkin-tree/1";

/// The largest file that a task can send, the limit of the store's first manifest form.
pub const BLOB_BYTES: u64 = 100_000 * (16 << 20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Staged as 0644.
    File,
    /// A file that its owner may execute, staged as 0755, as the builder reads that bit.
    Executable,
    /// A symbolic link, whose blob is its target's text, as Git stores a link.
    Link,
}

impl Kind {
    const fn letter(self) -> char {
        match self {
            Self::File => 'f',
            Self::Executable => 'x',
            Self::Link => 'l',
        }
    }

    fn from_letter(letter: &str) -> Option<Self> {
        match letter {
            "f" => Some(Self::File),
            "x" => Some(Self::Executable),
            "l" => Some(Self::Link),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub digest: Sha256Digest,
    pub size_bytes: u64,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// The files of a tree, sorted by the bytes of their paths, so that equal trees have one text.
pub struct Manifest {
    entries: Vec<Entry>,
}

impl Manifest {
    pub fn new(mut entries: Vec<Entry>) -> Self {
        entries.sort_by(|one, other| one.path.as_bytes().cmp(other.path.as_bytes()));
        Self { entries }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The text that is sent, and that [`Manifest::name`] hashes.
    pub fn text(&self) -> Vec<u8> {
        text_of(&self.entries)
    }

    /// The tree's name, by which the store keeps its manifest.
    pub fn name(&self) -> Sha256Digest {
        digest_of(&text_of(&self.entries))
    }

    pub fn parse(text: &[u8]) -> Result<Self, String> {
        let lines = lines(text)?;
        let entries = lines.map(entry).collect::<Result<_, _>>()?;
        Ok(Self { entries })
    }
}

/// The prune also reads manifests of builds that carried a git bundle. Its row names a blob,
/// just as a file does, but its path is the commit that the bundle holds.
pub fn referenced(text: &[u8]) -> Result<BTreeSet<Sha256Digest>, String> {
    lines(text)?
        .map(|line| {
            if let Some(fields) = line.strip_prefix("b ") {
                let file = entry(&format!("f {fields}"))?;
                if file.path.len() != 40
                    || !file
                        .path
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(format!(
                        "the bundle's path is not a git commit: {}",
                        file.path.escape_debug()
                    ));
                }
                Ok(file.digest)
            } else {
                Ok(entry(line)?.digest)
            }
        })
        .collect()
}

fn lines(text: &[u8]) -> Result<impl Iterator<Item = &str>, String> {
    let text = std::str::from_utf8(text)
        .map_err(|error| format!("the manifest isn't UTF-8 ({error}): expected text"))?;
    let mut lines = text.split_terminator('\n');
    if lines.next() != Some(FORM) {
        return Err(format!(
            "the manifest doesn't start with `{FORM}`: expected a manifest of this Pumpkin's \
                 form"
        ));
    }
    Ok(lines)
}

fn entry(line: &str) -> Result<Entry, String> {
    let wrong = || {
        format!(
            "the manifest's line `{}` isn't `<kind> <sha256> <size> <path>`: expected `f`, `x` \
             or `l`, 64 lowercase hexadecimal digits, a number of bytes and a path",
            line.escape_debug()
        )
    };
    let mut fields = line.splitn(4, ' ');
    let (Some(kind), Some(hex), Some(size), Some(path)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(wrong());
    };
    let kind = Kind::from_letter(kind).ok_or_else(wrong)?;
    let digest = Sha256Digest::from_hex(hex).ok_or_else(wrong)?;
    let size_bytes = size.parse().map_err(|_| wrong())?;
    sendable(path).map_err(|error| {
        format!(
            "the manifest's line `{}` is refused: {error}",
            line.escape_debug()
        )
    })?;
    Ok(Entry {
        kind,
        digest,
        size_bytes,
        path: path.to_owned(),
    })
}

pub fn sha256(bytes: &[u8]) -> Sha256Digest {
    digest_of(bytes)
}

fn digest_of(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

/// The text of a manifest of `entries`, its form's line first.
fn text_of(entries: &[Entry]) -> Vec<u8> {
    let lines = entries.iter().map(|entry| {
        let Entry {
            kind,
            digest,
            size_bytes,
            path,
        } = entry;
        format!("{} {} {size_bytes} {path}\n", kind.letter(), digest.hex())
    });
    let text: String = iter::once(format!("{FORM}\n")).chain(lines).collect();
    text.into_bytes()
}

/// Whether a manifest can hold `path`, which a job's tree would hold, or why not.
pub fn sendable(path: &str) -> Result<(), String> {
    if path.contains(['\n', '\t']) || RelativePath::try_from(path.to_owned()).is_err() {
        return Err(format!(
            "`{}` can't be sent to the controller, whose tree names each file by a line: rename \
             it with no newline or tab, and no empty, `.` or `..` component",
            path.escape_debug()
        ));
    }
    // A job's tree has `.pumpkin` as a link to the controller's one workspace, which a file of the
    // tree's would be written through.
    if path.split('/').next() == Some(workspace::DIR) {
        return Err(format!(
            "`{}` can't be sent to the controller, where a job's `{}` is the controller's own \
             workspace: leave it out of the task",
            path.escape_debug(),
            workspace::DIR
        ));
    }
    Ok(())
}

/// The SHA-256 of the file at `path`, and its length in bytes.
pub fn file_sha256(path: &Path) -> Result<(Sha256Digest, u64), String> {
    let file = File::open(path).context(path.display())?;
    read_sha256(file).context(path.display())
}

/// The SHA-256 of what `file` reads to its end, and how many bytes that is.
pub fn hash_reader(file: impl Read) -> io::Result<(Sha256Digest, u64)> {
    read_sha256(file)
}

fn read_sha256(mut file: impl Read) -> io::Result<(Sha256Digest, u64)> {
    let mut hasher = Hasher(Sha256::new());
    let copied = io::copy(&mut file, &mut hasher)?;
    let Hasher(sha256) = hasher;
    let digest = Sha256Digest::from(<[u8; 32]>::from(sha256.finalize()));
    Ok((digest, copied))
}

struct Hasher(Sha256);

impl Write for Hasher {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
