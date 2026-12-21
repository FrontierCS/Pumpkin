//! A submission names a tree by the digest of its manifest. The controller
//! asks for missing blobs and verifies each one before admitting it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use schema::ir::Sha256Digest;
use schema::sandbox::RelativePath;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stdx::Context as _;

pub const BLOB_BYTES: u64 = 100_000 * (16 << 20);

#[derive(Serialize, Deserialize)]
pub struct Blob {
    pub digest: Sha256Digest,
    pub executable: bool,
    pub size_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Directory,
    File(Blob),
}

pub struct Manifest(pub BTreeMap<RelativePath, Kind>);

impl Manifest {
    pub fn files(&self) -> impl Iterator<Item = (&str, &Blob)> {
        self.0.iter().filter_map(|(path, kind)| match kind {
            Kind::Directory => None,
            Kind::File(blob) => Some((path.as_str(), blob)),
        })
    }

    pub fn parse(text: &[u8]) -> Result<Self, String> {
        let entries: BTreeMap<RelativePath, Kind> =
            serde_json::from_slice(text).context("reading the tree manifest")?;
        for path in entries.keys() {
            // A job's `.pumpkin` is a link to the controller's workspace.
            engine::inputs::check_path(path)?;
        }
        Ok(Self(entries))
    }
}

pub fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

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
