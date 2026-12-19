//! A tree or a build hashed into the manifest that the client sends, with where the bytes of each
//! of its blobs are.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use controller_protocol::manifest::{
    BLOB_BYTES, Entry, Kind, Manifest, file_sha256, sendable, sha256,
};
use schema::ir::Sha256Digest;
use stdx::Context as _;

#[derive(Clone, Debug, PartialEq, Eq)]
/// Where a blob's bytes are.
pub(crate) enum Source {
    /// A file of the tree.
    File(PathBuf),
    /// A symbolic link's target, its text.
    Text(Vec<u8>),
}

impl Source {
    pub(crate) fn at(&self, from: u64, expected_bytes: u64) -> Result<Box<dyn Read + '_>, String> {
        let changed = || {
            format!(
                "{} changed since the task was hashed: send the task again",
                shown(self)
            )
        };
        match self {
            Self::File(path) => {
                let mut file = File::open(path).context(path.display())?;
                if file.metadata().context(path.display())?.len() != expected_bytes {
                    return Err(changed());
                }
                file.seek(SeekFrom::Start(from)).context(path.display())?;
                Ok(Box::new(file))
            }
            Self::Text(text) => {
                let rest = usize::try_from(from).ok().and_then(|from| text.get(from..));
                Ok(Box::new(rest.ok_or_else(changed)?))
            }
        }
    }
}

/// A manifest, and where the bytes of each blob that it names are.
pub(crate) struct Hashed {
    pub(crate) manifest: Manifest,
    pub(crate) sources: BTreeMap<Sha256Digest, Source>,
}

impl Hashed {
    /// How a message names the blob with `digest`.
    pub(crate) fn shown(&self, digest: &Sha256Digest) -> String {
        (self.sources.get(digest)).map_or_else(|| format!("the blob {}", digest.hex()), shown)
    }
}

/// The manifest of a tree, and where its blobs are: each file below `top` whose path is in
/// `files`, which lists NUL-ended paths as `git ls-files -z` does.
///
/// A path listed twice is taken once; one that is gone, or is a directory, as a submodule's is, is
/// left out. It fails on a path that a manifest
/// can't hold, a file that is neither a regular file nor a symbolic link, or one over
/// `BLOB_BYTES`.
pub(crate) fn hash(top: &Path, files: &[u8]) -> Result<Hashed, String> {
    let mut entries = Vec::new();
    let mut sources = BTreeMap::new();
    // A path listed twice, as git lists one in a merge's conflict once for each of its stages.
    let mut seen = BTreeSet::new();
    for listed in files
        .split(|byte| *byte == 0)
        .filter(|file| !file.is_empty() && seen.insert(*file))
    {
        let Ok(path) = std::str::from_utf8(listed) else {
            return Err(format!(
                "`{}` isn't UTF-8, so it can't be sent to the controller, whose tree names each \
                 file by a line of text: rename it",
                String::from_utf8_lossy(listed).escape_debug()
            ));
        };
        sendable(path)?;
        let file = top.join(std::ffi::OsStr::from_bytes(listed));
        let metadata = match fs::symlink_metadata(&file) {
            Ok(metadata) => metadata,
            // Listed by git, but removed since.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context(file.display()),
        };
        let kind = metadata.file_type();
        let (kind, source) = if kind.is_symlink() {
            let target = fs::read_link(&file).context(file.display())?;
            (
                Kind::Link,
                Source::Text(target.as_os_str().as_bytes().to_vec()),
            )
        } else if kind.is_file() {
            let executable = metadata.permissions().mode() & 0o100 != 0;
            let kind = if executable {
                Kind::Executable
            } else {
                Kind::File
            };
            (kind, Source::File(file))
        } else if kind.is_dir() {
            continue;
        } else {
            return Err(format!(
                "{} is neither a file nor a symbolic link, so it can't be sent to the controller: \
                 remove it, or move it out of the directories that the task names",
                file.display()
            ));
        };
        let (digest, size_bytes) = hashed(&source)?;
        entries.push(Entry {
            kind,
            digest: digest.clone(),
            size_bytes,
            path: path.to_owned(),
        });
        sources.insert(digest, source);
    }
    Ok(Hashed {
        manifest: Manifest::new(entries),
        sources,
    })
}

fn hashed(source: &Source) -> Result<(Sha256Digest, u64), String> {
    let (digest, size_bytes) = match source {
        Source::Text(text) => (sha256(text), text.len() as u64),
        Source::File(path) => file_sha256(path)?,
    };
    if size_bytes > BLOB_BYTES {
        return Err(format!(
            "{} holds {size_bytes} bytes, more than the {BLOB_BYTES} a send carries of one file: \
             leave it out of the task",
            shown(source)
        ));
    }
    Ok((digest, size_bytes))
}

fn shown(source: &Source) -> String {
    match source {
        Source::File(path) => path.display().to_string(),
        Source::Text(text) => format!("the link to `{}`", String::from_utf8_lossy(text)),
    }
}
