//! A store query and resumable uploads.
//!
//! Small whole blobs may share one request, as in Bazel's `BatchUpdateBlobs`
//! (<https://github.com/bazelbuild/remote-apis/blob/c2c07e3d718d3d490a4958344d9c3e47de0bfaf3/build/bazel/remote/execution/v2/remote_execution.proto#L365-L388>).
//! A group gets a `Stored` per blob in order, up to its first failure, which ends its answers.

use std::io::{self, Read};

use controller_link::stream::{self, Unanswered};
use schema::ir::Sha256Digest;
use serde::{Deserialize, Serialize};

use super::{Ask, Request};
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
