//! A store query and resumable uploads.
//!
//! Small whole blobs may share one request, as in Bazel's `BatchUpdateBlobs`
//! (<https://github.com/bazelbuild/remote-apis/blob/c2c07e3d718d3d490a4958344d9c3e47de0bfaf3/build/bazel/remote/execution/v2/remote_execution.proto#L365-L388>).
//! A group gets a `Stored` per blob in order, up to its first failure, which ends its answers.

use std::io::{self, Cursor, Read};

use controller_link::stream::{self, Unanswered};
use schema::frame::{self};
use schema::ir::Sha256Digest;
use serde::{Deserialize, Serialize};

use super::{Ask, Part, Request};
use crate::manifest;

#[derive(Serialize, Deserialize)]
pub struct Lacks {
    pub manifest: Sha256Digest,
    pub body_bytes: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LacksHead {
    Missing { body_bytes: u64 },
}

impl Request for Lacks {
    type Answer = Vec<Missing>;
    type Head = LacksHead;

    fn ask(self) -> Ask {
        Ask::Lacks(self)
    }

    fn sent(missing: Vec<Missing>) -> io::Result<(LacksHead, Vec<u8>)> {
        let body = serde_json::to_vec(&missing)?;
        Ok((
            LacksHead::Missing {
                body_bytes: body.len() as u64,
            },
            body,
        ))
    }

    fn received(head: LacksHead, input: &mut impl Read) -> Result<Vec<Missing>, Unanswered> {
        let LacksHead::Missing { body_bytes } = head;
        let blobs: Vec<Missing> = serde_json::from_slice(&stream::read_body(input, body_bytes)?)
            .map_err(|error| {
                Unanswered::Failed(format!(
                    "the listing of missing blobs doesn't read: {error}"
                ))
            })?;
        if blobs
            .iter()
            .any(|blob| blob.held_bytes > blob.size_bytes || blob.size_bytes > manifest::BLOB_BYTES)
        {
            return Err(Unanswered::Failed(
                "the controller reported an invalid blob size or offset".to_owned(),
            ));
        }
        Ok(blobs)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Missing {
    pub digest: Sha256Digest,
    pub size_bytes: u64,
    pub held_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PutAnswer {
    Stored,
    NotItsDigest,
    /// The client must ask again which prefix is held before resuming.
    OffsetChanged,
}

/// The most blobs that a group of uploads holds.
pub const GROUP_BLOBS: usize = 8;
// A small write in OpenSSH's SFTP client:
// https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sftp-client.c#L60
pub const SMALL_BYTES: u64 = 32 * 1024;

/// Whether a blob of `size_bytes` sent from `from` may share a group with others: one that is
/// whole and small.
pub fn small(from: u64, size_bytes: u64) -> bool {
    from == 0 && size_bytes <= SMALL_BYTES
}

pub fn check_group(blobs: &[Put]) -> io::Result<()> {
    if !(2..=GROUP_BLOBS).contains(&blobs.len())
        || !blobs.iter().all(|blob| small(blob.from, blob.size_bytes))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "a group holds 2 to {GROUP_BLOBS} whole blobs of at most {SMALL_BYTES} bytes each"
            ),
        ));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct Put {
    pub digest: Sha256Digest,
    pub from: u64,
    pub size_bytes: u64,
}

impl Put {
    pub fn body_bytes(&self) -> io::Result<u64> {
        self.size_bytes
            .checked_sub(self.from)
            .filter(|_| self.size_bytes <= manifest::BLOB_BYTES)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the upload's size or offset is outside the blob",
                )
            })
    }
}

/// The bytes of exactly one request, stopped at the next frame when its body is whole.
pub struct Parts<'a, R> {
    input: &'a mut R,
    part: Cursor<Vec<u8>>,
    left: u64,
    broken: Option<io::ErrorKind>,
}

impl<'a, R: Read> Parts<'a, R> {
    pub fn new(input: &'a mut R, bytes: u64) -> Self {
        Self {
            input,
            part: Cursor::new(Vec::new()),
            left: bytes,
            broken: None,
        }
    }

    /// Consumes a body left by a store error or a racing upload that finished first.
    pub fn finish(mut self) -> io::Result<()> {
        if let Some(kind) = self.broken {
            return Err(kind.into());
        }
        io::copy(&mut self, &mut io::sink()).map(drop)
    }

    fn next_part(&mut self) -> io::Result<Vec<u8>> {
        let Some((Part, part)) = frame::read(self.input)? else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        if part.is_empty() || part.len() as u64 > self.left {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "a part of the request's body holds {} bytes: expected 1 to {}",
                    part.len(),
                    self.left
                ),
            ));
        }
        Ok(part)
    }
}

impl<R: Read> Read for Parts<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.left == 0 {
            return Ok(0);
        }
        if self.part.position() == self.part.get_ref().len() as u64 {
            let part = self
                .next_part()
                .inspect_err(|error| self.broken = Some(error.kind()))?;
            self.part = Cursor::new(part);
        }
        let read = self.part.read(buffer)?;
        self.left -= read as u64;
        Ok(read)
    }
}
